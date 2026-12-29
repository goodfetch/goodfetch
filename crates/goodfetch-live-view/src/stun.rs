//! Minimal RFC 5389 STUN Binding client used **only** when
//! `live_view.webrtc.ice_servers` is non-empty (ADR 0043).
//!
//! When `ice_servers` is empty, this module is never invoked, guaranteeing
//! zero DNS lookups, zero UDP datagrams, and zero external connections.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::transport::UdpSocket;
use goodfetch_protocol::live_view::{IceServerScheme, LiveViewIceServer, parse_ice_server_url};

const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_SUCCESS: u16 = 0x0101;
const STUN_MAGIC_COOKIE: u32 = 0x2112_a442;
const STUN_MAGIC_COOKIE_HIGH: u16 = 0x2112;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// Gathers server-reflexive candidates from any `stun:` entries in
/// `ice_servers` over `socket`, bounded by `budget`.
///
/// Returns an empty list immediately when `ice_servers` is empty without
/// performing any DNS lookup or network I/O.
pub(crate) async fn gather_srflx(
    socket: &UdpSocket,
    local_addr: SocketAddr,
    ice_servers: &[LiveViewIceServer],
    clock: Clock,
    budget: Duration,
) -> Vec<SocketAddr> {
    if ice_servers.is_empty() {
        return Vec::new();
    }
    let mut gathered = Vec::new();
    let deadline = clock.now() + budget;
    let mut tx_counter: u32 = 1;

    for server in ice_servers {
        for raw_url in &server.urls {
            if clock.now() >= deadline {
                return gathered;
            }
            let Ok(parsed) = parse_ice_server_url(raw_url) else {
                continue;
            };
            if parsed.scheme != IceServerScheme::Stun {
                continue;
            }
            let port = parsed.port_or_default();
            let Some(target) = resolve_stun_target(parsed.host, port, local_addr.is_ipv6()).await
            else {
                continue;
            };
            let tx_id = make_tx_id(tx_counter);
            tx_counter = tx_counter.wrapping_add(1);
            let request = build_binding_request(tx_id);
            if socket.send_to(&request, target).await.is_err() {
                continue;
            }
            if let Some(mapped) = await_binding_response(socket, tx_id, clock, deadline).await
                && !gathered.contains(&mapped)
            {
                gathered.push(mapped);
            }
        }
    }
    gathered
}

async fn resolve_stun_target(host: &str, port: u16, want_v6: bool) -> Option<SocketAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return (ip.is_ipv6() == want_v6).then_some(SocketAddr::new(ip, port));
    }
    let addrs = tokio::net::lookup_host((host, port)).await.ok()?;
    addrs.into_iter().find(|addr| addr.is_ipv6() == want_v6)
}

fn make_tx_id(counter: u32) -> [u8; 12] {
    let mut id = [0_u8; 12];
    id[0..4].copy_from_slice(b"GFST");
    id[4..8].copy_from_slice(&counter.to_be_bytes());
    id[8..12].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    id
}

fn build_binding_request(tx_id: [u8; 12]) -> [u8; 20] {
    let mut packet = [0_u8; 20];
    packet[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    packet[2..4].copy_from_slice(&0_u16.to_be_bytes());
    packet[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    packet[8..20].copy_from_slice(&tx_id);
    packet
}

async fn await_binding_response(
    socket: &UdpSocket,
    expected_tx_id: [u8; 12],
    clock: Clock,
    deadline: tokio::time::Instant,
) -> Option<SocketAddr> {
    let mut buf = [0_u8; 512];
    loop {
        let received = tokio::select! {
            biased;
            () = clock.sleep_until(deadline) => return None,
            res = socket.recv_from(&mut buf) => res.ok()?,
        };
        let (len, _) = received;
        if let Some(addr) = parse_binding_response(&buf[..len], expected_tx_id) {
            return Some(addr);
        }
    }
}

fn parse_binding_response(packet: &[u8], expected_tx_id: [u8; 12]) -> Option<SocketAddr> {
    if packet.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([packet[0], packet[1]]);
    let msg_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    let cookie = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    if msg_type != STUN_BINDING_SUCCESS
        || cookie != STUN_MAGIC_COOKIE
        || packet[8..20] != expected_tx_id
        || packet.len() < 20 + msg_len
    {
        return None;
    }
    let mut cursor = 20;
    let end = 20 + msg_len;
    let mut fallback_mapped = None;
    while cursor + 4 <= end {
        let attr_type = u16::from_be_bytes([packet[cursor], packet[cursor + 1]]);
        let attr_len = usize::from(u16::from_be_bytes([packet[cursor + 2], packet[cursor + 3]]));
        cursor += 4;
        if cursor + attr_len > end {
            break;
        }
        let body = &packet[cursor..cursor + attr_len];
        if attr_type == ATTR_XOR_MAPPED_ADDRESS
            && let Some(addr) = parse_address_attr(body, Some(expected_tx_id))
        {
            return Some(addr);
        }
        if attr_type == ATTR_MAPPED_ADDRESS && fallback_mapped.is_none() {
            fallback_mapped = parse_address_attr(body, None);
        }
        // RFC 5389 attributes are padded to 4-byte boundaries.
        cursor += (attr_len + 3) & !3;
    }
    fallback_mapped
}

fn parse_address_attr(body: &[u8], xor_tx_id: Option<[u8; 12]>) -> Option<SocketAddr> {
    if body.len() < 4 {
        return None;
    }
    let family = body[1];
    let raw_port = u16::from_be_bytes([body[2], body[3]]);
    let port = match xor_tx_id {
        Some(_) => raw_port ^ STUN_MAGIC_COOKIE_HIGH,
        None => raw_port,
    };
    match family {
        0x01 if body.len() >= 8 => {
            let mut octets = [body[4], body[5], body[6], body[7]];
            if xor_tx_id.is_some() {
                let cookie_bytes = STUN_MAGIC_COOKIE.to_be_bytes();
                for (b, c) in octets.iter_mut().zip(cookie_bytes) {
                    *b ^= c;
                }
            }
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(octets)), port))
        }
        0x02 if body.len() >= 20 => {
            let mut octets = [0_u8; 16];
            octets.copy_from_slice(&body[4..20]);
            if let Some(tx_id) = xor_tx_id {
                let mut mask = [0_u8; 16];
                mask[0..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
                mask[4..16].copy_from_slice(&tx_id);
                for (b, m) in octets.iter_mut().zip(mask) {
                    *b ^= m;
                }
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use super::{
        ATTR_XOR_MAPPED_ADDRESS, STUN_BINDING_SUCCESS, STUN_MAGIC_COOKIE, STUN_MAGIC_COOKIE_HIGH,
        build_binding_request, make_tx_id, parse_binding_response,
    };

    #[test]
    fn parses_xor_mapped_ipv4_stun_response() {
        let tx_id = make_tx_id(7);
        let req = build_binding_request(tx_id);
        assert_eq!(&req[8..20], &tx_id);

        let expected = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 42)), 51234);
        let xor_port = expected.port() ^ STUN_MAGIC_COOKIE_HIGH;
        let mut xor_ip = [203, 0, 113, 42];
        for (b, c) in xor_ip.iter_mut().zip(STUN_MAGIC_COOKIE.to_be_bytes()) {
            *b ^= c;
        }

        let mut resp = Vec::new();
        resp.extend_from_slice(&STUN_BINDING_SUCCESS.to_be_bytes());
        resp.extend_from_slice(&12_u16.to_be_bytes());
        resp.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        resp.extend_from_slice(&tx_id);
        resp.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        resp.extend_from_slice(&8_u16.to_be_bytes());
        resp.extend_from_slice(&[0x00, 0x01]);
        resp.extend_from_slice(&xor_port.to_be_bytes());
        resp.extend_from_slice(&xor_ip);

        assert_eq!(parse_binding_response(&resp, tx_id), Some(expected));
    }
}
