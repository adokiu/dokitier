use std::{
    pin::Pin,
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use futures::SinkExt;
use tokio::{
    sync::{
        Mutex,
        mpsc::{Permit, Sender, channel, error::TrySendError},
    },
    task::JoinHandle,
};

use crate::{
    foundation::time::timeout,
    packet::ZCPacket,
    proto::common::TunnelInfo,
    tunnel::{Tunnel, TunnelError, ZCPacketSink, ZCPacketStream},
};

enum WriteRequest {
    Packet(ZCPacket),
    Flush,
    Shutdown,
}

struct Writer {
    sink: Weak<Mutex<Pin<Box<dyn ZCPacketSink>>>>,
    // Includes packets removed from the channel but still being flushed.
    queued: AtomicUsize,
}

impl Writer {
    fn enqueue(&self, permit: Permit<'_, WriteRequest>, request: WriteRequest) {
        self.queued.fetch_add(1, Ordering::Release);
        permit.send(request);
    }
}

// Keep encryption of full-size frames on the writer task. This covers ordinary
// TCP ACKs and small probes including the tunnel header.
const INLINE_MAX_BYTES: usize = 256;

#[derive(Clone)]
pub struct MpscTunnelSender {
    tx: Sender<WriteRequest>,
    writer: Option<Arc<Writer>>,
}

impl MpscTunnelSender {
    pub async fn send(&self, item: ZCPacket) -> Result<(), TunnelError> {
        let permit = match self.tx.try_reserve() {
            Ok(permit) => permit,
            Err(TrySendError::Full(_)) => {
                self.tx.reserve().await.map_err(|_| TunnelError::Shutdown)?
            }
            Err(TrySendError::Closed(_)) => return Err(TunnelError::Shutdown),
        };
        self.submit(permit, item)
    }

    pub fn try_send(&self, item: ZCPacket) -> Result<(), TunnelError> {
        let permit = self.tx.try_reserve().map_err(|e| match e {
            TrySendError::Full(_) => TunnelError::BufferFull,
            TrySendError::Closed(_) => TunnelError::Shutdown,
        })?;
        self.submit(permit, item)
    }

    fn submit(&self, permit: Permit<'_, WriteRequest>, item: ZCPacket) -> Result<(), TunnelError> {
        let Some(writer) = &self.writer else {
            permit.send(WriteRequest::Packet(item));
            return Ok(());
        };
        if item.buf_len() <= INLINE_MAX_BYTES
            && writer.queued.load(Ordering::Relaxed) == 0
            && let Some(shared) = writer.sink.upgrade()
            && let Ok(mut sink) = shared.try_lock()
            && writer.queued.load(Ordering::Acquire) == 0
        {
            // Reserve a queue slot before polling. If the sink blocks, the
            // worker will re-poll with its own waker and enforce the timeout.
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            let result = match sink.as_mut().poll_ready(&mut cx) {
                Poll::Pending => {
                    writer.enqueue(permit, WriteRequest::Packet(item));
                    return Ok(());
                }
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                Poll::Ready(Ok(())) => match sink.as_mut().start_send(item) {
                    Ok(()) => sink.as_mut().poll_flush(&mut cx),
                    Err(err) => Poll::Ready(Err(err)),
                },
            };
            // After start_send the sink owns the frame. Only schedule a
            // flush so a partial write cannot replay its prefix.
            match result {
                Poll::Ready(Ok(())) => {}
                Poll::Pending => writer.enqueue(permit, WriteRequest::Flush),
                Poll::Ready(Err(err)) => {
                    writer.enqueue(permit, WriteRequest::Shutdown);
                    return Err(err);
                }
            }
        } else {
            writer.enqueue(permit, WriteRequest::Packet(item));
        }
        Ok(())
    }
}

pub struct MpscTunnel<T> {
    tx: Option<MpscTunnelSender>,
    tunnel: T,
    stream: Option<Pin<Box<dyn ZCPacketStream>>>,
    task: JoinHandle<()>,
}

/// Per-connection send queue depth.
///
/// 32 was far too small: a single 100 ms scheduling hiccup inside the writer
/// task filled it, the data path then either blocked on `send().await` or
/// dropped, and TCP throughput collapsed while the CPU idled. The queue is a
/// bounded channel. Each queued packet retains its backing buffer.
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
        let inline = tunnel
            .info()
            .is_some_and(|info| matches!(info.tunnel_type.as_str(), "tcp" | "quic" | "udp"));
        let (stream, sink) = tunnel.split();
        // The worker owns the sink lifetime. Only small packets need to
        // upgrade its weak handle; bulk sends touch just the queue counter.
        let sink = Arc::new(Mutex::new(sink));
        let writer = inline.then(|| {
            Arc::new(Writer {
                sink: Arc::downgrade(&sink),
                queued: AtomicUsize::new(0),
            })
        });
        let tx = MpscTunnelSender {
            tx,
            writer: writer.clone(),
        };
        let task = tokio::spawn(async move {
            let mut batch = Vec::new();
            loop {
                let count = rx.recv_many(&mut batch, WRITE_BATCH).await;
                if count == 0 {
                    break;
                }
                let mut sink = match sink.try_lock() {
                    Ok(guard) => guard,
                    Err(_) => sink.lock().await,
                };
                if let Err(e) = Self::forward_batch(&mut batch, &mut sink, send_timeout).await {
                    tracing::error!(?e, "forward error");
                    break;
                }
                if let Some(writer) = &writer {
                    writer.queued.fetch_sub(count, Ordering::Release);
                }
            }
            rx.close();
            let mut sink = sink.lock().await;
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
        batch: &mut Vec<WriteRequest>,
        sink: &mut Pin<Box<dyn ZCPacketSink>>,
        send_timeout: Option<Duration>,
    ) -> Result<(), TunnelError> {
        let send = async {
            for request in batch.drain(..) {
                match request {
                    WriteRequest::Packet(item) => sink.feed(item).await?,
                    WriteRequest::Flush => sink.flush().await?,
                    WriteRequest::Shutdown => return Err(TunnelError::Shutdown),
                }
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
        self.tx.as_ref().unwrap().clone()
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

    fn framed_tunnel(capacity: usize) -> (MpscTunnel<impl Tunnel>, tokio::io::DuplexStream) {
        use crate::tunnel::{framed::FramedWriter, wrapper::TunnelWrapper};
        let (writer, reader) = tokio::io::duplex(capacity);
        let tunnel = TunnelWrapper::new(
            futures::stream::empty::<crate::tunnel::StreamItem>(),
            FramedWriter::new(writer),
            Some(TunnelInfo {
                tunnel_type: "tcp".into(),
                ..Default::default()
            }),
        );
        (
            MpscTunnel::new(tunnel, Some(Duration::from_secs(2))),
            reader,
        )
    }

    #[tokio::test]
    async fn idle_small_write_completes_without_scheduling_a_worker() {
        use crate::tunnel::framed::{FramedReader, TCP_MTU_BYTES};
        use futures::{FutureExt, StreamExt};
        let (writer, rx) = framed_tunnel(1024);
        let mut frames = FramedReader::new(rx, TCP_MTU_BYTES);
        writer
            .get_sink()
            .try_send(ZCPacket::new_with_payload(b"ack"))
            .unwrap();
        let packet = frames.next().now_or_never().unwrap().unwrap().unwrap();
        assert_eq!(packet.payload(), b"ack");
    }

    #[tokio::test]
    async fn partial_inline_write_and_queued_bulk_keep_order() {
        use crate::tunnel::framed::{FramedReader, TCP_MTU_BYTES};
        use futures::StreamExt;
        // Force even the first frame to block partway through its header.
        let (writer, rx) = framed_tunnel(3);
        let mut frames = FramedReader::new(rx, TCP_MTU_BYTES);
        let sender = writer.get_sink();
        let packets = [vec![1; 64], vec![2; 1300], vec![3; 20]];
        for payload in &packets {
            sender
                .try_send(ZCPacket::new_with_payload(payload))
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(3), async {
            for payload in &packets {
                assert_eq!(frames.next().await.unwrap().unwrap().payload(), payload);
            }
        })
        .await
        .unwrap();
    }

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
        let sender = MpscTunnelSender { tx, writer: None };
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

        assert!(
            matches!(rx.recv().await, Some(WriteRequest::Packet(packet)) if packet.payload() == b"first")
        );
        tokio::time::timeout(Duration::from_secs(1), &mut blocked_send)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(rx.recv().await, Some(WriteRequest::Packet(packet)) if packet.payload() == b"second")
        );
    }
}
