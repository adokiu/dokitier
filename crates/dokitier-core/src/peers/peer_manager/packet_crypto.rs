//! Process independent packets in parallel, with a single ordered delivery point.
use super::{Encryptor, PacketType, PeerId, ZCPacket, ip_hops};
use crate::tunnel::encrypt::Error;
use std::sync::Arc;
use tokio::runtime::Handle;

const CHUNK: usize = 8;

pub(super) fn can_split(len: usize, runtime: &Handle) -> bool {
    len >= CHUNK * 2 && runtime.metrics().num_workers() > 1
}

pub(super) fn local_data(packet: &ZCPacket, local: PeerId) -> bool {
    packet.buf_len() >= 512
        && packet.peer_manager_header().is_some_and(|hdr| {
            hdr.packet_type == PacketType::Data as u8
                && hdr.to_peer_id.get() == local
                && hdr.is_encrypted()
                && ip_hops::token(packet).is_none()
        })
}

pub(super) async fn process<T: Send + 'static>(
    batch: &mut Vec<T>,
    runtime: &Handle,
    cipher: &Arc<dyn Encryptor>,
    apply: fn(&dyn Encryptor, &mut T) -> Result<(), Error>,
) {
    let run = move |cipher: &dyn Encryptor, packets: &mut Vec<T>| {
        packets.retain_mut(|packet| match apply(cipher, packet) {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(?err, "dropping packet after cipher failure");
                false
            }
        });
    };
    if !can_split(batch.len(), runtime) {
        run(cipher.as_ref(), batch);
        return;
    }
    // The caller works on the first chunk. Spawn only the existing suffixes,
    // bounded by the receive batch and the instance's worker count.
    let workers = runtime.metrics().num_workers().min(batch.len() / CHUNK);
    let width = batch.len() / workers;
    let extra = batch.len() % workers;
    let mut jobs = Vec::with_capacity(workers - 1);
    for index in (1..workers).rev() {
        let mut chunk = batch.split_off(index * width + index.min(extra));
        let cipher = cipher.clone();
        jobs.push(runtime.spawn(async move {
            run(cipher.as_ref(), &mut chunk);
            chunk
        }));
    }
    run(cipher.as_ref(), batch);
    for job in jobs.into_iter().rev() {
        match job.await {
            Ok(chunk) => batch.extend(chunk),
            Err(err) => tracing::error!(?err, "dropping failed cipher batch"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(n: u8, size: usize) -> ZCPacket {
        let mut packet = ZCPacket::new_with_payload(&vec![n; size]);
        packet.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        packet
    }

    #[test]
    fn excludes_small_packets_relays_and_control_traffic() {
        let mut packet = data(0, 1300);
        assert!(!local_data(&packet, 2));
        packet
            .mut_peer_manager_header()
            .unwrap()
            .set_encrypted(true);
        assert!(local_data(&packet, 2));
        assert!(!local_data(&packet, 3));
        packet.mut_peer_manager_header().unwrap().packet_type = PacketType::Ping as u8;
        assert!(!local_data(&packet, 2));
        let mut ack = data(0, 64);
        ack.mut_peer_manager_header().unwrap().set_encrypted(true);
        assert!(!local_data(&ack, 2));
    }

    #[cfg(feature = "aes-gcm")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ordered_parallel_roundtrip_drops_only_the_invalid_frame() {
        let rt = Handle::current();
        let cipher = crate::tunnel::encrypt::create_encryptor("aes-gcm", [9; 16], [7; 32]);
        for count in [1u8, 15, 16, 25, 32, 33] {
            assert_eq!(can_split(count.into(), &rt), count >= 16);
            let mut packets = (0..count).map(|n| data(n, 1300)).collect();
            process(&mut packets, &rt, &cipher, |c, p| c.encrypt(p)).await;
            assert!(packets.iter().all(|p| local_data(p, 2)));
            if count > 1 {
                packets[1].mut_payload()[0] ^= 1;
            }
            process(&mut packets, &rt, &cipher, |c, p| c.decrypt(p)).await;
            let expected: Vec<_> = (0..count).filter(|n| *n != 1).collect();
            assert_eq!(packets.len(), expected.len());
            for (packet, n) in packets.iter().zip(expected) {
                assert_eq!(packet.payload(), [n; 1300]);
                assert!(!packet.peer_manager_header().unwrap().is_encrypted());
            }
        }
    }
}
