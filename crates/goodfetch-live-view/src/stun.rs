//! Minimal RFC 5389 STUN Binding client used **only** when
//! `live_view.webrtc.ice_servers` is non-empty (ADR 0043).
//!
//! When `ice_servers` is empty, this module is never invoked, guaranteeing
//! zero DNS lookups, zero UDP datagrams, and zero external connections.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::transport::UdpSocket;
use goodfetch_engine::waits::{at_least_one_ms, saturating_deadline};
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
    let stun_targets: Vec<(&str, u16)> = ice_servers
        .iter()
        .flat_map(|server| server.urls.iter())
        .filter_map(|raw_url| {
            let parsed = parse_ice_server_url(raw_url).ok()?;
            (parsed.scheme == IceServerScheme::Stun)
                .then_some((parsed.host, parsed.port_or_default()))
        })
        .collect();
    if stun_targets.is_empty() {
        return Vec::new();
    }

    let mut gathered = Vec::new();
    let deadline = saturating_deadline(clock.now(), budget);
    let total_targets = stun_targets.len();
    let mut tx_counter: u32 = 1;

    for (index, (host, port)) in stun_targets.into_iter().enumerate() {
        let now = clock.now();
        if now >= deadline {
            return gathered;
        }
        let remaining = deadline.saturating_duration_since(now);
        let remaining_servers = u32::try_from(total_targets - index)
            .unwrap_or(u32::MAX)
            .max(1);
        let per_server_budget = at_least_one_ms(remaining / remaining_servers).min(remaining);
        let server_deadline = saturating_deadline(now, per_server_budget).min(deadline);

        let Some(target) =
            resolve_stun_target(host, port, local_addr.is_ipv6(), clock, server_deadline).await
        else {
            continue;
        };
        if clock.now() >= server_deadline {
            continue;
        }
        let tx_id = make_tx_id(tx_counter);
        tx_counter = tx_counter.wrapping_add(1);
        let request = build_binding_request(tx_id);
        if socket.send_to(&request, target).await.is_err() {
            continue;
        }
        if let Some(mapped) = await_binding_response(socket, tx_id, clock, server_deadline).await
            && !gathered.contains(&mapped)
        {
            gathered.push(mapped);
        }
    }
    gathered
}

async fn resolve_stun_target(
    host: &str,
    port: u16,
    want_v6: bool,
    clock: Clock,
    deadline: tokio::time::Instant,
) -> Option<SocketAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return (ip.is_ipv6() == want_v6).then_some(SocketAddr::new(ip, port));
    }
    let addrs = tokio::select! {
        biased;
        () = clock.sleep_until(deadline) => return None,
        res = tokio::net::lookup_host((host, port)) => res.ok()?,
    };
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
    if port == 0 {
        return None;
    }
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
    use std::time::{Duration, SystemTime};

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::transport::bind_udp;
    use goodfetch_protocol::live_view::LiveViewIceServer;

    use super::{
        ATTR_MAPPED_ADDRESS, ATTR_XOR_MAPPED_ADDRESS, STUN_BINDING_SUCCESS, STUN_MAGIC_COOKIE,
        STUN_MAGIC_COOKIE_HIGH, build_binding_request, gather_srflx, make_tx_id,
        parse_binding_response, resolve_stun_target,
    };

    fn build_xor_mapped_response(tx_id: [u8; 12], mapped: SocketAddr) -> Vec<u8> {
        let IpAddr::V4(ip) = mapped.ip() else {
            panic!("test helper expects IPv4 address");
        };
        let xor_port = mapped.port() ^ STUN_MAGIC_COOKIE_HIGH;
        let mut xor_ip = ip.octets();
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
        resp
    }

    #[test]
    fn parses_xor_mapped_ipv4_stun_response() {
        let tx_id = make_tx_id(7);
        let req = build_binding_request(tx_id);
        assert_eq!(&req[8..20], &tx_id);

        let expected = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 42)), 51234);
        let resp = build_xor_mapped_response(tx_id, expected);

        assert_eq!(parse_binding_response(&resp, tx_id), Some(expected));
    }

    #[test]
    fn rejects_mapped_and_xor_mapped_addresses_with_port_zero() {
        let tx_id = make_tx_id(9);

        // XOR-MAPPED-ADDRESS IPv4 with port == 0.
        let xor_zero = build_xor_mapped_response(
            tx_id,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 42)), 0),
        );
        assert_eq!(parse_binding_response(&xor_zero, tx_id), None);

        // MAPPED-ADDRESS IPv4 with port == 0.
        let mut mapped_zero = Vec::new();
        mapped_zero.extend_from_slice(&STUN_BINDING_SUCCESS.to_be_bytes());
        mapped_zero.extend_from_slice(&12_u16.to_be_bytes());
        mapped_zero.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        mapped_zero.extend_from_slice(&tx_id);
        mapped_zero.extend_from_slice(&ATTR_MAPPED_ADDRESS.to_be_bytes());
        mapped_zero.extend_from_slice(&8_u16.to_be_bytes());
        mapped_zero.extend_from_slice(&[0x00, 0x01, 0x00, 0x00, 203, 0, 113, 42]);
        assert_eq!(parse_binding_response(&mapped_zero, tx_id), None);

        // XOR-MAPPED-ADDRESS IPv6 with port == 0 (0 ^ magic_cookie_high == magic_cookie_high).
        let xor_port_zero = STUN_MAGIC_COOKIE_HIGH;
        let mut mask = [0_u8; 16];
        mask[0..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        mask[4..16].copy_from_slice(&tx_id);
        let mut xor_v6 = std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1).octets();
        for (b, m) in xor_v6.iter_mut().zip(mask) {
            *b ^= m;
        }
        let mut xor_v6_zero = Vec::new();
        xor_v6_zero.extend_from_slice(&STUN_BINDING_SUCCESS.to_be_bytes());
        xor_v6_zero.extend_from_slice(&24_u16.to_be_bytes());
        xor_v6_zero.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        xor_v6_zero.extend_from_slice(&tx_id);
        xor_v6_zero.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        xor_v6_zero.extend_from_slice(&20_u16.to_be_bytes());
        xor_v6_zero.extend_from_slice(&[0x00, 0x02]);
        xor_v6_zero.extend_from_slice(&xor_port_zero.to_be_bytes());
        xor_v6_zero.extend_from_slice(&xor_v6);
        assert_eq!(parse_binding_response(&xor_v6_zero, tx_id), None);
    }

    async fn respond_once_with_mapped(
        server: &goodfetch_engine::transport::UdpSocket,
        mapped: SocketAddr,
    ) {
        let mut buf = [0_u8; 512];
        let (len, from) = server.recv_from(&mut buf).await.unwrap();
        assert!(len >= 20);
        let mut tx_id = [0_u8; 12];
        tx_id.copy_from_slice(&buf[8..20]);
        let resp = build_xor_mapped_response(tx_id, mapped);
        server.send_to(&resp, from).await.unwrap();
    }

    #[test]
    fn caps_per_server_wait_so_second_stun_server_succeeds_after_first_times_out() {
        goodfetch_test_support::real_time_runtime().block_on(async {
            let client = bind_udp(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap();
            let local_addr = client.local_address().unwrap();

            // Server 1 accepts packets silently (never replies).
            let silent_server = bind_udp(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap();
            let silent_addr = silent_server.local_address().unwrap();

            // Server 2 answers the STUN Binding request with a known mapped address.
            let live_server = bind_udp(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap();
            let live_addr = live_server.local_address().unwrap();
            let expected_mapped =
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 23)), 45678);

            let ice_servers = vec![LiveViewIceServer {
                urls: vec![format!("stun:{silent_addr}"), format!("stun:{live_addr}")],
                username: None,
                credential: None,
            }];

            let (gathered, ()) = tokio::join!(
                gather_srflx(
                    &client,
                    local_addr,
                    &ice_servers,
                    Clock::system(),
                    Duration::from_millis(400),
                ),
                respond_once_with_mapped(&live_server, expected_mapped),
            );
            assert_eq!(gathered, vec![expected_mapped]);
        });
    }

    #[test]
    fn saturating_deadline_handles_max_budget_without_panicking() {
        goodfetch_test_support::real_time_runtime().block_on(async {
            let client = bind_udp(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap();
            let local_addr = client.local_address().unwrap();

            let live_server = bind_udp(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap();
            let live_addr = live_server.local_address().unwrap();
            let expected_mapped =
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 99)), 54321);

            let ice_servers = vec![LiveViewIceServer {
                urls: vec![format!("stun:{live_addr}")],
                username: None,
                credential: None,
            }];

            let (gathered, ()) = tokio::join!(
                gather_srflx(
                    &client,
                    local_addr,
                    &ice_servers,
                    Clock::system(),
                    Duration::from_millis(u64::MAX),
                ),
                respond_once_with_mapped(&live_server, expected_mapped),
            );
            assert_eq!(gathered, vec![expected_mapped]);
        });
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "paused test Clock verifies lookup_host races cleanly against an expired deadline without network I/O"
    )]
    fn resolve_stun_target_respects_deadline_when_clock_expired() {
        goodfetch_test_support::runtime().block_on(async {
            let clock = Clock::paused(SystemTime::UNIX_EPOCH);
            let expired = clock.now();
            let resolved =
                resolve_stun_target("stun.example.invalid", 3478, false, clock, expired).await;
            assert_eq!(resolved, None);
        });
    }
}
