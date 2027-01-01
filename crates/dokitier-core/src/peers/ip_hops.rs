//! The inner IP header stays encrypted in transit. The mesh counter starts at
//! one, so at relay N the effective incoming TTL is original_ttl - (N - 1).
//! Apply that delta once after decryption, including hops through older peers.
//! For packets that can expire inside the mesh, carry a random quote reference
//! outside the ciphertext. Only the ingress holds the bytes quoted by ICMP.
use std::{collections::VecDeque, net::IpAddr, sync::Mutex, time::Duration};

use quanta::Instant;

use crate::packet::{PacketType, ZCPacket, ip};

const TOKEN_FLAG: u32 = 1 << 31; // Unused high bit of the uncompressed length.
const IPV6: u64 = 1 << 55;
const ID_MASK: u64 = IPV6 - 1;
const MAX_QUOTES: usize = 2048;
const QUOTE_LIFETIME: Duration = Duration::from_secs(15);

struct Quote {
    token: u64,
    created: Instant,
    packet: Vec<u8>,
}

#[derive(Default)]
pub(super) struct IpHops {
    quotes: Mutex<VecDeque<Quote>>,
    replies: Mutex<Option<(Instant, u32)>>,
}

impl IpHops {
    pub fn prepare(&self, msg: &mut ZCPacket, mesh_limit: u8) {
        if !msg
            .peer_manager_header()
            .is_some_and(|h| h.packet_type == PacketType::Data as u8)
        {
            return;
        }
        let packet = msg.payload();
        let Some((limit, v6)) = hop_limit(packet) else {
            return;
        };
        // Higher limits outlive the configured loop guard. Include the first
        // 32 hops even when peers use different budgets. Ordinary 64/128 TTL
        // traffic on the default mesh needs neither a trailer nor a cache entry.
        if limit > mesh_limit.max(32) {
            return;
        }
        let Some(parsed) = ip::parse_ip_packet(packet).filter(|p| p.has_valid_length) else {
            return;
        };
        // The high byte is the original limit, followed by the family bit and
        // a 55-bit one-use identifier. Never expose the IP or transport headers.
        let mut token = (u64::from(limit) << 56) | if v6 { IPV6 } else { 0 };
        // ID zero means "drop silently" for fragments and ICMP errors.
        if may_send_error(&parsed) {
            token |= (rand::random::<u64>() & ID_MASK).max(1);
            let quote_len = if v6 {
                1280 - 40 - 8
            } else {
                usize::from(packet[0] & 15) * 4 + 8
            };
            let mut quote = packet[..packet.len().min(quote_len)].to_vec();
            // Quote the datagram as received on the expiring hop.
            set_limit(&mut quote, 1);
            let mut quotes = self.quotes.lock().unwrap();
            if quotes.len() >= MAX_QUOTES {
                quotes.pop_front();
            }
            quotes.push_back(Quote {
                token,
                created: Instant::now(),
                packet: quote,
            });
        }
        msg.hop_token = Some(token);
    }

    pub fn prune(&self) {
        let mut quotes = self.quotes.lock().unwrap();
        while quotes
            .front()
            .is_some_and(|q| q.created.elapsed() >= QUOTE_LIFETIME)
        {
            quotes.pop_front();
        }
    }

    pub fn allow_reply(&self) -> bool {
        let mut state = self.replies.lock().unwrap();
        let window = state.get_or_insert_with(|| (Instant::now(), 0));
        if window.0.elapsed() >= Duration::from_secs(1) {
            *window = (Instant::now(), 0);
        }
        if window.1 >= 100 {
            return false;
        }
        window.1 += 1;
        true
    }

    /// Complete the relay's Time Exceeded message using the local quote.
    pub fn complete(&self, body: &[u8], relay: IpAddr) -> Option<ZCPacket> {
        let token = u64::from_be_bytes(body.get(..8)?.try_into().ok()?);
        if is_v6(token) != relay.is_ipv6() || relay.is_unspecified() || relay.is_multicast() {
            return None;
        }
        let addr = &body[8..];
        match relay {
            IpAddr::V4(ip) if ip.octets() == addr => {}
            IpAddr::V6(ip) if ip.octets() == addr => {}
            _ => return None,
        }
        let quote = {
            let mut quotes = self.quotes.lock().unwrap();
            let index = quotes.iter().position(|q| q.token == token)?;
            quotes.remove(index)?
        };
        if quote.created.elapsed() >= QUOTE_LIFETIME {
            return None;
        }
        Some(time_exceeded(relay, &quote.packet))
    }
}

fn may_send_error(p: &ip::ParsedIpPacket<'_>) -> bool {
    if p.is_non_initial_fragment
        || p.src_ip.is_unspecified()
        || p.src_ip.is_multicast()
        || p.dst_ip.is_multicast()
        || p.dst_ip.is_unspecified()
        || matches!(p.src_ip, IpAddr::V4(a) if a.is_broadcast())
        || matches!(p.dst_ip, IpAddr::V4(a) if a.is_broadcast())
    {
        return false;
    }
    match (p.src_ip, p.protocol) {
        (IpAddr::V4(_), ip::IP_PROTO_ICMP) => {
            matches!(p.transport_payload.first(), Some(0 | 8 | 13..=18))
        }
        (IpAddr::V6(_), ip::IP_PROTO_ICMPV6) => p
            .transport_payload
            .first()
            .is_some_and(|&ty| ty >= 128 && ty != 137),
        (_, ip::IP_PROTO_UNSPECIFIED) => false,
        _ => true,
    }
}

pub(super) fn append_token(msg: &mut ZCPacket, token: u64) {
    let h = msg.mut_peer_manager_header().unwrap();
    h.len.set(h.len.get() | TOKEN_FLAG);
    msg.mut_inner().extend_from_slice(&token.to_be_bytes());
}

pub(super) fn token(msg: &ZCPacket) -> Option<u64> {
    let h = msg.peer_manager_header()?;
    if h.packet_type != PacketType::Data as u8 || h.len.get() & TOKEN_FLAG == 0 {
        return None;
    }
    Some(u64::from_be_bytes(*msg.payload().last_chunk::<8>()?))
}

pub(super) fn strip_token(msg: &mut ZCPacket) {
    let h = msg.mut_peer_manager_header().unwrap();
    h.len.set(h.len.get() & !TOKEN_FLAG);
    let len = msg.buf_len() - 8;
    msg.mut_inner().truncate(len);
}

pub(super) fn expired(token: u64, counter: u8) -> bool {
    counter >= (token >> 56) as u8
}

pub(super) fn should_reply(token: u64, counter: u8) -> bool {
    // Never attribute an expiry skipped by a legacy hop to a later relay.
    token & ID_MASK != 0 && counter == (token >> 56) as u8
}

pub(super) fn is_v6(token: u64) -> bool {
    token & IPV6 != 0
}

pub(super) fn expiry_message(token: u64, relay: IpAddr) -> ZCPacket {
    let mut msg = ZCPacket::new_with_payload(&token.to_be_bytes());
    match relay {
        IpAddr::V4(ip) => msg.mut_inner().extend_from_slice(&ip.octets()),
        IpAddr::V6(ip) => msg.mut_inner().extend_from_slice(&ip.octets()),
    }
    msg
}

fn hop_limit(packet: &[u8]) -> Option<(u8, bool)> {
    match packet.first()? >> 4 {
        4 if packet.len() >= 20 => Some((packet[8], false)),
        6 if packet.len() >= 40 => Some((packet[7], true)),
        _ => None,
    }
}

pub(super) fn apply_hops(packet: &mut [u8], hops: u8) -> bool {
    if hops == 0 {
        return true;
    }
    let Some((limit, _)) = hop_limit(packet) else {
        return true;
    };
    if limit <= hops || crate::instance::packet_io::parse_ip_packet(packet).is_err() {
        return false;
    }
    set_limit(packet, limit - hops);
    true
}

fn set_limit(packet: &mut [u8], limit: u8) {
    if packet[0] >> 4 == 6 {
        packet[7] = limit;
    } else {
        let len = usize::from(packet[0] & 15) * 4;
        packet[8] = limit;
        packet[10..12].fill(0);
        let sum = checksum(&packet[..len], 0);
        packet[10..12].copy_from_slice(&sum);
    }
}

fn checksum(data: &[u8], initial: u32) -> [u8; 2] {
    let mut sum = initial;
    for pair in data.chunks(2) {
        sum += u32::from(u16::from_be_bytes([
            pair[0],
            pair.get(1).copied().unwrap_or(0),
        ]));
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    (!(sum as u16)).to_be_bytes()
}

fn time_exceeded(relay: IpAddr, quote: &[u8]) -> ZCPacket {
    let offset = if relay.is_ipv4() { 20 } else { 40 };
    let len = offset + 8 + quote.len();
    let mut packet = vec![0; len];
    packet[offset + 8..].copy_from_slice(quote);
    let sum = match relay {
        IpAddr::V4(ip) => {
            packet[0] = 0x45;
            packet[2..4].copy_from_slice(&(len as u16).to_be_bytes());
            packet[9] = ip::IP_PROTO_ICMP;
            packet[12..16].copy_from_slice(&ip.octets());
            packet[16..20].copy_from_slice(&quote[12..16]);
            set_limit(&mut packet, 64);
            packet[20] = 11;
            checksum(&packet[20..], 0)
        }
        IpAddr::V6(ip) => {
            let payload_len = (len - 40) as u16;
            packet[0] = 0x60;
            packet[4..6].copy_from_slice(&payload_len.to_be_bytes());
            packet[6] = ip::IP_PROTO_ICMPV6;
            packet[7] = 64;
            packet[8..24].copy_from_slice(&ip.octets());
            packet[24..40].copy_from_slice(&quote[8..24]);
            packet[40] = 3;
            // Both addresses are contiguous with ICMPv6; seed the sum with
            // the remaining nonzero words of the IPv6 pseudo-header.
            checksum(
                &packet[8..],
                u32::from(payload_len) + u32::from(ip::IP_PROTO_ICMPV6),
            )
        }
    };
    packet[offset + 2..offset + 4].copy_from_slice(&sum);
    ZCPacket::new_with_payload(&packet)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe() -> ZCPacket {
        let mut data = [0u8; 36];
        data[0] = 0x46;
        data[3] = 36;
        data[9] = 17;
        data[12..20].copy_from_slice(&[10, 0, 0, 1, 10, 0, 0, 4]);
        data[20..24].copy_from_slice(&[1, 1, 0, 0]);
        data[24..32].copy_from_slice(&[0xae, 0xab, 0x80, 0x01, 0, 12, 0, 0]);
        set_limit(&mut data, 2);
        let mut msg = ZCPacket::new_with_payload(&data);
        msg.fill_peer_manager_hdr(1, 4, PacketType::Data as u8);
        msg
    }

    #[test]
    fn direct_and_legacy_delivery_respect_inner_limit() {
        let mut msg = probe();
        let unchanged = msg.payload().to_vec();
        assert!(apply_hops(msg.mut_payload(), 0));
        assert_eq!(msg.payload(), unchanged);
        assert!(!apply_hops(msg.mut_payload(), 2));
        assert!(apply_hops(msg.mut_payload(), 1));
        assert_eq!(msg.payload()[8], 1);
        assert_eq!(checksum(&msg.payload()[..24], 0), [0, 0]);
        assert_eq!(&msg.payload()[20..], &unchanged[20..]);
    }

    #[test]
    fn ipv4_time_exceeded_quotes_options_and_ports_once() {
        let hops = IpHops::default();
        let mut msg = probe();
        hops.prepare(&mut msg, 16);
        let id = msg.hop_token.take().unwrap();
        let original = msg.clone();
        append_token(&mut msg, id);
        assert_eq!(token(&msg), Some(id));
        assert!(!expired(id, 1));
        assert!(expired(id, 2));
        assert!(should_reply(id, 2));
        assert!(!should_reply(id, 3));
        strip_token(&mut msg);
        assert_eq!(msg.tunnel_payload(), original.tunnel_payload());
        let relay = "10.0.0.3".parse().unwrap();
        let notice = expiry_message(id, relay);
        assert!(
            hops.complete(notice.payload(), "10.0.0.2".parse().unwrap())
                .is_none()
        );
        let icmp = hops.complete(notice.payload(), relay).unwrap();
        assert!(hops.complete(notice.payload(), relay).is_none());
        let data = icmp.payload();
        assert_eq!(data.len(), 60);
        assert_eq!(checksum(&data[..20], 0), [0, 0]);
        assert_eq!(checksum(&data[20..], 0), [0, 0]);
        assert_eq!(checksum(&data[28..52], 0), [0, 0]);
        assert_eq!(data[36], 1);
        assert_eq!(&data[48..], &original.payload()[20..32]);
    }

    #[test]
    fn ipv6_quote_is_bounded_and_pseudo_header_checksums_verify() {
        for len in [49, 1499] {
            let mut data = vec![0; len];
            data[0] = 0x60;
            data[4..6].copy_from_slice(&((len - 40) as u16).to_be_bytes());
            data[6] = 58;
            data[7] = 1;
            data[8] = 0xfd;
            data[23] = 1;
            data[24] = 0xfd;
            data[39] = 4;
            data[40] = 128;
            data[len - 1] = 3;
            let mut msg = ZCPacket::new_with_payload(&data);
            msg.fill_peer_manager_hdr(1, 4, PacketType::Data as u8);
            let hops = IpHops::default();
            hops.prepare(&mut msg, 16);
            let relay = "fd00::2".parse().unwrap();
            let notice = expiry_message(msg.hop_token.unwrap(), relay);
            let reply = hops.complete(notice.payload(), relay).unwrap();
            let bytes = reply.payload();
            assert_eq!(bytes.len(), (48 + len).min(1280));
            let mut pseudo = bytes[8..40].to_vec();
            pseudo.extend_from_slice(&((bytes.len() - 40) as u32).to_be_bytes());
            pseudo.extend_from_slice(&[0, 0, 0, 58]);
            pseudo.extend_from_slice(&bytes[40..]);
            assert_eq!(checksum(&pseudo, 0), [0, 0]);
            assert_eq!(&bytes[48..], &data[..bytes.len() - 48]);
        }
    }

    #[test]
    fn no_recursive_errors_or_control_packet_changes() {
        let hops = IpHops::default();
        for (offset, value) in [(7, 1), (16, 224), (24, 11)] {
            let mut p = probe();
            p.mut_payload()[9] = 1;
            p.mut_payload()[24] = 8;
            p.mut_payload()[offset] = value;
            hops.prepare(&mut p, 16);
            assert!(!should_reply(p.hop_token.unwrap(), 2));
            assert!(hops.quotes.lock().unwrap().is_empty());
        }
        let mut p = probe();
        p.fill_peer_manager_hdr(1, 4, PacketType::RpcReq as u8);
        hops.prepare(&mut p, 16);
        assert!(p.hop_token.is_none());
    }
}
