//! Run with cargo test -p dokitier --lib loaded_rtt -- --ignored --nocapture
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

async fn echo_client(scheme: &str) -> (Box<dyn Tunnel>, tokio::task::JoinHandle<()>) {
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
            _tunnel_echo_server(tunnel, false).await;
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
            _tunnel_echo_server(tunnel, false).await;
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
    let (client, task) = echo_client(scheme).await;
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
