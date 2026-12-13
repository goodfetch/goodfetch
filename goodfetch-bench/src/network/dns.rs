//! Direct RFC 1035 DNS-over-TCP client for the shared Proving ground DNS
//! fixture server (`ServeLine.fixtures.dns`).
//!
//! Speaks directly to the fixture over TCP so `*.localhost` fixture hostnames
//! (`realistic.localhost`, `polite-1.localhost`, `article.localhost`,
//! `rendered.localhost`) resolve to the shaped `veth` peer IP instead of
//! short-circuiting to `127.0.0.1` via RFC 6761, and queries stay reliable
//! across symmetric `tc netem` packet loss.
#![expect(
    clippy::disallowed_types,
    reason = "shared DNS fixture client runs outside loom and opens direct TCP connections to the local Proving ground DNS fixture (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use goodfetch_runtime::{Threads, named};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

use crate::schema::MicroError;

/// Monotonic DNS transaction ID counter for RFC 1035 fixture queries.
static DNS_TXID: AtomicU16 = AtomicU16::new(1);

/// Maximum RFC 1035 DNS TCP response message accepted from the shared fixture.
const MAX_DNS_MESSAGE_BYTES: usize = 4096;

/// Client wrapper around the shared Proving ground DNS fixture server
/// (`ServeLine.fixtures.dns`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SharedFixtureDnsResolver {
    server: SocketAddr,
}

impl SharedFixtureDnsResolver {
    /// Creates a resolver targeting the Proving ground's shared DNS fixture address.
    #[must_use]
    pub const fn new(server: SocketAddr) -> Self {
        Self { server }
    }

    /// Parses a `ServeLine.fixtures.dns` string (`<ip>:<port>`) into a resolver.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::InvalidArgument`] if `raw` is not a valid socket address.
    pub fn parse(raw: &str) -> Result<Self, MicroError> {
        let server: SocketAddr = raw.trim().parse().map_err(|err| {
            MicroError::InvalidArgument(format!(
                "invalid shared DNS fixture address `{raw}`: {err}"
            ))
        })?;
        Ok(Self { server })
    }

    /// Returns the shared DNS fixture socket address.
    #[must_use]
    pub const fn server_addr(self) -> SocketAddr {
        self.server
    }

    /// Resolves IPv4 A records for `host` asynchronously through the shared
    /// Proving ground DNS fixture server over TCP (RFC 1035 §4.2.2).
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe. Dropping the returned future closes the ephemeral TCP
    /// connection without leaving shared state inconsistent (only the
    /// monotonic query transaction-ID counter has been advanced).
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::WorkerFailed`] if the DNS query fails or returns no addresses.
    pub async fn resolve_ipv4_async(self, host: &str) -> Result<Vec<IpAddr>, MicroError> {
        let txid = DNS_TXID.fetch_add(1, Ordering::Relaxed);
        let query = encode_dns_a_query(txid, host)?;
        let query_len = u16::try_from(query.len()).map_err(|_| {
            MicroError::InvalidArgument(format!("DNS query for `{host}` exceeds 65535 bytes"))
        })?;

        let mut stream =
            tokio::time::timeout(Duration::from_secs(15), TcpStream::connect(self.server))
                .await
                .map_err(|_| MicroError::WorkerFailed {
                    brick: "proving-ground-dns".to_owned(),
                    detail: format!(
                        "timed out connecting to shared DNS fixture `{}` for `{host}`",
                        self.server
                    ),
                })?
                .map_err(|source| MicroError::Io {
                    context: format!("connecting to shared DNS fixture `{}`", self.server),
                    source,
                })?;

        let mut framed = Vec::with_capacity(2 + query.len());
        framed.extend_from_slice(&query_len.to_be_bytes());
        framed.extend_from_slice(&query);

        tokio::time::timeout(Duration::from_secs(15), async {
            stream.write_all(&framed).await?;
            stream.flush().await?;
            let mut len_buf = [0u8; 2];
            stream.read_exact(&mut len_buf).await?;
            let resp_len = usize::from(u16::from_be_bytes(len_buf));
            if !(12..=MAX_DNS_MESSAGE_BYTES).contains(&resp_len) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("unexpected DNS response length {resp_len}"),
                ));
            }
            let mut resp = vec![0u8; resp_len];
            stream.read_exact(&mut resp).await?;
            Ok::<Vec<u8>, std::io::Error>(resp)
        })
        .await
        .map_err(|_| MicroError::WorkerFailed {
            brick: "proving-ground-dns".to_owned(),
            detail: format!(
                "timed out awaiting shared DNS fixture `{}` reply for `{host}`",
                self.server
            ),
        })?
        .map_err(|source| MicroError::Io {
            context: format!("querying shared DNS fixture `{}` for `{host}`", self.server),
            source,
        })
        .and_then(|resp| decode_dns_a_response(&resp, txid, host, self.server))
    }

    /// Resolves IPv4 addresses for `host` synchronously through the shared
    /// Proving ground DNS fixture server.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] if runtime construction or DNS resolution fails.
    pub fn resolve_ipv4(self, host: &str) -> Result<Vec<IpAddr>, MicroError> {
        let runtime = build_dns_runtime()?;
        runtime.block_on(self.resolve_ipv4_async(host))
    }

    /// Resolves a batch of fixture hostnames through the shared Proving ground
    /// DNS fixture server over one runtime.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError`] if any host fails to resolve.
    pub fn resolve_hosts(
        self,
        hosts: &[String],
    ) -> Result<BTreeMap<String, Vec<IpAddr>>, MicroError> {
        let runtime = build_dns_runtime()?;
        runtime.block_on(async move {
            let mut resolved = BTreeMap::new();
            for host in hosts {
                let addrs = self.resolve_ipv4_async(host).await?;
                resolved.insert(host.clone(), addrs);
            }
            Ok(resolved)
        })
    }
}

/// Encodes a standard RFC 1035 A-record (IN) DNS query for `host`.
fn encode_dns_a_query(txid: u16, host: &str) -> Result<Vec<u8>, MicroError> {
    let trimmed = host.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        return Err(MicroError::InvalidArgument(
            "cannot query shared DNS fixture for empty hostname".to_owned(),
        ));
    }
    let mut packet = Vec::with_capacity(12 + trimmed.len() + 6);
    packet.extend_from_slice(&txid.to_be_bytes());
    packet.extend_from_slice(&[0x01, 0x00]); // Standard query, recursion desired
    packet.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT = 1
    packet.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT = 0
    packet.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT = 0
    packet.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT = 0
    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(MicroError::InvalidArgument(format!(
                "invalid DNS label `{label}` in `{host}`"
            )));
        }
        packet.push(u8::try_from(label.len()).expect("invariant: label length <= 63 fits in u8"));
        packet.extend_from_slice(label.as_bytes());
    }
    packet.push(0); // Root label terminator
    packet.extend_from_slice(&1u16.to_be_bytes()); // QTYPE = A (1)
    packet.extend_from_slice(&1u16.to_be_bytes()); // QCLASS = IN (1)
    Ok(packet)
}

/// Decodes IPv4 A records from an RFC 1035 DNS response packet.
fn decode_dns_a_response(
    packet: &[u8],
    expected_txid: u16,
    host: &str,
    server: SocketAddr,
) -> Result<Vec<IpAddr>, MicroError> {
    if packet.len() < 12 {
        return Err(MicroError::WorkerFailed {
            brick: "proving-ground-dns".to_owned(),
            detail: format!(
                "truncated DNS reply ({} bytes) from `{server}`",
                packet.len()
            ),
        });
    }
    let txid = u16::from_be_bytes([packet[0], packet[1]]);
    if txid != expected_txid {
        return Err(MicroError::WorkerFailed {
            brick: "proving-ground-dns".to_owned(),
            detail: format!(
                "DNS reply transaction ID mismatch from `{server}`: expected {expected_txid}, got {txid}"
            ),
        });
    }
    let rcode = packet[3] & 0x0F;
    if rcode != 0 {
        return Err(MicroError::WorkerFailed {
            brick: "proving-ground-dns".to_owned(),
            detail: format!("shared DNS fixture `{server}` returned rcode {rcode} for `{host}`"),
        });
    }
    let qdcount = usize::from(u16::from_be_bytes([packet[4], packet[5]]));
    let ancount = usize::from(u16::from_be_bytes([packet[6], packet[7]]));

    let mut offset = 12usize;
    for _ in 0..qdcount {
        offset = skip_dns_name(packet, offset)?;
        if offset + 4 > packet.len() {
            return Err(MicroError::WorkerFailed {
                brick: "proving-ground-dns".to_owned(),
                detail: format!("truncated DNS question section from `{server}`"),
            });
        }
        offset += 4; // QTYPE + QCLASS
    }

    let mut addrs = Vec::new();
    for _ in 0..ancount {
        offset = skip_dns_name(packet, offset)?;
        if offset + 10 > packet.len() {
            return Err(MicroError::WorkerFailed {
                brick: "proving-ground-dns".to_owned(),
                detail: format!("truncated DNS answer header from `{server}`"),
            });
        }
        let rtype = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let rclass = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);
        let rdlength = usize::from(u16::from_be_bytes([packet[offset + 8], packet[offset + 9]]));
        offset += 10;
        if offset + rdlength > packet.len() {
            return Err(MicroError::WorkerFailed {
                brick: "proving-ground-dns".to_owned(),
                detail: format!("truncated DNS answer rdata from `{server}`"),
            });
        }
        if rtype == 1 && rclass == 1 && rdlength == 4 {
            addrs.push(IpAddr::V4(Ipv4Addr::new(
                packet[offset],
                packet[offset + 1],
                packet[offset + 2],
                packet[offset + 3],
            )));
        }
        offset += rdlength;
    }

    if addrs.is_empty() {
        return Err(MicroError::WorkerFailed {
            brick: "proving-ground-dns".to_owned(),
            detail: format!(
                "shared DNS fixture `{server}` returned zero IPv4 A records for `{host}`"
            ),
        });
    }
    Ok(addrs)
}

fn skip_dns_name(packet: &[u8], mut offset: usize) -> Result<usize, MicroError> {
    let mut labels = 0usize;
    loop {
        if offset >= packet.len() || labels > 128 {
            return Err(MicroError::WorkerFailed {
                brick: "proving-ground-dns".to_owned(),
                detail: "malformed or truncated DNS name in fixture reply".to_owned(),
            });
        }
        let len = packet[offset];
        if len == 0 {
            return Ok(offset + 1);
        }
        if (len & 0xC0) == 0xC0 {
            if offset + 2 > packet.len() {
                return Err(MicroError::WorkerFailed {
                    brick: "proving-ground-dns".to_owned(),
                    detail: "truncated DNS compression pointer in fixture reply".to_owned(),
                });
            }
            return Ok(offset + 2);
        }
        offset += 1 + usize::from(len);
        labels += 1;
    }
}

fn build_dns_runtime() -> Result<tokio::runtime::Runtime, MicroError> {
    named(Threads {
        workers: NonZeroUsize::new(1),
        blocking: NonZeroUsize::new(1).expect("invariant: 1 is non-zero"),
    })
    .map_err(|err| MicroError::WorkerFailed {
        brick: "proving-ground-dns".to_owned(),
        detail: format!("failed to build shared DNS resolver runtime: {err}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_query_and_decodes_compressed_a_record_reply() {
        let query = encode_dns_a_query(0x1234, "realistic.localhost").expect("encode query");
        assert_eq!(&query[0..2], &[0x12, 0x34]);

        // Build minimal RFC 1035 reply echoing question + 1 compressed A record -> 10.201.4.2.
        let mut reply = query.clone();
        reply[2] = 0x81; // QR=1, RD=1
        reply[3] = 0x80; // RA=1, RCODE=0
        reply[7] = 1; // ANCOUNT=1
        reply.extend_from_slice(&[
            0xC0, 0x0C, // Pointer to question name
            0x00, 0x01, // TYPE A
            0x00, 0x01, // CLASS IN
            0x00, 0x00, 0x00, 0x00, // TTL 0
            0x00, 0x04, // RDLENGTH 4
            10, 201, 4, 2,
        ]);

        let server: SocketAddr = "10.201.4.2:5353".parse().expect("socket addr");
        let addrs =
            decode_dns_a_response(&reply, 0x1234, "realistic.localhost", server).expect("decode");
        assert_eq!(addrs, vec![IpAddr::V4(Ipv4Addr::new(10, 201, 4, 2))]);
    }
}
