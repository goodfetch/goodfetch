//! The egress relay's TCP network implementation (`Tcp`), socket tuning
//! (`enable_nodelay`), and browser stream serving entrypoint (`serve_browser`).

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::dns::HostMapping;
use goodfetch_engine::egress::{EndpointPolicy, Gate};
use goodfetch_engine::happy_eyeballs::{Delays, Families};
use goodfetch_engine::http_client::{self, DialError, DialOptions, LocalBinding};

use super::leg::Leg;
use super::serve::{self, Network, Observe, ProxyRefused, Relaying, Resolved};

/// The relay's network: TCP connections from this host, names resolved
/// through the Run's `network.resolve` mapping, then the system resolver;
/// with the Session's local addresses, each connection bound to its address
/// of the family and each name resolved by the engine's own resolver from
/// them (ADR 0044).
pub(super) struct Tcp {
    pub(super) mapping: HostMapping,
    /// The upstream proxy's host and port, when there is one.
    pub(super) upstream: Option<(String, u16)>,
    /// The TLS the relay speaks to an `https://` upstream proxy, inside
    /// which it chains.
    pub(super) upstream_tls: Option<Arc<rustls::ClientConfig>>,
    /// How the upstream proxy's own addresses are judged when the relay
    /// connects to the proxy itself.
    pub(super) judged: Option<EndpointPolicy>,
    /// The Session's local addresses, when it has them.
    pub(super) local: Option<LocalBinding>,
    /// The Run's clock, used by Happy Eyeballs dialing.
    pub(super) clock: Clock,
    /// The Happy Eyeballs race delays (`resolver.attempt_delay`).
    pub(super) delays: Delays,
}

/// Binds the per-Session loopback egress relay listener on `127.0.0.1:0`.
#[expect(
    clippy::disallowed_types,
    reason = "the egress relay binds its per-Session loopback TCP listener here (ADR 0060)"
)]
pub(super) async fn bind_loopback() -> io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await
}

/// Enables `TCP_NODELAY` on a relay socket so Nagle + delayed-ACK never stalls
/// small HTTP/1.1 exchanges on loopback or upstream connections.
#[expect(
    clippy::disallowed_types,
    reason = "configures TCP_NODELAY on sockets owned by the egress relay (ADR 0060)"
)]
pub(crate) fn enable_nodelay(stream: &tokio::net::TcpStream) {
    if let Err(error) = stream.set_nodelay(true) {
        tracing::debug!(%error, "could not enable TCP_NODELAY on relay socket");
    }
}

impl Tcp {
    /// A TCP connection to `address`, from the Session's address of its
    /// family when it has local addresses.
    #[expect(
        clippy::disallowed_types,
        reason = "the egress relay opens its outbound TCP connections here (ADR 0060)"
    )]
    pub(super) async fn tcp(&self, address: SocketAddr) -> io::Result<tokio::net::TcpStream> {
        let stream = match &self.local {
            Some(local) => local.connect(address).await,
            None => tokio::net::TcpStream::connect(address).await,
        }?;
        enable_nodelay(&stream);
        Ok(stream)
    }
}

impl Network for Tcp {
    type Stream = Leg;

    async fn resolve(&self, host: &str, port: u16) -> Option<Resolved> {
        let addresses = match &self.local {
            Some(local) => local.lookup(host, port, &self.mapping).await,
            None => http_client::lookup(host, port, &self.mapping).await,
        }
        .ok()?;
        Some(Resolved { addresses })
    }

    async fn connect(&self, address: SocketAddr) -> io::Result<Leg> {
        self.tcp(address).await.map(Leg::Plain)
    }

    fn families(&self) -> Families {
        self.local
            .as_ref()
            .map_or(Families::Both, LocalBinding::families)
    }

    async fn forget(&self, host: &str) {
        if let Some(local) = &self.local {
            local.forget(host).await;
        }
    }

    async fn connect_upstream(&self) -> io::Result<Leg> {
        let Some((host, port)) = &self.upstream else {
            return Err(io::ErrorKind::NotConnected.into());
        };
        // The proxy's own addresses are judged as an Operator-configured
        // endpoint's before any connection, so an answer that changed since
        // the Session's open reaches nothing (ADR 0017).
        let resolved = self
            .resolve(host, *port)
            .await
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        if let Some(judged) = self.judged {
            let url = if host.contains(':') {
                format!("http://[{host}]:{port}")
            } else {
                format!("http://{host}:{port}")
            };
            Gate::Endpoint(judged)
                .judge_host(host, &url)
                .and_then(|judged| judged.addresses(&resolved.addresses))
                .map_err(|refused| {
                    io::Error::new(io::ErrorKind::PermissionDenied, ProxyRefused(refused))
                })?;
        }
        let mut options = self
            .local
            .as_ref()
            .map_or_else(DialOptions::default, LocalBinding::dial_options);
        options.nodelay = true;
        let stream = match http_client::race_addresses(
            host,
            &resolved.addresses,
            self.clock,
            self.delays,
            &options,
        )
        .await
        {
            Ok(won) => won.connection,
            Err(DialError::FamilyUnavailable(_)) => {
                return Err(io::Error::from(io::ErrorKind::AddrNotAvailable));
            }
            Err(DialError::Unreachable { tried, last_error }) => {
                if !tried.is_empty()
                    && let Some(local) = &self.local
                {
                    local.forget(host).await;
                }
                return Err(last_error.unwrap_or_else(|| io::Error::from(io::ErrorKind::NotFound)));
            }
        };
        let Some(config) = &self.upstream_tls else {
            return Ok(Leg::Plain(stream));
        };
        // A proxy whose certificate the Run does not trust is unreachable,
        // as one that refuses the connection is: nothing goes to it.
        Leg::tls(stream, host, Arc::clone(config))
            .await
            .inspect_err(|error| {
                tracing::warn!(
                    %error,
                    proxy = %host,
                    "the egress relay could not open TLS to the upstream proxy"
                );
            })
    }
}

/// Configures an accepted browser TCP socket (`TCP_NODELAY`) and serves it
/// through [`serve::serve`].
#[expect(
    clippy::disallowed_types,
    reason = "serves accepted browser TCP streams owned by the egress relay (ADR 0060)"
)]
pub(super) async fn serve_browser<N, O>(
    browser: tokio::net::TcpStream,
    relaying: &Relaying,
    network: &N,
    observe: &O,
) -> serve::Served
where
    N: Network,
    O: Observe,
{
    enable_nodelay(&browser);
    serve::serve(browser, relaying, network, observe).await
}
