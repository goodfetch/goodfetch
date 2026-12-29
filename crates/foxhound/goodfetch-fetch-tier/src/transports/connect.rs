//! The TCP connections of the HTTP tier's transports (ADR 0118; RFC 8305),
//! reqwest's and `wreq`'s, each library opening its connections through
//! [`Connect`], given to its client as its TCP connector: delegates pre-judged
//! Happy Eyeballs dialing and socket options to
//! [`goodfetch_engine::http_client::race_addresses`], from the Session's local
//! address of each attempt's family and bound to its interface's device
//! (ADR 0044).
//!
//! The resolver answers both families at once, so the race starts with
//! both ready: `resolver.resolution_delay` has no answer to wait for here,
//! as on the engine's paths whose answer is judged before the race (ADR
//! 0118). The next address starts after `resolver.attempt_delay`, or at
//! once when an attempt fails. A name whose every address failed is
//! forgotten, so the next connection asks again (RFC 8305 section 9).
//!
//! Each socket keeps the libraries' own defaults: TCP keepalive after 15 s
//! of quiet, every 15 s, 3 probes, and on Linux a 30 s user timeout; the
//! library sets `TCP_NODELAY` on the stream it is given.

use std::error::Error;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::happy_eyeballs::Delays;
use goodfetch_engine::http_client::{self, DialError, DialOptions};
use goodfetch_engine::local_addresses::{Device, SessionAddresses};
use goodfetch_engine::tls::{ClientCertificates, SharedTrust};

use super::{AddressCheck, BridgeUpstream, LocalSource, ResolveFailure, Resolver, TransportConfig};

/// What a connection that could not open fails with.
type BoxError = Box<dyn Error + Send + Sync>;

/// TCP keepalive: the first probe after 15 s of quiet, then every 15 s,
/// 3 unanswered probes ending the connection, as reqwest and `wreq` set.
const KEEPALIVE: socket2::TcpKeepalive = socket2::TcpKeepalive::new()
    .with_time(Duration::from_secs(15))
    .with_interval(Duration::from_secs(15))
    .with_retries(3);

/// How long sent data may stay unacknowledged before Linux ends the
/// connection, as reqwest and `wreq` set.
#[cfg(target_os = "linux")]
const USER_TIMEOUT: Duration = Duration::from_secs(30);

/// Builds [`DialOptions`] carrying the HTTP fetch tier's socket options
/// (`KEEPALIVE`, Linux `USER_TIMEOUT`), Session local addresses, and bound
/// interface device (ADRs 0044 and 0118).
#[cfg_attr(
    not(target_os = "linux"),
    expect(
        clippy::clone_on_copy,
        reason = "Device is Clone-only on Linux (Arc<str>) and Copy on macOS/Windows"
    )
)]
pub(super) fn dial_options(local: Option<&LocalSource>, device: &Device) -> DialOptions {
    DialOptions {
        local: local.map(|local| SessionAddresses {
            ipv4: local.ipv4,
            ipv6: local.ipv6,
        }),
        device: device.clone(),
        nodelay: false,
        keepalive: Some(KEEPALIVE),
        #[cfg(target_os = "linux")]
        user_timeout: Some(USER_TIMEOUT),
    }
}

/// A transport's TCP connector: a connection to a URI's host, the site's
/// or its proxy's, raced over the addresses the transport's resolver gives.
/// Clones share the resolver.
#[derive(Clone, Debug)]
pub(super) struct Connect {
    resolver: Arc<Resolver>,
    clock: Clock,
    delays: Delays,
    local: Option<LocalSource>,
    device: Device,
}

impl Connect {
    /// The connector of a transport under `config`, whose names `resolver`
    /// answers.
    pub(super) fn new(config: &TransportConfig, resolver: Arc<Resolver>) -> Self {
        Self {
            resolver,
            clock: config.clock,
            delays: config.delays,
            local: config.local.clone(),
            device: Device::of(
                config
                    .local
                    .as_ref()
                    .and_then(|local| local.interface.as_deref()),
            ),
        }
    }

    /// Builds the light-browser bridge's upstream connection policy using this
    /// connector's Session local address, Happy Eyeballs delays, and bound
    /// interface device (issue 1657).
    #[cfg_attr(
        not(target_os = "linux"),
        expect(
            clippy::clone_on_copy,
            reason = "Device is Clone-only on Linux (Arc<str>) and Copy on macOS/Windows"
        )
    )]
    pub(super) fn bridge_upstream(
        &self,
        addresses: AddressCheck,
        trust: SharedTrust,
        client_certificates: Option<ClientCertificates>,
    ) -> BridgeUpstream {
        BridgeUpstream {
            addresses,
            local: self.local.clone(),
            device: self.device.clone(),
            delays: self.delays,
            trust,
            client_certificates,
        }
    }

    /// A connection to `uri`'s host on its port: its address, or the race
    /// over those its name resolves to.
    #[expect(
        clippy::disallowed_types,
        reason = "the HTTP fetch tier's TCP connector returns its opened socket stream (ADR 0060)"
    )]
    async fn to(&self, uri: &http::Uri) -> Result<tokio::net::TcpStream, BoxError> {
        let host = uri.host().ok_or(ResolveFailure::NotResolved)?;
        let host = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        let port = uri.port_u16().unwrap_or(match uri.scheme_str() {
            Some("https") => 443,
            _ => 80,
        });
        let (name, addresses) = if let Ok(address) = host.parse::<IpAddr>() {
            (None, vec![SocketAddr::new(address, port)])
        } else {
            let addresses = self.resolver.addresses(host.to_owned()).await?;
            (
                Some(host),
                addresses
                    .into_iter()
                    .map(|address| SocketAddr::new(address.ip(), port))
                    .collect(),
            )
        };
        let options = dial_options(self.local.as_ref(), &self.device);
        match http_client::race_addresses(host, &addresses, self.clock, self.delays, &options).await
        {
            Ok(won) => Ok(won.connection),
            Err(DialError::Unreachable { tried, last_error }) => {
                if let Some(name) = name
                    && !tried.is_empty()
                {
                    self.resolver.forget(name).await;
                }
                Err(last_error.map_or_else(|| ResolveFailure::NotResolved.into(), Into::into))
            }
            Err(DialError::FamilyUnavailable(unavailable)) => Err(ResolveFailure::Family {
                name: unavailable.name,
                held: unavailable.held,
            }
            .into()),
        }
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "the HTTP fetch tier's TCP connector service returns its opened socket stream (ADR 0060)"
)]
impl tower_service::Service<http::Uri> for Connect {
    type Response = tokio::net::TcpStream;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<tokio::net::TcpStream, BoxError>> + Send>>;

    fn poll_ready(&mut self, _context: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: http::Uri) -> Self::Future {
        let connect = self.clone();
        Box::pin(async move { connect.to(&uri).await })
    }
}
