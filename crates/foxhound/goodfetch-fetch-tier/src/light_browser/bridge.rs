//! The light-browser bridge (ADRs 0017 and 0020): the loopback HTTP proxy
//! Lightpanda reaches the network through, one per run on the tier. It
//! resolves each host itself, through the HTTP tier's resolver (the
//! `network.resolve` mapping, then the engine's resolver), judges every
//! address by the Run's egress policy, and connects to those alone, so
//! Lightpanda, which would resolve names itself, reaches nothing the HTTP
//! tier would not. It tunnels `CONNECT` and forwards absolute-form HTTP
//! requests, one per connection, leaving the bytes unchanged but for the
//! request line and the proxy's own headers. A connection without the
//! bridge's credentials, compared in constant time, gets a `407` and no
//! relayed byte; a refused or unresolved host a `403` or `502`. A client
//! that sends no request head within [`HEAD_DEADLINE`] is given up, and
//! each connection the bridge opens waits at most [`CONNECT_DEADLINE`], both
//! on the Run's clock, as the egress relay's (deep review finding 577-8).
#![expect(
    clippy::disallowed_types,
    reason = "the light-browser bridge opens its own loopback listener and its connections out, in this module only (ADR 0060)"
)]

use std::fmt::Write as _;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use crate::sync::Mutex;

use data_encoding::BASE64;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::endpoint::same_token;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_page::relay_accepting;
use goodfetch_page::relay_deadlines::{HEAD_DEADLINE, within, within_or_none};
use rustls::ServerConfig;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::transports::{BridgeTlsFailure, BridgeUpstream};

/// The longest request head the bridge reads.
const MAX_HEAD: usize = 64 * 1024;

/// The user name of the bridge's credentials.
const USER: &str = "goodfetch";

/// The longest the bridge waits for each connection it opens to a site. A
/// relay caps its own by the Run's `timeout.navigation`, for the proxy it
/// sits before; the bridge sits before no proxy, and that timeout bounds no
/// call of this tier.
const CONNECT_DEADLINE: Duration = Duration::from_secs(10);

/// A bridge, listening until dropped.
pub(crate) struct Bridge {
    address: SocketAddr,
    token: String,
    stop: CancellationToken,
    tls_failure: Arc<Mutex<Option<BridgeTlsFailure>>>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Bridge {
    /// A bridge for one run of `run`'s on the light-browser tier, whose
    /// connections go where `upstream` lets the HTTP tier's go, from its
    /// Session's local address and under its per-host TLS settings
    /// (issue 1657).
    ///
    /// # Errors
    ///
    /// When no loopback port can be bound, no token drawn, or no ephemeral
    /// loopback TLS server configuration built.
    pub(crate) async fn open(run: &RunIdentity, upstream: BridgeUpstream) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let token = goodfetch_engine::endpoint::new_token().map_err(io::Error::other)?;
        let acceptor = loopback_acceptor()?;
        let stop = CancellationToken::new();
        let tls_failure = Arc::new(Mutex::owned(None, run.owner().state_owner()));
        let accepting = Accepting {
            run: run.clone(),
            upstream,
            acceptor,
            expected: authorization(&token),
            strict_replay: run.is_strict_replay(),
            stop: stop.clone(),
            tls_failure: Arc::clone(&tls_failure),
        };
        run.spawn(accepting.accept(listener));
        Ok(Self {
            address,
            token,
            stop,
            tls_failure,
        })
    }

    /// The proxy URL Lightpanda is given, its credentials in it.
    pub(crate) fn proxy_url(&self) -> String {
        format!("http://{USER}:{}@{}", self.token, self.address)
    }

    /// The first upstream TLS failure the bridge hit during this run, if any.
    pub(crate) fn tls_failure(&self) -> Option<BridgeTlsFailure> {
        self.tls_failure.lock().take()
    }
}

/// Builds the ephemeral self-signed loopback TLS server configuration used to
/// accept Lightpanda's `CONNECT` tunnels before forwarding over the bridge's
/// own `SharedTrust`-verified upstream TLS connection.
pub(crate) fn loopback_acceptor() -> io::Result<Arc<ServerConfig>> {
    let key = rcgen::KeyPair::generate().map_err(io::Error::other)?;
    let cert = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .map_err(io::Error::other)?
        .self_signed(&key)
        .map_err(io::Error::other)?;
    #[expect(
        deprecated,
        reason = "rustls 0.23.48 deprecated ring::default_provider for lacking post-quantum algorithms; workspace uses ring rather than aws-lc-rs"
    )]
    let mut config =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .map_err(io::Error::other)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// The `Proxy-Authorization` value of a proxy URL whose password is `token`
/// (RFC 7617's Basic scheme), as a client with those credentials sends it.
fn authorization(token: &str) -> String {
    format!(
        "Basic {}",
        BASE64.encode(format!("{USER}:{token}").as_bytes())
    )
}

/// The bridge's accept loop and what each connection needs.
struct Accepting {
    run: RunIdentity,
    upstream: BridgeUpstream,
    acceptor: Arc<ServerConfig>,
    /// The `Proxy-Authorization` value each request must carry.
    expected: String,
    /// When `true`, refuses every connection with `403 Forbidden` without DNS
    /// or TCP activity (ADR 0105, #4868).
    strict_replay: bool,
    stop: CancellationToken,
    tls_failure: Arc<Mutex<Option<BridgeTlsFailure>>>,
}

impl Accepting {
    /// Accepts until the bridge or the Run ends, an accept failing for a
    /// while, as with too many open files, waited out as every relay does
    /// ([`relay_accepting`]).
    async fn accept(self, listener: TcpListener) {
        let clock = self.run.clock();
        let ending = self.run.owner().child_token();
        relay_accepting(
            || listener.accept(),
            &clock,
            &self.stop,
            &ending,
            |(client, _)| {
                let (upstream, acceptor, expected, strict_replay, stop, clock, tls_failure) = (
                    self.upstream.clone(),
                    Arc::clone(&self.acceptor),
                    self.expected.clone(),
                    self.strict_replay,
                    self.stop.clone(),
                    self.run.clock(),
                    Arc::clone(&self.tls_failure),
                );
                self.run.spawn(async move {
                    tokio::select! {
                        () = stop.cancelled() => {}
                        relayed = relay(client, &upstream, &acceptor, &expected, strict_replay, &clock, &tls_failure) => {
                            if let Err(error) = relayed {
                                tracing::debug!(%error, "a light-browser bridge connection ended early");
                            }
                        }
                    }
                });
            },
        )
        .await;
    }
}

/// A request head the bridge read: its method, target, version and
/// header lines, and the bytes read after it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Head {
    pub(crate) method: String,
    pub(crate) target: String,
    pub(crate) version: String,
    pub(crate) headers: Vec<(String, String)>,
}

impl Head {
    /// Reads a request head from `bytes`, which end at its blank line.
    pub(crate) fn parse(bytes: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?;
        let mut lines = text.split("\r\n");
        let mut request = lines.next()?.split(' ');
        let (method, target, version) = (request.next()?, request.next()?, request.next()?);
        if request.next().is_some() || !version.starts_with("HTTP/1.") {
            return None;
        }
        let headers = lines
            .take_while(|line| !line.is_empty())
            .map(|line| {
                let (name, value) = line.split_once(':')?;
                Some((name.trim().to_owned(), value.trim().to_owned()))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            method: method.to_owned(),
            target: target.to_owned(),
            version: version.to_owned(),
            headers,
        })
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Where a request goes: the URL a `CONNECT` tunnels to, as `https`,
    /// or an absolute-form request's own `http` URL.
    pub(crate) fn destination(&self) -> Option<Url> {
        if self.method == "CONNECT" {
            return Url::parse(&format!("https://{}/", self.target)).ok();
        }
        Url::parse(&self.target)
            .ok()
            .filter(|url| url.scheme() == "http")
    }

    /// The head sent on to the site for an absolute-form request to
    /// `url`: its target in origin form, the proxy's own headers and
    /// `Connection` dropped, and `Connection: close`, one request per
    /// connection.
    pub(crate) fn forwarded(&self, url: &Url) -> Vec<u8> {
        let mut target = url.path().to_owned();
        if let Some(query) = url.query() {
            target.push('?');
            target.push_str(query);
        }
        let mut head = format!("{} {target} {}\r\n", self.method, self.version);
        for (name, value) in &self.headers {
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("proxy-") || lower == "connection" || lower == "keep-alive" {
                continue;
            }
            let _ = write!(head, "{name}: {value}\r\n");
        }
        head.push_str("Connection: close\r\n\r\n");
        head.into_bytes()
    }
}

/// Reads one request from `client`, within [`HEAD_DEADLINE`] on `clock`,
/// and relays it.
async fn relay(
    mut client: impl AsyncRead + AsyncWrite + Unpin,
    upstream: &BridgeUpstream,
    acceptor: &Arc<ServerConfig>,
    expected: &str,
    strict_replay: bool,
    clock: &Clock,
    tls_failure: &Mutex<Option<BridgeTlsFailure>>,
) -> io::Result<()> {
    let (head, rest) = within(clock, HEAD_DEADLINE, read_head(&mut client)).await?;
    let Some(head) = Head::parse(&head) else {
        return answer(&mut client, "400 Bad Request").await;
    };
    let authorized = head
        .header("proxy-authorization")
        .is_some_and(|given| same_token(given, expected));
    if !authorized {
        return client
            .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"goodfetch\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
    }
    let Some(url) = head.destination() else {
        return answer(&mut client, "400 Bad Request").await;
    };
    if strict_replay {
        tracing::debug!("the light-browser bridge refused a connection under strict_replay");
        return answer(&mut client, "403 Forbidden").await;
    }
    let addresses = match upstream.addresses.connectable(&url).await {
        Ok(addresses) => addresses,
        Err(Some(refused)) => {
            tracing::debug!(%refused, "the light-browser bridge refused a connection");
            return answer(&mut client, "403 Forbidden").await;
        }
        Err(None) => return answer(&mut client, "502 Bad Gateway").await,
    };
    let port = url.port_or_known_default().unwrap_or(80);
    if head.method == "CONNECT" {
        let Some(host) = url
            .host_str()
            .map(|host| host.trim_start_matches('[').trim_end_matches(']'))
        else {
            return answer(&mut client, "400 Bad Request").await;
        };
        let mut upstream_tls = match upstream
            .connect_tls(&addresses, host, port, clock, CONNECT_DEADLINE)
            .await
        {
            Ok(stream) => stream,
            Err(failure) => {
                if failure.is_tls() {
                    let mut slot = tls_failure.lock();
                    if slot.is_none() {
                        *slot = Some(failure);
                    }
                }
                return answer(&mut client, "502 Bad Gateway").await;
            }
        };
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        let prefixed = Prefixed {
            prefix: rest,
            offset: 0,
            inner: client,
        };
        let Some(Ok(mut client_tls)) = within_or_none(
            clock,
            CONNECT_DEADLINE,
            TlsAcceptor::from(Arc::clone(acceptor)).accept(prefixed),
        )
        .await
        else {
            return Ok(());
        };
        tokio::io::copy_bidirectional(&mut client_tls, &mut upstream_tls).await?;
        return Ok(());
    }
    let Some(mut upstream_tcp) = upstream
        .connect_tcp(&addresses, port, clock, CONNECT_DEADLINE)
        .await
    else {
        return answer(&mut client, "502 Bad Gateway").await;
    };
    upstream_tcp.write_all(&head.forwarded(&url)).await?;
    upstream_tcp.write_all(&rest).await?;
    tokio::io::copy_bidirectional(&mut client, &mut upstream_tcp).await?;
    Ok(())
}

/// An [`AsyncRead`] + [`AsyncWrite`] stream that yields buffered `prefix`
/// bytes before reading from `inner`.
struct Prefixed<S> {
    prefix: Vec<u8>,
    offset: usize,
    inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for Prefixed<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.offset < self.prefix.len() {
            let remaining = &self.prefix[self.offset..];
            let take = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..take]);
            self.offset += take;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Prefixed<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Answers `status` with no body and closes.
async fn answer(client: &mut (impl AsyncWrite + Unpin), status: &str) -> io::Result<()> {
    client
        .write_all(
            format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
}

/// The request head `client` sent, up to its blank line, and what it sent
/// after it.
async fn read_head(client: &mut (impl AsyncRead + Unpin)) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut read = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        if let Some(end) = read.windows(4).position(|window| window == b"\r\n\r\n") {
            let rest = read.split_off(end + 4);
            return Ok((read, rest));
        }
        if read.len() > MAX_HEAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a request head past its limit",
            ));
        }
        let count = client.read(&mut buffer).await?;
        if count == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        read.extend_from_slice(&buffer[..count]);
    }
}

#[cfg(test)]
mod tests;
