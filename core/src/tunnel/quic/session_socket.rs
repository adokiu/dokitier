use std::{
    fmt,
    future::Future,
    io::{self, IoSliceMut},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use bytes::{Bytes, BytesMut};
use dokitier_core::{
    connectivity::transport::ConnectedUdpSession,
    socket::udp::{UdpSession, UdpSessionRecvMeta, UdpSessionSocket},
};
use futures::{Stream, stream};
use quinn::{
    AsyncUdpSocket, UdpPoller,
    udp::{RecvMeta, Transmit},
};
use tokio::sync::{
    mpsc::{self, Sender, error::TrySendError},
    oneshot,
};
use tokio_util::task::AbortOnDropHandle;

const DATAGRAM_QUEUE_CAPACITY: usize = 1024;
/// Let quinn batch this many datagrams into a single `try_send` call. Without
/// an override `AsyncUdpSocket::max_transmit_segments` is 1, so every QUIC
/// packet costs a separate endpoint-driver -> socket hand-off regardless of
/// `enable_segmentation_offload`.
const MAX_TRANSMIT_SEGMENTS: usize = 64;
/// Receive up to this many datagrams per poll instead of one, so the QUIC
/// endpoint driver iterates over a batch rather than a single packet.
const MAX_RECEIVE_SEGMENTS: usize = 16;

struct SendBatch {
    data: Bytes,
    segment_size: usize,
    pending: Arc<()>,
}
type WritableFuture = Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;

type Incoming = Pin<Box<dyn Stream<Item = io::Result<(BytesMut, UdpSessionRecvMeta)>> + Send>>;

pub(crate) struct QuicUdpSessionSocket {
    local_addr: std::net::SocketAddr,
    peer_addr: std::net::SocketAddr,
    incoming: Mutex<Incoming>,
    session: Arc<UdpSession>,
    pending: Mutex<Arc<()>>,
    tx_segments: usize,
    outgoing: Sender<SendBatch>,
    _send_task: AbortOnDropHandle<()>,
    _session_guard: Box<dyn Send + Sync>,
}

impl fmt::Debug for QuicUdpSessionSocket {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("QuicUdpSessionSocket")
            .field("local_addr", &self.local_addr)
            .field("peer_addr", &self.peer_addr)
            .finish_non_exhaustive()
    }
}

impl QuicUdpSessionSocket {
    pub(crate) fn new(connected: ConnectedUdpSession) -> io::Result<Self> {
        let (session, session_guard) = connected.into_parts();
        Self::from_session(Arc::new(session), session_guard)
    }

    pub(crate) fn from_accepted<T>(session: UdpSession, session_guard: T) -> io::Result<Self>
    where
        T: Send + Sync + 'static,
    {
        Self::from_session(Arc::new(session), Box::new(session_guard))
    }

    fn from_session(
        session: Arc<UdpSession>,
        session_guard: Box<dyn Send + Sync>,
    ) -> io::Result<Self> {
        let local_addr = session.local_addr()?;
        let peer_addr = session.peer_addr()?;
        let (outgoing, mut outgoing_rx) = mpsc::channel::<SendBatch>(DATAGRAM_QUEUE_CAPACITY);
        let (send_error, error_rx) = oneshot::channel();
        // Poll the session ring from Quinn itself. The stream retains the pending
        // receive across polls, avoiding a second queue and a task wake per packet.
        let incoming = session.clone().owned_datagrams();
        let incoming = stream::select(
            incoming,
            stream::once(async move {
                Err(error_rx.await.unwrap_or_else(|_| {
                    io::Error::new(io::ErrorKind::BrokenPipe, "QUIC UDP sender closed")
                }))
            }),
        );
        let send_session = session.clone();
        let send_task = AbortOnDropHandle::new(tokio::spawn(async move {
            // Keep the batch token until its last datagram has been sent
            // or placed on the session ring. The next batch must not pass it.
            while let Some(batch) = outgoing_rx.recv().await {
                let result = send_session
                    .send_segments_unreliable(batch.data, batch.segment_size)
                    .await;
                drop(batch.pending);
                if let Err(error) = result {
                    let _ = send_error.send(error);
                    return;
                }
            }
        }));

        Ok(Self {
            local_addr,
            peer_addr,
            incoming: Mutex::new(Box::pin(incoming)),
            session,
            pending: Mutex::new(Arc::new(())),
            tx_segments: std::env::var("DOKITIER_QUIC_TX_SEGMENTS")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .map(|segments| segments.clamp(1, MAX_TRANSMIT_SEGMENTS))
                .unwrap_or(MAX_TRANSMIT_SEGMENTS),
            outgoing,
            _send_task: send_task,
            _session_guard: session_guard,
        })
    }

    pub(crate) fn peer_addr(&self) -> std::net::SocketAddr {
        self.peer_addr
    }

    fn send_batch(&self, transmit: &Transmit<'_>) -> io::Result<()> {
        if transmit.destination != self.peer_addr {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!(
                    "QUIC UDP session is connected to {}, not {}",
                    self.peer_addr, transmit.destination
                ),
            ));
        }

        let segment_size = transmit
            .segment_size
            .unwrap_or(transmit.contents.len().max(1));
        if segment_size == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "zero QUIC segment size",
            ));
        }
        // Quinn can share this socket between connections. Serialize producers
        // and reserve a fallback slot before the first datagram leaves. Returning
        // WouldBlock after a partial write would replay its already-sent prefix.
        let mut pending = self.pending.lock().unwrap();
        let permit = self.outgoing.try_reserve().map_err(map_try_send_error)?;
        let sent = if Arc::get_mut(&mut pending).is_some() {
            self.session
                .try_send_quic_segments(transmit.contents, segment_size)?
        } else {
            0
        };
        if sent < transmit.contents.len() {
            permit.send(SendBatch {
                data: Bytes::copy_from_slice(&transmit.contents[sent..]),
                segment_size,
                pending: pending.clone(),
            });
        }
        Ok(())
    }
}

fn map_try_send_error(error: TrySendError<()>) -> io::Error {
    match error {
        TrySendError::Full(_) => io::Error::new(io::ErrorKind::WouldBlock, "QUIC send queue full"),
        TrySendError::Closed(_) => {
            io::Error::new(io::ErrorKind::BrokenPipe, "QUIC UDP session closed")
        }
    }
}

struct QuicUdpSessionPoller {
    outgoing: Sender<SendBatch>,
    writable: Mutex<Option<WritableFuture>>,
}

impl fmt::Debug for QuicUdpSessionPoller {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("QuicUdpSessionPoller")
            .finish_non_exhaustive()
    }
}

impl UdpPoller for QuicUdpSessionPoller {
    fn poll_writable(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut writable = self.writable.lock().unwrap();
        if writable.is_none() {
            let outgoing = self.outgoing.clone();
            *writable = Some(Box::pin(async move {
                let permit = outgoing.reserve_owned().await.map_err(|_| {
                    io::Error::new(io::ErrorKind::BrokenPipe, "QUIC UDP session closed")
                })?;
                drop(permit);
                Ok(())
            }));
        }

        match writable.as_mut().unwrap().as_mut().poll(context) {
            Poll::Ready(result) => {
                *writable = None;
                Poll::Ready(result)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncUdpSocket for QuicUdpSessionSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(QuicUdpSessionPoller {
            outgoing: self.outgoing.clone(),
            writable: Mutex::new(None),
        })
    }

    fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
        self.send_batch(transmit)
    }

    fn poll_recv(
        &self,
        context: &mut Context<'_>,
        buffers: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        if buffers.is_empty() || meta.is_empty() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "QUIC UDP recv buffers are empty",
            )));
        }

        let mut incoming = self.incoming.lock().unwrap();
        let max_datagrams = buffers.len().min(meta.len());
        let mut received = 0;
        loop {
            if received == max_datagrams {
                return Poll::Ready(Ok(received));
            }
            match incoming.as_mut().poll_next(context) {
                Poll::Ready(Some(Ok((payload, packet_meta)))) => {
                    let idx = received;
                    if buffers[idx].len() < payload.len() {
                        tracing::debug!(
                            payload_len = payload.len(),
                            recv_buf_len = buffers[idx].len(),
                            peer_addr = ?self.peer_addr,
                            "drop oversized QUIC UDP session datagram"
                        );
                        continue;
                    }
                    buffers[idx][..payload.len()].copy_from_slice(&payload);
                    meta[idx] = RecvMeta {
                        addr: self.peer_addr,
                        len: payload.len(),
                        stride: payload.len(),
                        ecn: None,
                        dst_ip: packet_meta.dst_ip,
                    };
                    received += 1;
                }
                // A terminal session error must reach the endpoint even when
                // it arrives after a partial batch.
                Poll::Ready(Some(Err(error))) => return Poll::Ready(Err(error)),
                Poll::Ready(None) if received > 0 => return Poll::Ready(Ok(received)),
                Poll::Ready(None) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "QUIC UDP session closed",
                    )));
                }
                Poll::Pending if received > 0 => return Poll::Ready(Ok(received)),
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    fn local_addr(&self) -> io::Result<std::net::SocketAddr> {
        Ok(self.local_addr)
    }

    fn may_fragment(&self) -> bool {
        false
    }

    fn max_transmit_segments(&self) -> usize {
        self.tx_segments
    }

    fn max_receive_segments(&self) -> usize {
        MAX_RECEIVE_SEGMENTS
    }
}
