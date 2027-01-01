use std::{pin::Pin, time::Duration};

use futures::SinkExt;
use tokio::{
    sync::mpsc::{Receiver, Sender, channel, error::TrySendError},
    task::JoinHandle,
};

use crate::{
    foundation::time::timeout,
    packet::ZCPacket,
    proto::common::TunnelInfo,
    tunnel::{Tunnel, TunnelError, ZCPacketSink, ZCPacketStream},
};

#[derive(Clone)]
pub struct MpscTunnelSender(Sender<ZCPacket>);

impl MpscTunnelSender {
    pub async fn send(&self, item: ZCPacket) -> Result<(), TunnelError> {
        match self.0.try_send(item) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(item)) => {
                self.0.send(item).await.map_err(|_| TunnelError::Shutdown)
            }
            Err(TrySendError::Closed(_)) => Err(TunnelError::Shutdown),
        }
    }

    pub fn try_send(&self, item: ZCPacket) -> Result<(), TunnelError> {
        self.0.try_send(item).map_err(|e| match e {
            TrySendError::Full(_) => TunnelError::BufferFull,
            TrySendError::Closed(_) => TunnelError::Shutdown,
        })
    }
}

pub struct MpscTunnel<T> {
    tx: Option<Sender<ZCPacket>>,
    tunnel: T,
    stream: Option<Pin<Box<dyn ZCPacketStream>>>,
    task: JoinHandle<()>,
}

/// Per-connection send queue depth.
///
/// 32 was far too small: a single 100 ms scheduling hiccup inside the writer
/// task filled it, the data path then either blocked on `send().await` or
/// dropped, and TCP throughput collapsed while the CPU idled. The queue is a
/// plain bounded channel of `ZCPacket` (packet headers are zero-copy), so a
/// deeper queue costs only pointers.
const SEND_QUEUE_DEPTH: usize = 2048;
// Match the framed writer's vectored write limit. A busy producer must not
// keep one timeout window open indefinitely while the sink is making progress.
const WRITE_BATCH: usize = 64;

impl<T: Tunnel> MpscTunnel<T> {
    /// Queue depth for a connection. 2048 covers a ~100 Mbit/s link at a 200 ms
    /// RTT; high-throughput links can raise it with
    /// `DOKITIER_SEND_QUEUE_DEPTH` instead of rebuilding.
    fn send_queue_depth() -> usize {
        std::env::var("DOKITIER_SEND_QUEUE_DEPTH")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|depth| *depth >= 64)
            .unwrap_or(SEND_QUEUE_DEPTH)
    }

    pub fn new(tunnel: T, send_timeout: Option<Duration>) -> Self {
        let (tx, mut rx) = channel(Self::send_queue_depth());
        let (stream, mut sink) = tunnel.split();

        let task = tokio::spawn(async move {
            while let Some(first) = rx.recv().await {
                if let Err(e) = Self::forward_batch(first, &mut rx, &mut sink, send_timeout).await {
                    tracing::error!(?e, "forward error");
                    break;
                }
            }
            rx.close();
            let close_ret = timeout(Duration::from_secs(5), sink.close()).await;
            tracing::warn!(?close_ret, "mpsc close sink");
        });

        Self {
            tx: Some(tx),
            tunnel,
            stream: Some(stream),
            task,
        }
    }

    async fn forward_batch(
        first: ZCPacket,
        rx: &mut Receiver<ZCPacket>,
        sink: &mut Pin<Box<dyn ZCPacketSink>>,
        send_timeout: Option<Duration>,
    ) -> Result<(), TunnelError> {
        let send = async {
            // Never wait for a batch to fill, even on an idle connection.
            sink.feed(first).await?;
            for _ in 0..rx.len().min(WRITE_BATCH - 1) {
                let Ok(item) = rx.try_recv() else { break };
                sink.feed(item).await?;
            }
            sink.flush().await
        };
        match send_timeout {
            Some(limit) => {
                // Most batches complete on the first poll. Arm a timer only
                // when the transport actually has to wait for capacity.
                let mut send = std::pin::pin!(send);
                match futures::poll!(&mut send) {
                    std::task::Poll::Ready(result) => result,
                    std::task::Poll::Pending => timeout(limit, send).await?,
                }
            }
            None => send.await,
        }
    }

    pub fn get_stream(&mut self) -> Pin<Box<dyn ZCPacketStream>> {
        self.stream.take().unwrap()
    }

    pub fn get_sink(&self) -> MpscTunnelSender {
        MpscTunnelSender(self.tx.as_ref().unwrap().clone())
    }

    pub fn close(&mut self) {
        self.tx.take();
        self.task.abort();
    }

    pub fn tunnel_info(&self) -> Option<TunnelInfo> {
        self.tunnel.info()
    }
}

impl<T> Drop for MpscTunnel<T> {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn busy_writer_preserves_order_across_batches_and_drains_the_tail() {
        use crate::tunnel::ring::create_ring_tunnel_pair;
        use futures::StreamExt;
        let (a, b) = create_ring_tunnel_pair();
        let writer = MpscTunnel::new(a, Some(Duration::from_secs(2)));
        let sender = writer.get_sink();
        let (mut reader, _sink) = b.split();
        const COUNT: u32 = WRITE_BATCH as u32 * 80 + 3;
        let produce = async {
            for n in 0..COUNT {
                sender
                    .send(ZCPacket::new_with_payload(&n.to_le_bytes()))
                    .await
                    .unwrap();
            }
        };
        let consume = async {
            for n in 0..COUNT {
                let packet = reader.next().await.unwrap().unwrap();
                assert_eq!(packet.payload(), &n.to_le_bytes());
            }
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(produce, consume)
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn sender_falls_back_to_waiting_when_channel_is_full() {
        let (tx, mut rx) = channel(1);
        let sender = MpscTunnelSender(tx);
        sender
            .send(ZCPacket::new_with_payload(b"first"))
            .await
            .unwrap();

        let blocked_send = sender.send(ZCPacket::new_with_payload(b"second"));
        tokio::pin!(blocked_send);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut blocked_send)
                .await
                .is_err()
        );

        assert_eq!(rx.recv().await.unwrap().payload(), b"first");
        tokio::time::timeout(Duration::from_secs(1), &mut blocked_send)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rx.recv().await.unwrap().payload(), b"second");
    }
}
