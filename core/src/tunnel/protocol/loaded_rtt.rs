//! Run with cargo test -p dokitier --lib loaded_rtt -- --ignored --nocapture --test-threads=1
//! Compare the same in-flight window across builds. Wall times depend on the host.
use super::*;
use crate::{
    common::{global_ctx::tests::get_mock_global_ctx, netns::NetNS},
    host_runtime::native_host_runtime,
    socket::udp::new_runtime_udp_session_listener,
    tunnel::common::tests::_tunnel_echo_server,
};
use dokitier_core::{
    connectivity::{
        protocol::ServerProtocolAdmissionController,
        transport::{UdpSessionMode, connect_udp},
    },
    packet::{PacketType, ZCPacket},
    socket::{
        SocketListener,
        udp::{
            UdpBindOptions, UdpSessionAcceptKind, UdpSessionListenRequest, UdpSessionProtocol,
            VirtualUdpSocket,
        },
    },
    tunnel::mpsc::MpscTunnel,
};
use futures::StreamExt;
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};

async fn connect_test_tunnel<F>(
    scheme: &str,
    handle: impl FnOnce(Box<dyn Tunnel>) -> F + Send + 'static,
) -> (Box<dyn Tunnel>, tokio::task::JoinHandle<()>)
where
    F: Future<Output = ()> + Send,
{
    let ctx = get_mock_global_ctx();
    let server = runtime_server_protocol_upgrader(ctx.clone());
    let client = runtime_client_protocol_upgrader(ctx);
    let addr = "127.0.0.1:0".parse().unwrap();
    let (transport, url, task) = if scheme == "tcp" {
        let listener = TcpListener::bind(addr).await.unwrap();
        let remote = listener.local_addr().unwrap();
        let url: url::Url = format!("tcp://{remote}").parse().unwrap();
        let local = url.clone();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ServerProtocolUpgrade::Tunnel(tunnel) = server
                .upgrade_tcp(RuntimeTcpSocket::new(stream), local)
                .await
                .unwrap()
            else {
                panic!("expected TCP tunnel")
            };
            handle(tunnel).await;
        });
        let socket = RuntimeTcpSocket::new(TcpStream::connect(remote).await.unwrap());
        (ConnectedTransport::Tcp(socket), url, task)
    } else {
        let quic = scheme == "quic";
        let (kind, mode) = if quic {
            (
                UdpSessionAcceptKind::Classified(UdpSessionProtocol::Quic),
                UdpSessionMode::Classified(UdpSessionProtocol::Quic),
            )
        } else {
            (
                UdpSessionAcceptKind::EasyTierMux,
                UdpSessionMode::EasyTierMux,
            )
        };
        let mut listener = new_runtime_udp_session_listener(
            format!("{scheme}://{addr}").parse().unwrap(),
            UdpSessionListenRequest::new(UdpBindOptions::port_bound_listener(addr)),
            kind,
            NetNS::new(None),
        );
        listener.listen().await.unwrap();
        let remote = listener.bound_socket().unwrap().local_addr().unwrap();
        let url: url::Url = format!("{scheme}://{remote}").parse().unwrap();
        let local = url.clone();
        let task = tokio::spawn(async move {
            let session = listener.accept().await.unwrap();
            let permit = quic.then(|| {
                ServerProtocolAdmissionController::quic()
                    .try_admit()
                    .unwrap()
            });
            let mut upgrade = server.upgrade_udp(session, local, permit).await.unwrap();
            let tunnel = match upgrade {
                ServerProtocolUpgrade::Tunnel(tunnel) => tunnel,
                ServerProtocolUpgrade::Acceptor(ref mut accepted) => {
                    accepted.accept().await.unwrap()
                }
            };
            handle(tunnel).await;
        });
        let session = connect_udp(
            native_host_runtime(),
            remote,
            Vec::new(),
            UdpBindOptions::direct_connect(),
            mode,
            None,
        )
        .await
        .unwrap();
        (ConnectedTransport::Udp(session), url, task)
    };
    (client.upgrade_client(transport, url).await.unwrap(), task)
}

async fn measure(scheme: &str) {
    let (client, task) = connect_test_tunnel(scheme, |t| async move {
        _tunnel_echo_server(t, false).await;
    })
    .await;
    let mut tunnel = MpscTunnel::new(client, Some(Duration::from_secs(7)));
    let sender = tunnel.get_sink();
    let mut reader = tunnel.get_stream();
    // Warm up the handshake, measure idle RTT, then interleave one 64-byte
    // probe per eight frames with 1300-byte data on the same ordered queue.
    for (window, count) in [(1, 100), (1, 1000), (16, 16000)] {
        let mut samples = Vec::new();
        let mut outstanding = vec![Instant::now(); window];
        let mut sent = 0;
        let mut bytes = 0;
        let start = Instant::now();
        for seq in 0..count {
            while sent < count && sent < seq + window {
                let len = if window == 1 || sent % 8 == 0 {
                    64
                } else {
                    1300
                };
                let mut payload = [0; 1300];
                payload[..8].copy_from_slice(&(sent as u64).to_le_bytes());
                let mut packet = ZCPacket::new_with_payload(&payload[..len]);
                packet.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
                outstanding[sent % window] = Instant::now();
                sender.send(packet).await.unwrap();
                sent += 1;
            }
            let echo = reader.next().await.unwrap().unwrap();
            assert_eq!(&echo.payload()[..8], &(seq as u64).to_le_bytes());
            let len = if window == 1 || seq % 8 == 0 {
                64
            } else {
                1300
            };
            assert_eq!(echo.payload_len(), len);
            bytes += len;
            if len == 64 {
                samples.push(outstanding[seq % window].elapsed().as_micros());
            }
        }
        let mbps = bytes as f64 * 8e-6 / start.elapsed().as_secs_f64();
        samples.sort_unstable();
        if count > 100 {
            eprintln!(
                "{scheme} window={window} p50={}us p99={}us payload={mbps:.1}Mbps",
                samples[samples.len() / 2],
                samples[samples.len() * 99 / 100]
            );
        }
    }
    task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "loopback throughput and latency benchmark"]
async fn loaded_rtt() {
    for scheme in ["tcp", "udp", "quic"] {
        tokio::time::timeout(Duration::from_secs(30), measure(scheme))
            .await
            .unwrap_or_else(|_| panic!("{scheme} timeout"));
    }
}

/// Reverse single-stream goodput. A fixed in-flight budget keeps the test
/// from measuring unbounded queue growth. Sample one-way delivery under load.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "loopback reverse QUIC throughput benchmark"]
async fn quic_reverse_stream() {
    use futures::SinkExt;
    use tokio::sync::Semaphore;
    const SIZE: usize = 1300;
    const COUNT: usize = 32768;
    const BATCH: usize = 32;
    const WARMUP: usize = 1024;
    let window = std::sync::Arc::new(Semaphore::new(256));
    let tx_window = window.clone();
    let epoch = Instant::now();
    tokio::time::timeout(Duration::from_secs(60), async {
        let (client, server) = connect_test_tunnel("quic", move |tunnel| async move {
            let mut writer = MpscTunnel::new(tunnel, Some(Duration::from_secs(7)));
            let mut reader = writer.get_stream();
            let sender = writer.get_sink();
            assert_eq!(reader.next().await.unwrap().unwrap().payload(), b"start");
            for seq in 0..COUNT + WARMUP {
                if seq % BATCH == 0 {
                    tx_window.acquire_many(BATCH as u32).await.unwrap().forget();
                }
                let mut payload = [0; SIZE];
                payload[..8].copy_from_slice(&(seq as u64).to_le_bytes());
                payload[8..16].copy_from_slice(&(epoch.elapsed().as_micros() as u64).to_le_bytes());
                let mut packet = ZCPacket::new_with_payload(&payload);
                packet.fill_peer_manager_hdr(2, 1, PacketType::Data as u8);
                sender.send(packet).await.unwrap();
            }
            assert_eq!(reader.next().await.unwrap().unwrap().payload(), b"done");
        })
        .await;
        let (mut rx, mut tx) = client.split();
        let control = |body: &[u8]| {
            let mut packet = ZCPacket::new_with_payload(body);
            packet.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
            packet
        };
        tx.send(control(b"start")).await.unwrap();
        let mut samples = Vec::new();
        let mut start = Instant::now();
        for seq in 0..COUNT + WARMUP {
            let packet = rx.next().await.unwrap().unwrap();
            let data = packet.payload();
            assert_eq!(data.len(), SIZE);
            assert_eq!(&data[..8], &(seq as u64).to_le_bytes());
            if seq == WARMUP {
                start = Instant::now();
            }
            if seq >= WARMUP && seq % 8 == 0 {
                let sent = u64::from_le_bytes(data[8..16].try_into().unwrap());
                samples.push(epoch.elapsed().as_micros() as u64 - sent);
            }
            if (seq + 1) % BATCH == 0 {
                window.add_permits(BATCH);
            }
        }
        let mbps = (COUNT * SIZE) as f64 * 8e-6 / start.elapsed().as_secs_f64();
        samples.sort_unstable();
        eprintln!(
            "quic window=256 p50={}us p99={}us payload={mbps:.1}Mbps",
            samples[samples.len() / 2],
            samples[samples.len() * 99 / 100]
        );
        tx.send(control(b"done")).await.unwrap();
        server.await.unwrap();
    })
    .await
    .expect("reverse QUIC stream stalled");
}
