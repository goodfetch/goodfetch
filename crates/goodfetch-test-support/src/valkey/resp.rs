//! Direct loopback TCP RESP2 readiness probes for Valkey (`PING`, `CLUSTER
//! INFO`, and `SENTINEL get-master-addr-by-name`), replacing `podman exec
//! valkey-cli` polling loops (ADR 0062, issue #4515).

use std::io::{self, BufRead, BufReader, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// Connect/read/write timeout for a single loopback RESP probe.
const TCP_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// Upper bound on a RESP bulk string read during readiness probing.
const MAX_RESP_BULK_BYTES: usize = 64 * 1024;

/// Upper bound on RESP array elements read during readiness probing.
const MAX_RESP_ARRAY_LEN: usize = 64;

/// Upper bound on nested RESP array depth during readiness probing.
const MAX_RESP_DEPTH: usize = 4;

/// Minimal RESP2 reply representation for direct loopback readiness probes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RespReply {
    SimpleString(String),
    Error(String),
    Integer(i64),
    Bulk(Option<String>),
    Array(Option<Vec<Self>>),
}

/// Outcome of a single readiness probe attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProbeOutcome {
    Ready,
    NotReady(String),
}

/// Encodes `args` as a RESP2 array of bulk strings.
fn encode_resp_command(args: &[&str]) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    let _ = write!(out, "*{}\r\n", args.len());
    for arg in args {
        let _ = write!(out, "${}\r\n{arg}\r\n", arg.len());
    }
    out
}

/// Reads one CRLF-terminated RESP line without its trailing `\r\n`.
fn read_resp_line(reader: &mut impl BufRead) -> io::Result<String> {
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "unexpected EOF reading RESP line",
        ));
    }
    let trimmed = line
        .strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "missing line terminator in RESP reply",
            )
        })?;
    Ok(trimmed.to_owned())
}

/// Reads a single RESP2 reply frame from `reader` without waiting for EOF.
fn read_resp_reply(reader: &mut impl BufRead, depth: usize) -> io::Result<RespReply> {
    if depth > MAX_RESP_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RESP array nesting exceeded probe bound",
        ));
    }
    let header = read_resp_line(reader)?;
    let mut chars = header.chars();
    let prefix = chars.next().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "empty RESP reply header line")
    })?;
    let rest = chars.as_str();
    match prefix {
        '+' => Ok(RespReply::SimpleString(rest.to_owned())),
        '-' => Ok(RespReply::Error(rest.to_owned())),
        ':' => {
            let value = rest.parse::<i64>().map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid RESP integer {rest:?}: {err}"),
                )
            })?;
            Ok(RespReply::Integer(value))
        }
        '$' => read_resp_bulk(reader, rest),
        '*' => read_resp_array(reader, rest, depth),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected RESP prefix {other:?}"),
        )),
    }
}

fn read_resp_bulk(reader: &mut impl BufRead, len_text: &str) -> io::Result<RespReply> {
    let len = len_text.parse::<isize>().map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid RESP bulk length {len_text:?}: {err}"),
        )
    })?;
    if len < 0 {
        return Ok(RespReply::Bulk(None));
    }
    let byte_len = usize::try_from(len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "negative RESP bulk length"))?;
    if byte_len > MAX_RESP_BULK_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("RESP bulk reply {byte_len} bytes exceeds {MAX_RESP_BULK_BYTES}"),
        ));
    }
    let mut buf = vec![0_u8; byte_len + 2];
    reader.read_exact(&mut buf)?;
    if &buf[byte_len..] != b"\r\n" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RESP bulk string missing CRLF terminator",
        ));
    }
    buf.truncate(byte_len);
    Ok(RespReply::Bulk(Some(
        String::from_utf8_lossy(&buf).into_owned(),
    )))
}

fn read_resp_array(
    reader: &mut impl BufRead,
    count_text: &str,
    depth: usize,
) -> io::Result<RespReply> {
    let count = count_text.parse::<isize>().map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid RESP array length {count_text:?}: {err}"),
        )
    })?;
    if count < 0 {
        return Ok(RespReply::Array(None));
    }
    let len = usize::try_from(count)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "negative RESP array length"))?;
    if len > MAX_RESP_ARRAY_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("RESP array length {len} exceeds {MAX_RESP_ARRAY_LEN}"),
        ));
    }
    let mut items = Vec::with_capacity(len);
    for _ in 0..len {
        items.push(read_resp_reply(reader, depth + 1)?);
    }
    Ok(RespReply::Array(Some(items)))
}

/// Connects over loopback TCP, sends a RESP2 command, and parses the reply.
fn send_resp_command(addr: SocketAddr, args: &[&str]) -> Result<RespReply, String> {
    let mut stream = TcpStream::connect_timeout(&addr, TCP_PROBE_TIMEOUT)
        .map_err(|err| format!("connect {addr}: {err}"))?;
    let timeout = Some(TCP_PROBE_TIMEOUT);
    stream
        .set_read_timeout(timeout)
        .map_err(|err| format!("set read timeout on {addr}: {err}"))?;
    stream
        .set_write_timeout(timeout)
        .map_err(|err| format!("set write timeout on {addr}: {err}"))?;
    let payload = encode_resp_command(args);
    stream
        .write_all(&payload)
        .map_err(|err| format!("write command to {addr}: {err}"))?;
    let mut reader = BufReader::new(&mut stream);
    read_resp_reply(&mut reader, 0).map_err(|err| format!("read RESP reply from {addr}: {err}"))
}

/// Probes a standalone Valkey TCP listener with `PING`, expecting `+PONG`.
pub(super) fn probe_ping(addr: SocketAddr) -> ProbeOutcome {
    match send_resp_command(addr, &["PING"]) {
        Ok(RespReply::SimpleString(reply)) if reply == "PONG" => ProbeOutcome::Ready,
        Ok(other) => {
            ProbeOutcome::NotReady(format!("unexpected PING reply from {addr}: {other:?}"))
        }
        Err(err) => ProbeOutcome::NotReady(err),
    }
}

/// Probes a Valkey Cluster node with `CLUSTER INFO`, expecting
/// `cluster_state:ok`.
#[cfg(target_os = "linux")]
pub(super) fn probe_cluster_info(addr: SocketAddr) -> ProbeOutcome {
    match send_resp_command(addr, &["CLUSTER", "INFO"]) {
        Ok(RespReply::Bulk(Some(body))) => {
            if body.lines().any(|line| line.trim() == "cluster_state:ok") {
                ProbeOutcome::Ready
            } else {
                let state = body
                    .lines()
                    .map(str::trim)
                    .find(|line| line.starts_with("cluster_state:"))
                    .unwrap_or_else(|| body.trim());
                ProbeOutcome::NotReady(format!("CLUSTER INFO on {addr} not ready: {state}"))
            }
        }
        Ok(RespReply::Error(err)) => {
            ProbeOutcome::NotReady(format!("CLUSTER INFO error on {addr}: -{err}"))
        }
        Ok(other) => ProbeOutcome::NotReady(format!(
            "unexpected CLUSTER INFO reply on {addr}: {other:?}"
        )),
        Err(err) => ProbeOutcome::NotReady(err),
    }
}

/// Probes a Valkey Sentinel node with `SENTINEL get-master-addr-by-name`,
/// expecting `["127.0.0.1", "<expected_primary_port>"]`.
#[cfg(target_os = "linux")]
pub(super) fn probe_sentinel_master(
    addr: SocketAddr,
    service: &str,
    expected_primary_port: u16,
) -> ProbeOutcome {
    let expected_port = expected_primary_port.to_string();
    match send_resp_command(addr, &["SENTINEL", "get-master-addr-by-name", service]) {
        Ok(RespReply::Array(Some(items))) => match items.as_slice() {
            [RespReply::Bulk(Some(host)), RespReply::Bulk(Some(port))]
                if host == "127.0.0.1" && port == &expected_port =>
            {
                ProbeOutcome::Ready
            }
            other => ProbeOutcome::NotReady(format!(
                "SENTINEL get-master-addr-by-name {service} on {addr} returned {other:?} (expected 127.0.0.1:{expected_port})"
            )),
        },
        Ok(RespReply::Array(None) | RespReply::Bulk(None)) => ProbeOutcome::NotReady(format!(
            "SENTINEL get-master-addr-by-name {service} on {addr} returned nil"
        )),
        Ok(RespReply::Error(err)) => ProbeOutcome::NotReady(format!(
            "SENTINEL get-master-addr-by-name {service} error on {addr}: -{err}"
        )),
        Ok(other) => ProbeOutcome::NotReady(format!(
            "unexpected SENTINEL reply for {service} on {addr}: {other:?}"
        )),
        Err(err) => ProbeOutcome::NotReady(err),
    }
}

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    use std::io::Read as _;
    use std::net::{Ipv4Addr, TcpListener};
    use std::thread;

    use super::*;

    fn spawn_resp_stub(
        expected_request: &[u8],
        reply: Vec<u8>,
    ) -> (SocketAddr, thread::JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind loopback stub");
        let addr = listener.local_addr().expect("stub local addr");
        let expected = expected_request.to_vec();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept probe connection");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("set stub read timeout");
            let mut received = vec![0_u8; expected.len()];
            stream
                .read_exact(&mut received)
                .expect("read probe command bytes");
            assert_eq!(
                received, expected,
                "probe sent unexpected RESP command bytes"
            );
            stream.write_all(&reply).expect("write RESP reply");
            stream.flush().expect("flush RESP reply");
        });
        (addr, handle)
    }

    fn closed_loopback_addr() -> SocketAddr {
        let listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind ephemeral port to close");
        listener.local_addr().expect("closed port local addr")
    }

    #[test]
    fn probe_cluster_info_accepts_ok_and_reports_non_ok_or_refused() {
        const CLUSTER_INFO_CMD: &[u8] = b"*2\r\n$7\r\nCLUSTER\r\n$4\r\nINFO\r\n";

        let ok_body = "cluster_state:ok\r\ncluster_slots_assigned:16384\r\n";
        let ok_reply = format!("${}\r\n{ok_body}\r\n", ok_body.len()).into_bytes();
        let (addr, handle) = spawn_resp_stub(CLUSTER_INFO_CMD, ok_reply);
        assert_eq!(probe_cluster_info(addr), ProbeOutcome::Ready);
        handle.join().expect("stub thread completes");

        let fail_body = "cluster_state:fail\r\ncluster_slots_assigned:0\r\n";
        let fail_reply = format!("${}\r\n{fail_body}\r\n", fail_body.len()).into_bytes();
        let (addr, handle) = spawn_resp_stub(CLUSTER_INFO_CMD, fail_reply);
        let ProbeOutcome::NotReady(detail) = probe_cluster_info(addr) else {
            panic!("cluster_state:fail must not report Ready");
        };
        assert!(detail.contains("cluster_state:fail"), "detail: {detail}");
        handle.join().expect("stub thread completes");

        let (addr, handle) = spawn_resp_stub(
            CLUSTER_INFO_CMD,
            b"-ERR This instance has cluster support disabled\r\n".to_vec(),
        );
        let ProbeOutcome::NotReady(detail) = probe_cluster_info(addr) else {
            panic!("RESP error must not report Ready");
        };
        assert!(
            detail.contains("cluster support disabled"),
            "detail: {detail}"
        );
        handle.join().expect("stub thread completes");

        let refused = closed_loopback_addr();
        let ProbeOutcome::NotReady(detail) = probe_cluster_info(refused) else {
            panic!("refused loopback port must not report Ready");
        };
        assert!(detail.contains("connect"), "detail: {detail}");
    }

    #[test]
    fn probe_sentinel_master_accepts_matching_primary_and_reports_non_ok_or_refused() {
        const SENTINEL_CMD: &[u8] =
            b"*3\r\n$8\r\nSENTINEL\r\n$23\r\nget-master-addr-by-name\r\n$8\r\nmymaster\r\n";

        let (addr, handle) = spawn_resp_stub(
            SENTINEL_CMD,
            b"*2\r\n$9\r\n127.0.0.1\r\n$5\r\n17001\r\n".to_vec(),
        );
        assert_eq!(
            probe_sentinel_master(addr, "mymaster", 17_001),
            ProbeOutcome::Ready
        );
        handle.join().expect("stub thread completes");

        let (addr, handle) = spawn_resp_stub(SENTINEL_CMD, b"*-1\r\n".to_vec());
        let ProbeOutcome::NotReady(detail) = probe_sentinel_master(addr, "mymaster", 17_001) else {
            panic!("nil array must not report Ready");
        };
        assert!(detail.contains("nil"), "detail: {detail}");
        handle.join().expect("stub thread completes");

        let (addr, handle) = spawn_resp_stub(
            SENTINEL_CMD,
            b"*2\r\n$9\r\n127.0.0.1\r\n$5\r\n17999\r\n".to_vec(),
        );
        let ProbeOutcome::NotReady(detail) = probe_sentinel_master(addr, "mymaster", 17_001) else {
            panic!("mismatched port must not report Ready");
        };
        assert!(detail.contains("17999"), "detail: {detail}");
        handle.join().expect("stub thread completes");

        let refused = closed_loopback_addr();
        let ProbeOutcome::NotReady(detail) = probe_sentinel_master(refused, "mymaster", 17_001)
        else {
            panic!("refused loopback port must not report Ready");
        };
        assert!(detail.contains("connect"), "detail: {detail}");
    }
}
