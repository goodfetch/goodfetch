//! The DNS fixture (ADR 0067: rebinding is tested against it, never a public
//! rebinding service), on its own UDP and TCP address, and the zone it answers
//! from, which the forward proxies resolve through too. An answer has a TTL of
//! 0, so a resolver asks again each time, unless its name declares one:
//!
//! - each host name the Proving ground serves resolves to its address;
//! - a name under `alternating.dns.test` answers the entries its labels
//!   declare in turn, one per query of each record type, as
//!   `93-184-215-14.127-0-0-1.alternating.dns.test` alternates between a
//!   public-looking address and a private one;
//! - a name under `mixed.dns.test` answers all of them at once;
//! - `drop-dns.test` (and its subdomains) is strictly scoped for hostile DNS
//!   tests: `drop-dns.test` and unlisted subdomains silently drop queries with
//!   no reply, while `slow.drop-dns.test` and `delay-<ms>.drop-dns.test` delay
//!   their answer asynchronously without delaying any standard Proving ground
//!   hostname.
//!
//! An entry is an address, `nodata` (the name exists with no records of the
//! queried type, `NOERROR` / RFC 1034 NODATA), `nx` (the name does not exist,
//! `NXDOMAIN`) or `servfail` (a server failure, `SERVFAIL`). An IPv4 label is
//! its four numbers joined by `-`; an IPv6 label is its 32 hexadecimal digits;
//! an A query takes the IPv4 addresses and an AAAA query the IPv6 ones, and
//! both take every `nodata`, `nx` and `servfail`. A label `ttl-<seconds>` gives
//! the name's answers that TTL, and its negative answers (RFC 2308) an SOA
//! whose TTL and minimum are that TTL, so a resolver may keep them as long.
//! Any other name does not exist.
//!
//! Every query is recorded in the connection record with the address it
//! came from, so a test sees which local address a resolver asked from.
#![expect(
    clippy::disallowed_types,
    reason = "the DNS fixture opens its own UDP and TCP sockets, outside the engine's transport (ADR 0060)"
)]

mod message;

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::observation::Observations;
use crate::sync::{AtomicU64, Mutex, Ordering};

use self::message::{AAAA, Rcode, Refusal};

/// The zone whose names answer their addresses in turn.
const ALTERNATING: &str = ".alternating.dns.test";
/// The zone whose names answer all their addresses at once.
const MIXED: &str = ".mixed.dns.test";
/// The dedicated hostile hostname (and zone) whose queries are silently dropped
/// or delayed; no other Proving ground hostname is affected.
const DROP_DNS_HOST: &str = "drop-dns.test";
const DROP_DNS_SUFFIX: &str = ".drop-dns.test";
/// Default delay for `slow.drop-dns.test`.
const SLOW_DNS_DELAY: Duration = Duration::from_secs(2);
/// Upper bound for `delay-<ms>.drop-dns.test` so delayed tasks remain bounded.
const MAX_SLOW_DNS_DELAY_MS: u64 = 30_000;

/// The most alternating names whose turn is kept (STYLE.md: every buffer is
/// bounded); a name beyond them answers its first address each time.
const ROTATION_LIMIT: usize = 100_000;

/// The largest message read; a larger one is cut and read as malformed.
const MESSAGE_LIMIT: usize = 4096;

/// How many ephemeral ports are tried in each OS-allocated phase (UDP:0->TCP(p),
/// then TCP:0->UDP(p)) while holding failed sockets so the OS advances past
/// excluded or busy ports.
const EPHEMERAL_PHASE_ATTEMPTS: usize = 32;

/// Start and size of the IANA dynamic/ephemeral port range (`49152..=65535`).
const DYNAMIC_PORT_START: u16 = 49_152;
const DYNAMIC_PORT_COUNT: usize = 16_384;

/// Odd stride coprime with `DYNAMIC_PORT_COUNT` (`2^14`) and wider than
/// Windows Hyper-V / `WinNAT` 100-port exclusion blocks.
const DYNAMIC_PORT_STRIDE: usize = 257;

/// How many strided dynamic ports Phase 3 probes after Phases 1 and 2 exhaust.
const DYNAMIC_SCAN_ATTEMPTS: usize = 256;

/// Windows Winsock `WSAEACCES` (`10013`), returned when Hyper-V / `WinNAT`
/// excludes the requested TCP or UDP port range.
const WSAEACCES: i32 = 10_013;

/// How many times a UDP reply retries on `ErrorKind::Interrupted`.
const UDP_SEND_ATTEMPTS: usize = 4;

/// An address family, as a record type asks for one.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Family {
    V4,
    V6,
}

impl Family {
    fn of(address: IpAddr) -> Self {
        if address.is_ipv4() {
            Self::V4
        } else {
            Self::V6
        }
    }
}

/// One entry a name under `alternating.dns.test` or `mixed.dns.test`
/// declares.
#[derive(Clone, Copy)]
enum Entry {
    Address(IpAddr),
    NoData,
    NameError,
    ServerFailure,
}

impl Entry {
    /// Whether a query of `family` takes this entry.
    fn answers(self, family: Family) -> bool {
        match self {
            Self::Address(address) => Family::of(address) == family,
            Self::NoData | Self::NameError | Self::ServerFailure => true,
        }
    }
}

/// What the fixture answers one query of one family.
#[derive(Debug, PartialEq, Eq)]
enum Reply {
    /// These addresses, maybe none, each with this TTL.
    Addresses(Vec<IpAddr>, u32),
    /// The name does not exist, a negative answer kept for this TTL.
    NameError(u32),
    /// A server failure.
    ServerFailure,
    /// Silently drop the query without sending any DNS reply (`drop-dns.test`).
    Drop,
    /// Answer with these addresses (TTL 0) after waiting `Duration`
    /// (`slow.drop-dns.test` / `delay-<ms>.drop-dns.test`).
    Delayed(Duration, Vec<IpAddr>),
}

/// What the DNS fixture sends back on the wire for one message.
#[derive(Debug, PartialEq, Eq)]
enum WireResponse {
    /// Send no reply (malformed ignored packet or dropped `drop-dns.test` query).
    Drop,
    /// Send these reply bytes immediately.
    Immediate(Vec<u8>),
    /// Wait `Duration`, then send these reply bytes.
    Delayed(Duration, Vec<u8>),
}

/// Hostile DNS behavior scoped strictly to `drop-dns.test` and `*.drop-dns.test`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DropDns {
    Drop,
    Delayed(Duration),
}

/// Returns the hostile DNS behavior for `name`, or `None` for every hostname
/// outside `drop-dns.test` / `*.drop-dns.test`.
fn drop_dns_behavior(name: &str) -> Option<DropDns> {
    if name == DROP_DNS_HOST {
        return Some(DropDns::Drop);
    }
    let prefix = name.strip_suffix(DROP_DNS_SUFFIX)?;
    if prefix == "slow" {
        return Some(DropDns::Delayed(SLOW_DNS_DELAY));
    }
    if let Some(millis) = prefix
        .strip_prefix("delay-")
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|millis| *millis > 0)
    {
        return Some(DropDns::Delayed(Duration::from_millis(
            millis.min(MAX_SLOW_DNS_DELAY_MS),
        )));
    }
    Some(DropDns::Drop)
}

/// The names the fixture answers.
pub(crate) struct Zone {
    /// The host names the Proving ground serves, in lowercase.
    served: BTreeSet<String>,
    /// The address they resolve to.
    site: IpAddr,
    /// Each alternating name's next turn, per address family.
    turns: Mutex<BTreeMap<(String, Family), usize>>,
}

impl Zone {
    pub(crate) fn new<'a>(served: impl IntoIterator<Item = &'a str>, site: IpAddr) -> Self {
        Self {
            served: served.into_iter().map(str::to_ascii_lowercase).collect(),
            site,
            turns: Mutex::default(),
        }
    }

    /// What `name` answers to a query of one family, which takes its turn.
    fn lookup(&self, name: &str, family: Family) -> Reply {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        if let Some(behavior) = drop_dns_behavior(&name) {
            return match behavior {
                DropDns::Drop => Reply::Drop,
                DropDns::Delayed(delay) => Reply::Delayed(
                    delay,
                    Some(self.site)
                        .filter(|address| Family::of(*address) == family)
                        .into_iter()
                        .collect(),
                ),
            };
        }
        if self.served.contains(&name) {
            return Reply::Addresses(
                Some(self.site)
                    .filter(|address| Family::of(*address) == family)
                    .into_iter()
                    .collect(),
                0,
            );
        }
        let (labels, alternating) = match (name.strip_suffix(ALTERNATING), name.strip_suffix(MIXED))
        {
            (Some(labels), _) => (labels, true),
            (None, Some(labels)) => (labels, false),
            (None, None) => return Reply::NameError(0),
        };
        let Some((entries, ttl)) = declared(labels) else {
            return Reply::NameError(0);
        };
        let entries: Vec<_> = entries
            .into_iter()
            .filter(|entry| entry.answers(family))
            .collect();
        if !alternating || entries.is_empty() {
            return mixed(&entries, ttl);
        }
        let turn = {
            let mut turns = self.turns.lock();
            let key = (name, family);
            if turns.len() >= ROTATION_LIMIT && !turns.contains_key(&key) {
                0
            } else {
                let turn = turns.entry(key).or_default();
                *turn += 1;
                *turn - 1
            }
        };
        mixed(&entries[turn % entries.len()..][..1], ttl)
    }

    /// The address a forward proxy connects to for `host`: the host itself
    /// when it is an address, else its first IPv4 answer, else its first
    /// IPv6 one. Each lookup takes its turn.
    pub(crate) fn resolve(&self, host: &str) -> Option<IpAddr> {
        let literal = host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(address) = literal.parse() {
            return Some(address);
        }
        [Family::V4, Family::V6]
            .into_iter()
            .find_map(|family| match self.lookup(host, family) {
                Reply::Addresses(addresses, _) | Reply::Delayed(_, addresses) => {
                    addresses.into_iter().next()
                }
                Reply::NameError(_) | Reply::ServerFailure | Reply::Drop => None,
            })
    }

    /// The reply to one message, if it gets one.
    fn respond(&self, message: &[u8]) -> WireResponse {
        let query = match message::parse(message) {
            Ok(query) => query,
            Err(Refusal::Ignored) => return WireResponse::Drop,
            Err(Refusal::Answered { id, rcode }) => {
                return WireResponse::Immediate(message::refusal(id, rcode));
            }
        };
        let family = match query.record_type {
            message::A => Some(Family::V4),
            AAAA => Some(Family::V6),
            _ => None,
        };
        let reply = match family {
            Some(family) => self.lookup(&query.name, family),
            // A name that exists answers no record of another type.
            None => match self.lookup(&query.name, Family::V4) {
                Reply::Addresses(_, ttl) => Reply::Addresses(Vec::new(), ttl),
                Reply::Delayed(delay, _) => Reply::Delayed(delay, Vec::new()),
                other => other,
            },
        };
        match reply {
            Reply::Addresses(addresses, ttl) => {
                WireResponse::Immediate(message::answer(&query, Rcode::NoError, &addresses, ttl))
            }
            Reply::NameError(ttl) => {
                WireResponse::Immediate(message::answer(&query, Rcode::NameError, &[], ttl))
            }
            Reply::ServerFailure => {
                WireResponse::Immediate(message::answer(&query, Rcode::ServerFailure, &[], 0))
            }
            Reply::Drop => WireResponse::Drop,
            Reply::Delayed(delay, addresses) => WireResponse::Delayed(
                delay,
                message::answer(&query, Rcode::NoError, &addresses, 0),
            ),
        }
    }
}

/// The entries and the TTL `labels` declare; `None` when a label is none of
/// an entry or a TTL.
fn declared(labels: &str) -> Option<(Vec<Entry>, u32)> {
    let mut entries = Vec::new();
    let mut ttl = 0;
    for label in labels.split('.') {
        match label {
            "nodata" => entries.push(Entry::NoData),
            "nx" => entries.push(Entry::NameError),
            "servfail" => entries.push(Entry::ServerFailure),
            _ => match label.strip_prefix("ttl-") {
                Some(seconds) => ttl = seconds.parse().ok()?,
                None => entries.push(Entry::Address(address(label)?)),
            },
        }
    }
    Some((entries, ttl))
}

/// The reply that answers `entries` at once: a server failure if one is a
/// failure, else `NXDOMAIN` if one is, else every address.
fn mixed(entries: &[Entry], ttl: u32) -> Reply {
    if entries
        .iter()
        .any(|entry| matches!(entry, Entry::ServerFailure))
    {
        return Reply::ServerFailure;
    }
    if entries
        .iter()
        .any(|entry| matches!(entry, Entry::NameError))
    {
        return Reply::NameError(ttl);
    }
    Reply::Addresses(
        entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Address(address) => Some(*address),
                Entry::NoData | Entry::NameError | Entry::ServerFailure => None,
            })
            .collect(),
        ttl,
    )
}

/// An address label: four numbers joined by `-`, or 32 hexadecimal digits.
fn address(label: &str) -> Option<IpAddr> {
    if label.len() == 32 {
        let value = u128::from_str_radix(label, 16).ok()?;
        return Some(IpAddr::V6(Ipv6Addr::from(value)));
    }
    label
        .replace('-', ".")
        .parse::<Ipv4Addr>()
        .ok()
        .filter(|_| label.contains('-'))
        .map(IpAddr::V4)
}

/// The DNS fixture's bound UDP socket and TCP listener on the same address.
pub(crate) struct DnsServer {
    udp: Arc<UdpSocket>,
    tcp: TcpListener,
    zone: Arc<Zone>,
    observations: Arc<Observations>,
}

impl DnsServer {
    /// Binds both TCP and UDP on `address`, port 0 a free port shared by both;
    /// every query it receives is recorded into `observations` with the
    /// address it came from.
    pub(crate) async fn bind(
        address: SocketAddr,
        zone: Arc<Zone>,
        observations: Arc<Observations>,
    ) -> Result<Self> {
        if address.port() != 0 {
            let tcp = TcpListener::bind(address)
                .await
                .with_context(|| format!("binding the DNS fixture's TCP listener on {address}"))?;
            let udp = UdpSocket::bind(address)
                .await
                .with_context(|| format!("binding the DNS fixture's UDP socket on {address}"))?;
            return Ok(Self {
                udp: Arc::new(udp),
                tcp,
                zone,
                observations,
            });
        }
        let (tcp, udp) = bind_shared_port(
            address.ip(),
            next_scan_offset(),
            |candidate| async move {
                let listener = TcpListener::bind(candidate).await?;
                let bound = listener.local_addr()?;
                Ok((listener, bound))
            },
            |candidate| async move {
                let socket = UdpSocket::bind(candidate).await?;
                let bound = socket.local_addr()?;
                Ok((socket, bound))
            },
        )
        .await?;
        Ok(Self {
            udp: Arc::new(udp),
            tcp,
            zone,
            observations,
        })
    }

    /// The bound address.
    pub(crate) fn address(&self) -> Result<SocketAddr> {
        self.udp
            .local_addr()
            .context("reading the DNS fixture's address")
    }

    /// Answers every UDP and TCP query until `stop` is cancelled, spawning
    /// each TCP connection on `tracker`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future between messages loses none; one dropped while
    /// its UDP reply is sent is lost, as UDP may lose it anyway.
    pub(crate) async fn run(self, tracker: TaskTracker, stop: CancellationToken) {
        let mut buffer = vec![0; MESSAGE_LIMIT];
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                received = self.udp.recv_from(&mut buffer) => {
                    let Ok((length, client)) = received else {
                        // A failed read concerns only the client that sent it.
                        continue;
                    };
                    match answer_query(&self.zone, &self.observations, client, &buffer[..length]) {
                        WireResponse::Immediate(reply) => {
                            send_udp_reply(&self.udp, &reply, client).await;
                        }
                        WireResponse::Delayed(delay, reply) => {
                            let udp = Arc::clone(&self.udp);
                            let stop = stop.clone();
                            tracker.spawn(async move {
                                tokio::select! {
                                    () = stop.cancelled() => {}
                                    () = tokio::time::sleep(delay) => {
                                        send_udp_reply(&udp, &reply, client).await;
                                    }
                                }
                            });
                        }
                        WireResponse::Drop => {}
                    }
                }
                accepted = self.tcp.accept() => {
                    let Ok((stream, client)) = accepted else {
                        continue;
                    };
                    let _ = stream.set_nodelay(true);
                    tracker.spawn(serve_tcp(
                        stream,
                        client,
                        Arc::clone(&self.zone),
                        Arc::clone(&self.observations),
                        stop.clone(),
                    ));
                }
            }
        }
    }
}

/// Spreads Phase 3's starting offset across processes and repeated binds so
/// concurrent fixtures do not probe the same dynamic port first.
fn next_scan_offset() -> usize {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let call =
        usize::try_from(COUNTER.fetch_add(1, Ordering::Relaxed) % (DYNAMIC_PORT_COUNT as u64))
            .expect("invariant: remainder below DYNAMIC_PORT_COUNT fits usize");
    let pid = usize::try_from(std::process::id()).unwrap_or(0);
    (pid.wrapping_mul(131).wrapping_add(call.wrapping_mul(37))) % DYNAMIC_PORT_COUNT
}

/// Finds one free port shared by TCP and UDP on `ip` across three phases:
///
/// 1. OS-allocated `UDP:0` paired with `TCP(p)` (`EPHEMERAL_PHASE_ATTEMPTS`
///    tries, holding failed UDP sockets so the OS advances past busy/excluded
///    ports);
/// 2. OS-allocated `TCP:0` paired with `UDP(p)` (`EPHEMERAL_PHASE_ATTEMPTS`
///    tries, holding failed TCP listeners);
/// 3. A strided scan over `49152..=65535` (stride `257`, `256` distinct ports)
///    to jump immediately out of separate 100-port Windows Hyper-V / `WinNAT`
///    TCP and UDP exclusion blocks.
async fn bind_shared_port<Tcp, Udp, BindTcp, BindUdp, TcpFut, UdpFut>(
    ip: IpAddr,
    scan_offset: usize,
    mut bind_tcp: BindTcp,
    mut bind_udp: BindUdp,
) -> Result<(Tcp, Udp)>
where
    BindTcp: FnMut(SocketAddr) -> TcpFut,
    TcpFut: Future<Output = std::io::Result<(Tcp, SocketAddr)>>,
    BindUdp: FnMut(SocketAddr) -> UdpFut,
    UdpFut: Future<Output = std::io::Result<(Udp, SocketAddr)>>,
{
    let ephemeral = SocketAddr::new(ip, 0);

    // Phase 1: UDP:0 -> TCP(p), holding failed UDP sockets until the phase ends.
    let mut held_udp = Vec::with_capacity(EPHEMERAL_PHASE_ATTEMPTS);
    for _ in 0..EPHEMERAL_PHASE_ATTEMPTS {
        match bind_udp(ephemeral).await {
            Ok((udp, bound)) => match bind_tcp(bound).await {
                Ok((tcp, _)) => return Ok((tcp, udp)),
                Err(error) if is_retryable_bind_error(&error) => held_udp.push(udp),
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("binding the DNS fixture's TCP listener on {bound}")
                    });
                }
            },
            Err(error) if is_retryable_bind_error(&error) => break,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("binding the DNS fixture's UDP socket on {ephemeral}")
                });
            }
        }
    }
    drop(held_udp);

    // Phase 2: TCP:0 -> UDP(p), holding failed TCP listeners until the phase ends.
    let mut held_tcp = Vec::with_capacity(EPHEMERAL_PHASE_ATTEMPTS);
    for _ in 0..EPHEMERAL_PHASE_ATTEMPTS {
        match bind_tcp(ephemeral).await {
            Ok((tcp, bound)) => match bind_udp(bound).await {
                Ok((udp, _)) => return Ok((tcp, udp)),
                Err(error) if is_retryable_bind_error(&error) => held_tcp.push(tcp),
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("binding the DNS fixture's UDP socket on {bound}")
                    });
                }
            },
            Err(error) if is_retryable_bind_error(&error) => break,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("binding the DNS fixture's TCP listener on {ephemeral}")
                });
            }
        }
    }
    drop(held_tcp);

    // Phase 3: strided scan across the dynamic port range (49152..=65535).
    for attempt in 0..DYNAMIC_SCAN_ATTEMPTS {
        let offset = (scan_offset.wrapping_add(attempt.wrapping_mul(DYNAMIC_PORT_STRIDE)))
            % DYNAMIC_PORT_COUNT;
        let port = DYNAMIC_PORT_START
            + u16::try_from(offset).expect("invariant: dynamic port offset fits u16");
        let candidate = SocketAddr::new(ip, port);
        match bind_tcp(candidate).await {
            Ok((tcp, bound)) => match bind_udp(bound).await {
                Ok((udp, _)) => return Ok((tcp, udp)),
                Err(error) if is_retryable_bind_error(&error) => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("binding the DNS fixture's UDP socket on {bound}")
                    });
                }
            },
            Err(error) if is_retryable_bind_error(&error) => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("binding the DNS fixture's TCP listener on {candidate}")
                });
            }
        }
    }

    let total_attempts = EPHEMERAL_PHASE_ATTEMPTS * 2 + DYNAMIC_SCAN_ATTEMPTS;
    bail!(
        "binding the DNS fixture on {ephemeral}: no shared TCP and UDP port free after {total_attempts} attempts"
    );
}

/// Whether a TCP or UDP bind failure on a candidate port should retry another
/// port: `AddrInUse`, plus Windows `WSAEACCES` (`10013`) when Hyper-V /
/// `WinNAT` excludes that TCP or UDP port range.
fn is_retryable_bind_error(error: &std::io::Error) -> bool {
    is_retryable_bind_error_with_os(error, cfg!(windows))
}

fn is_retryable_bind_error_with_os(error: &std::io::Error, is_windows: bool) -> bool {
    if error.kind() == ErrorKind::AddrInUse {
        return true;
    }
    is_windows && error.raw_os_error() == Some(WSAEACCES)
}

/// Records `message` if it parses as a query and returns the zone's reply.
fn answer_query(
    zone: &Zone,
    observations: &Observations,
    client: SocketAddr,
    message: &[u8],
) -> WireResponse {
    if let Ok(query) = message::parse(message) {
        let record_type = match query.record_type {
            message::A => "A".to_owned(),
            AAAA => "AAAA".to_owned(),
            other => other.to_string(),
        };
        observations.record_dns_query(client, &query.name, &record_type);
    }
    zone.respond(message)
}

/// Sends a UDP reply, retrying a signal interruption.
async fn send_udp_reply(socket: &UdpSocket, reply: &[u8], client: SocketAddr) {
    for _ in 0..UDP_SEND_ATTEMPTS {
        match socket.send_to(reply, client).await {
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Ok(_) | Err(_) => return,
        }
    }
}

/// Serves RFC 1035 length-prefixed DNS queries on one TCP connection until
/// EOF, a malformed frame, or `stop`.
async fn serve_tcp(
    mut stream: TcpStream,
    client: SocketAddr,
    zone: Arc<Zone>,
    observations: Arc<Observations>,
    stop: CancellationToken,
) {
    let mut length_bytes = [0_u8; 2];
    let mut buffer = Vec::new();
    loop {
        let read_length = tokio::select! {
            () = stop.cancelled() => return,
            result = stream.read_exact(&mut length_bytes) => result,
        };
        if read_length.is_err() {
            return;
        }
        let length = usize::from(u16::from_be_bytes(length_bytes));
        if length == 0 || length > MESSAGE_LIMIT {
            return;
        }
        buffer.resize(length, 0);
        let read_body = tokio::select! {
            () = stop.cancelled() => return,
            result = stream.read_exact(&mut buffer) => result,
        };
        if read_body.is_err() {
            return;
        }
        let reply = match answer_query(&zone, &observations, client, &buffer) {
            WireResponse::Immediate(reply) => reply,
            WireResponse::Delayed(delay, reply) => {
                tokio::select! {
                    () = stop.cancelled() => return,
                    () = tokio::time::sleep(delay) => reply,
                }
            }
            WireResponse::Drop => continue,
        };
        let Ok(reply_length) = u16::try_from(reply.len()) else {
            return;
        };
        let mut framed = Vec::with_capacity(2 + reply.len());
        framed.extend_from_slice(&reply_length.to_be_bytes());
        framed.extend_from_slice(&reply);
        let wrote = tokio::select! {
            () = stop.cancelled() => return,
            result = stream.write_all(&framed) => result,
        };
        if wrote.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::ipv4("127-0-0-1", Some("127.0.0.1"))]
    #[case::ipv6("00000000000000000000ffff7f000001", Some("::ffff:127.0.0.1"))]
    #[case::dotted("127.0.0.1", None)]
    #[case::short("127-0-1", None)]
    #[case::word("public", None)]
    fn an_address_label_reads_as_its_address(#[case] label: &str, #[case] expected: Option<&str>) {
        assert_eq!(address(label), expected.map(|text| text.parse().unwrap()));
    }

    #[test]
    fn drop_dns_behavior_is_strictly_scoped_to_drop_dns_test() {
        let site: IpAddr = "127.0.0.1".parse().unwrap();
        let zone = Zone::new(
            ["1.catalog.test", "scale.test", "1.bombs.test", "dos.test"],
            site,
        );

        assert_eq!(zone.lookup("drop-dns.test", Family::V4), Reply::Drop);
        assert_eq!(zone.lookup("drop-dns.test.", Family::V6), Reply::Drop);
        assert_eq!(zone.lookup("sub.drop-dns.test", Family::V4), Reply::Drop);
        assert_eq!(
            zone.lookup("slow.drop-dns.test", Family::V4),
            Reply::Delayed(SLOW_DNS_DELAY, vec![site])
        );
        assert_eq!(
            zone.lookup("delay-250.drop-dns.test", Family::V4),
            Reply::Delayed(Duration::from_millis(250), vec![site])
        );
        assert_eq!(
            zone.lookup("delay-250.drop-dns.test", Family::V6),
            Reply::Delayed(Duration::from_millis(250), Vec::new())
        );

        // Standard Proving ground hostnames and non-hostile names resolve immediately.
        for host in [
            "1.catalog.test",
            "scale.test",
            "1.bombs.test",
            "dos.test",
            "slowloris.dos.test",
            "stalled-chunked.dos.test",
            "minified.dos.test",
            "robots.dos.test",
        ] {
            let zone = Zone::new([host], site);
            assert_eq!(
                zone.lookup(host, Family::V4),
                Reply::Addresses(vec![site], 0),
                "{host} must resolve immediately"
            );
            let query = encode_query(0x1234, host, message::A);
            assert!(
                matches!(zone.respond(&query), WireResponse::Immediate(_)),
                "{host} must answer WireResponse::Immediate"
            );
        }
        assert_eq!(
            zone.lookup("not-drop-dns.test", Family::V4),
            Reply::NameError(0)
        );
        assert_eq!(zone.resolve("drop-dns.test"), None);
    }

    fn encode_query(id: u16, name: &str, record_type: u16) -> Vec<u8> {
        let mut msg = Vec::new();
        msg.extend_from_slice(&id.to_be_bytes());
        msg.extend_from_slice(&[0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        for label in name.split('.') {
            msg.push(u8::try_from(label.len()).expect("label length fits in u8"));
            msg.extend_from_slice(label.as_bytes());
        }
        msg.push(0);
        msg.extend_from_slice(&record_type.to_be_bytes());
        msg.extend_from_slice(&1_u16.to_be_bytes());
        msg
    }

    #[test]
    fn nodata_answers_noerror_empty_for_alternating_and_mixed_queries() {
        let site: IpAddr = "127.0.0.1".parse().unwrap();
        let zone = Zone::new([], site);
        let public: IpAddr = "93.184.215.14".parse().unwrap();

        let alternating = "93-184-215-14.nodata.ttl-5.alternating.dns.test";
        assert_eq!(
            zone.lookup(alternating, Family::V4),
            Reply::Addresses(vec![public], 5)
        );
        assert_eq!(
            zone.lookup(alternating, Family::V4),
            Reply::Addresses(Vec::new(), 5)
        );
        assert_eq!(
            zone.lookup(alternating, Family::V4),
            Reply::Addresses(vec![public], 5)
        );
        // AAAA sees only `nodata` and answers NOERROR + empty (RFC 1034 NODATA)
        // rather than NXDOMAIN so musl AF_UNSPEC keeps the A answer.
        assert_eq!(
            zone.lookup(alternating, Family::V6),
            Reply::Addresses(Vec::new(), 5)
        );

        let aaaa_query = encode_query(0x4242, alternating, message::AAAA);
        let WireResponse::Immediate(wire) = zone.respond(&aaaa_query) else {
            panic!("expected immediate wire reply for nodata");
        };
        assert_eq!(wire[3] & 0x0f, Rcode::NoError as u8);
        assert_eq!(u16::from_be_bytes([wire[6], wire[7]]), 0);
        assert_eq!(u16::from_be_bytes([wire[8], wire[9]]), 1);

        let mixed_nodata = "nodata.ttl-3.mixed.dns.test";
        assert_eq!(
            zone.lookup(mixed_nodata, Family::V4),
            Reply::Addresses(Vec::new(), 3)
        );
        assert_eq!(
            zone.lookup(mixed_nodata, Family::V6),
            Reply::Addresses(Vec::new(), 3)
        );
    }

    #[test]
    fn retryable_udp_bind_error_retries_addr_in_use_only_on_unix() {
        assert!(is_retryable_bind_error(&std::io::Error::from(
            ErrorKind::AddrInUse
        )));
        assert!(!is_retryable_bind_error(&std::io::Error::from(
            ErrorKind::AddrNotAvailable
        )));
        assert!(!is_retryable_bind_error(&std::io::Error::from(
            ErrorKind::PermissionDenied
        )));
    }

    #[test]
    fn retryable_bind_error_retries_windows_wsaeacces_only_on_windows() {
        let wsaeacces = std::io::Error::from_raw_os_error(WSAEACCES);
        assert!(is_retryable_bind_error_with_os(&wsaeacces, true));
        assert!(!is_retryable_bind_error_with_os(&wsaeacces, false));
        assert!(is_retryable_bind_error_with_os(
            &std::io::Error::from(ErrorKind::AddrInUse),
            true
        ));
        assert!(is_retryable_bind_error_with_os(
            &std::io::Error::from(ErrorKind::AddrInUse),
            false
        ));
        assert!(!is_retryable_bind_error_with_os(
            &std::io::Error::from(ErrorKind::PermissionDenied),
            true
        ));
    }

    #[test]
    fn bind_shared_port_holds_phase1_udp_sockets_and_falls_back_to_phase2_tcp() {
        use std::cell::Cell;
        use std::rc::Rc;

        struct HeldSocket {
            held: Rc<Cell<usize>>,
        }
        impl Drop for HeldSocket {
            fn drop(&mut self) {
                self.held.set(self.held.get() - 1);
            }
        }

        let rt = goodfetch_test_support::runtime();
        rt.block_on(async {
            let ip: IpAddr = "127.0.0.1".parse().unwrap();
            let held_udp = Rc::new(Cell::new(0_usize));
            let peak_held_udp = Rc::new(Cell::new(0_usize));
            let held_at_phase2 = Rc::new(Cell::new(usize::MAX));
            let next_udp_port = Cell::new(50_000_u16);

            let held_udp_for_udp = Rc::clone(&held_udp);
            let peak_for_udp = Rc::clone(&peak_held_udp);
            let held_udp_for_tcp = Rc::clone(&held_udp);
            let held_at_phase2_for_tcp = Rc::clone(&held_at_phase2);

            let ((tcp_port, udp_port), _udp_guard) = bind_shared_port(
                ip,
                0,
                |addr| {
                    let held_now = held_udp_for_tcp.get();
                    let held_at_phase2 = Rc::clone(&held_at_phase2_for_tcp);
                    async move {
                        if addr.port() == 0 {
                            // Phase 2: TCP:0 succeeds on port 51000 after Phase 1 sockets dropped.
                            held_at_phase2.set(held_now);
                            let bound = SocketAddr::new(addr.ip(), 51_000);
                            Ok((51_000_u16, bound))
                        } else {
                            // Phase 1: TCP(p) is excluded on 50000..50100.
                            Err(std::io::Error::from(ErrorKind::AddrInUse))
                        }
                    }
                },
                |addr| {
                    let held = Rc::clone(&held_udp_for_udp);
                    let peak = Rc::clone(&peak_for_udp);
                    let assigned = if addr.port() == 0 {
                        let port = next_udp_port.get();
                        next_udp_port.set(port + 1);
                        port
                    } else {
                        addr.port()
                    };
                    async move {
                        let bound = SocketAddr::new(addr.ip(), assigned);
                        if addr.port() == 0 {
                            let now = held.get() + 1;
                            held.set(now);
                            peak.set(peak.get().max(now));
                            Ok(((assigned, Some(HeldSocket { held })), bound))
                        } else {
                            Ok(((assigned, None), bound))
                        }
                    }
                },
            )
            .await
            .map(|(tcp, (udp, guard))| ((tcp, udp), guard))
            .expect("Phase 2 should succeed when Phase 1 TCP ports are excluded");

            assert_eq!(tcp_port, 51_000);
            assert_eq!(udp_port, 51_000);
            assert_eq!(peak_held_udp.get(), EPHEMERAL_PHASE_ATTEMPTS);
            assert_eq!(held_at_phase2.get(), 0);
            assert_eq!(held_udp.get(), 0);
        });
    }

    #[test]
    fn bind_shared_port_phase3_strided_scan_escapes_100_port_hyperv_exclusions() {
        let rt = goodfetch_test_support::runtime();
        rt.block_on(async {
            let ip: IpAddr = "127.0.0.1".parse().unwrap();
            let next_udp_ephemeral = std::cell::Cell::new(49_152_u16);
            let next_tcp_ephemeral = std::cell::Cell::new(49_252_u16);

            // Simulate Windows Hyper-V/WinNAT excluding 49152..49252 for TCP
            // and 49252..49352 for UDP, so both Phase 1 (UDP:0) and Phase 2 (TCP:0)
            // exhaust all 32 retries inside the opposing 100-port exclusion block.
            let (tcp_port, udp_port) = bind_shared_port(
                ip,
                0,
                |addr| {
                    let port = if addr.port() == 0 {
                        let p = next_tcp_ephemeral.get();
                        next_tcp_ephemeral.set(p + 1);
                        p
                    } else {
                        addr.port()
                    };
                    async move {
                        if (49_152..49_252).contains(&port) {
                            return Err(std::io::Error::from(ErrorKind::AddrInUse));
                        }
                        Ok((port, SocketAddr::new(addr.ip(), port)))
                    }
                },
                |addr| {
                    let port = if addr.port() == 0 {
                        let p = next_udp_ephemeral.get();
                        next_udp_ephemeral.set(p + 1);
                        p
                    } else {
                        addr.port()
                    };
                    async move {
                        if (49_252..49_352).contains(&port) {
                            return Err(std::io::Error::from(ErrorKind::AddrInUse));
                        }
                        Ok((port, SocketAddr::new(addr.ip(), port)))
                    }
                },
            )
            .await
            .expect("Phase 3 strided dynamic scan should jump past 100-port exclusions");

            // Attempt 0 of Phase 3 hits 49152 (TCP excluded), attempt 1 strides +257 to 49409 (free for both).
            assert_eq!(tcp_port, DYNAMIC_PORT_START + 257);
            assert_eq!(udp_port, DYNAMIC_PORT_START + 257);
        });
    }

    #[test]
    fn bind_shared_port_aborts_immediately_on_non_retryable_error() {
        let rt = goodfetch_test_support::runtime();
        rt.block_on(async {
            let ip: IpAddr = "127.0.0.1".parse().unwrap();
            let tcp_calls = std::cell::Cell::new(0_usize);
            let err = bind_shared_port(
                ip,
                0,
                |_addr| {
                    tcp_calls.set(tcp_calls.get() + 1);
                    async {
                        Err::<(u16, SocketAddr), _>(std::io::Error::from(
                            ErrorKind::AddrNotAvailable,
                        ))
                    }
                },
                |addr| async move { Ok((50_000_u16, SocketAddr::new(addr.ip(), 50_000))) },
            )
            .await
            .expect_err("non-retryable error must abort immediately");

            assert_eq!(tcp_calls.get(), 1);
            assert!(
                err.to_string().contains("50000"),
                "error should report bound address: {err:#}"
            );
        });
    }

    #[test]
    fn bind_shared_port_phase3_probes_distinct_dynamic_ports_before_failing() {
        let rt = goodfetch_test_support::runtime();
        rt.block_on(async {
            let ip: IpAddr = "127.0.0.1".parse().unwrap();
            let phase3_ports = std::cell::RefCell::new(BTreeSet::new());
            let udp_ephemeral_calls = std::cell::Cell::new(0_usize);
            let tcp_ephemeral_calls = std::cell::Cell::new(0_usize);

            let err = bind_shared_port(
                ip,
                17,
                |addr| {
                    if addr.port() == 0 {
                        tcp_ephemeral_calls.set(tcp_ephemeral_calls.get() + 1);
                    } else if addr.port() >= DYNAMIC_PORT_START {
                        phase3_ports.borrow_mut().insert(addr.port());
                    }
                    async move {
                        if addr.port() == 0 {
                            Ok((40_000_u16, SocketAddr::new(addr.ip(), 40_000)))
                        } else {
                            Err(std::io::Error::from(ErrorKind::AddrInUse))
                        }
                    }
                },
                |addr| {
                    if addr.port() == 0 {
                        udp_ephemeral_calls.set(udp_ephemeral_calls.get() + 1);
                    }
                    async move {
                        if addr.port() == 0 {
                            Ok((30_000_u16, SocketAddr::new(addr.ip(), 30_000)))
                        } else {
                            Err(std::io::Error::from(ErrorKind::AddrInUse))
                        }
                    }
                },
            )
            .await
            .expect_err("all 3 phases exhausted should return an error");

            assert_eq!(udp_ephemeral_calls.get(), EPHEMERAL_PHASE_ATTEMPTS);
            assert_eq!(tcp_ephemeral_calls.get(), EPHEMERAL_PHASE_ATTEMPTS);
            assert_eq!(phase3_ports.borrow().len(), DYNAMIC_SCAN_ATTEMPTS);
            assert!(
                phase3_ports
                    .borrow()
                    .iter()
                    .all(|&port| port >= DYNAMIC_PORT_START)
            );
            assert!(
                err.to_string().contains("no shared TCP and UDP port free"),
                "{err:#}"
            );
        });
    }

    #[test]
    fn delayed_drop_dns_does_not_block_immediate_udp_queries_on_virtual_clock() {
        let rt = goodfetch_test_support::runtime();
        rt.block_on(async {
            let mut hold = goodfetch_test_support::HeldClock::acquire();
            let site: IpAddr = "127.0.0.1".parse().unwrap();
            let zone = Arc::new(Zone::new(["1.catalog.test"], site));
            let observations = Arc::new(Observations::with_mode(
                BTreeMap::new(),
                crate::observation::ObservationMode::Full,
            ));
            let server = DnsServer::bind("127.0.0.1:0".parse().unwrap(), zone, observations)
                .await
                .expect("bind DNS server");
            let addr = server.address().unwrap();
            let tracker = TaskTracker::new();
            let stop = CancellationToken::new();
            let server_task = tracker.spawn(server.run(tracker.clone(), stop.clone()));

            let slow_client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let fast_client = UdpSocket::bind("127.0.0.1:0").await.unwrap();

            slow_client
                .send_to(
                    &encode_query(0x0001, "delay-350.drop-dns.test", message::A),
                    addr,
                )
                .await
                .unwrap();
            // Wait for the server task to read the delayed UDP packet and spawn
            // its timer task, then yield once so the virtual sleep registers at t = 0.
            while tracker.len() < 2 {
                tokio::task::yield_now().await;
            }
            tokio::task::yield_now().await;

            fast_client
                .send_to(&encode_query(0x0002, "1.catalog.test", message::A), addr)
                .await
                .unwrap();

            // Standard hostname answers immediately while virtual time is still at t = 0.
            let mut fast_buf = [0_u8; 512];
            let fast_len = fast_client.recv(&mut fast_buf).await.unwrap();
            assert_eq!(&fast_buf[..2], &0x0002_u16.to_be_bytes());
            assert!(fast_len > 12);

            // Before 350ms virtual time has elapsed, the delayed query has still not answered.
            let mut slow_buf = [0_u8; 512];
            hold.advance(Duration::from_millis(299)).await;
            assert!(
                matches!(slow_client.try_recv(&mut slow_buf), Err(ref e) if e.kind() == ErrorKind::WouldBlock),
                "delay-350.drop-dns.test must not answer before 350ms of virtual time"
            );

            // Once 350ms elapses on the virtual clock, the delayed query completes.
            hold.advance(Duration::from_millis(51)).await;
            let slow_len = slow_client.recv(&mut slow_buf).await.unwrap();
            assert_eq!(&slow_buf[..2], &0x0001_u16.to_be_bytes());
            assert!(slow_len > 12);

            stop.cancel();
            let _ = server_task.await;
            tracker.close();
            tracker.wait().await;
            hold.finish().await;
        });
    }
}
