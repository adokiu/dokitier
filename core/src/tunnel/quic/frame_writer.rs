//! Use Quinn's owned chunk API so a batch of framed packets needs one stream
//! write when flow control permits. The frame format is shared with TCP.

use std::{
    any::Any,
    future::Future,
    pin::{Pin, pin},
    task::{Context, Poll, ready},
};

use bytes::Bytes;
use dokitier_core::{
    packet::ZCPacket,
    tunnel::{
        TunnelError,
        framed::{TcpZCPacketToBytes, ZCPacketToBytes},
    },
};
use futures::Sink;

pub(crate) struct QuicFrameWriter {
    stream: quinn::SendStream,
    chunks: Vec<Bytes>,
    first: usize,
    _keep_alive: Option<Box<dyn Any + Send>>,
}

impl QuicFrameWriter {
    pub(crate) fn new(stream: quinn::SendStream, keep_alive: Option<Box<dyn Any + Send>>) -> Self {
        Self {
            stream,
            chunks: Vec::new(),
            first: 0,
            _keep_alive: keep_alive,
        }
    }
}

impl Sink<ZCPacket> for QuicFrameWriter {
    type Error = TunnelError;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if self.chunks.len() >= 64 {
            self.poll_flush(cx)
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn start_send(self: Pin<&mut Self>, packet: ZCPacket) -> Result<(), Self::Error> {
        self.get_mut()
            .chunks
            .push(TcpZCPacketToBytes.zcpacket_into_bytes(packet)?);
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        while this.first < this.chunks.len() {
            // write_chunks is cancellation safe on Pending. On a partial write
            // Quinn leaves the unwritten suffix in the first incomplete chunk.
            let written =
                ready!(pin!(this.stream.write_chunks(&mut this.chunks[this.first..])).poll(cx))
                    .map_err(std::io::Error::from)?;
            if written.bytes == 0 {
                return Poll::Ready(Err(TunnelError::IOError(
                    std::io::ErrorKind::WriteZero.into(),
                )));
            }
            this.first += written.chunks;
        }
        this.chunks.clear();
        this.first = 0;
        Poll::Ready(Ok(()))
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        ready!(self.as_mut().poll_flush(cx))?;
        self.stream.finish().map_err(std::io::Error::from)?;
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tunnel::quic::{connect_with_etq1, endpoint_config, server_config};
    use dokitier_core::{packet::PacketType, tunnel::framed::FramedReader};
    use futures::{SinkExt, StreamExt};
    use std::{net::UdpSocket, sync::Arc, time::Duration};

    #[tokio::test]
    async fn writes_across_flow_control_boundary_without_replaying_chunks() {
        let endpoint = |server| {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            socket.set_nonblocking(true).unwrap();
            quinn::Endpoint::new(
                endpoint_config(),
                server,
                socket,
                quinn::default_runtime().unwrap(),
            )
            .unwrap()
        };
        // Force the sender to stall within a frame, even for the first batch.
        let mut config = server_config();
        let mut transport = quinn::TransportConfig::default();
        transport.stream_receive_window(1024u32.into());
        config.transport_config(Arc::new(transport));
        let server = endpoint(Some(config));
        let client = endpoint(None);
        tokio::time::timeout(Duration::from_secs(10), async {
            let (out, incoming) = tokio::join!(
                connect_with_etq1(&client, server.local_addr().unwrap(), "localhost"),
                async { server.accept().await.unwrap().await.unwrap() },
            );
            let out = out.unwrap();
            let (send, _recv) = out.open_bi().await.unwrap();
            let mut writer = QuicFrameWriter::new(send, None);
            tokio::join!(
                async {
                    for i in 0..131 {
                        let mut packet = ZCPacket::new_with_payload(&[i; 1300]);
                        packet.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
                        writer.feed(packet).await.unwrap();
                    }
                    writer.close().await.unwrap();
                },
                async {
                    let (_send, recv) = incoming.accept_bi().await.unwrap();
                    let mut frames = FramedReader::new(recv, 2000);
                    for i in 0..131 {
                        let frame = frames.next().await.unwrap().unwrap();
                        assert_eq!(frame.payload(), &[i; 1300]);
                    }
                    assert!(frames.next().await.is_none());
                },
            );
        })
        .await
        .expect("QUIC writer stalled");
    }
}
