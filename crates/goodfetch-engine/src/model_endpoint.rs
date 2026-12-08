//! A Model provider's endpoint (ADRs 0017, 0042, 0043 and 0101): the server a
//! built-in Model provider adapter reaches, an Operator-configured endpoint of
//! [`ConfiguredKind::ModelProvider`].
//!
//! Enforces `egress.offline`, `egress.no_private_endpoints`, `network.resolve`,
//! and `tls.trusted_cas` on every connection, judging the URL before lookup and
//! every resolved address before opening any TCP socket (blocking SSRF and DNS
//! rebinding).

use std::net::{IpAddr, SocketAddr};

use goodfetch_protocol::egress::{EGRESS_OFFLINE, EgressRule};

use crate::clock::Clock;
use crate::dns::HostMapping;
use crate::egress::{ConfiguredKind, EndpointPolicy, Gate, Refused};
use crate::happy_eyeballs::Delays;
use crate::http_client::{self, WholeFailure};
use crate::settings::Resolved;
use crate::tasks::TaskStarter;
use crate::tls::Trust;

/// Why a connection to a Model provider's endpoint could not be opened.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ModelEndpointError {
    /// The egress policy (`egress.offline`, `egress.no_private_endpoints`, or
    /// scheme/host rules) refused the endpoint before connecting.
    #[error("{0}")]
    Refused(Refused),
    /// DNS resolution or TCP connection failed.
    #[error("the Model provider's endpoint did not answer")]
    Network,
}

/// Outbound network policy, resolver mapping and TLS trust for one Run's Model
/// provider connections (ADRs 0017, 0042 and 0043).
#[derive(Clone, Debug)]
pub struct ModelEndpoint {
    offline: bool,
    policy: EndpointPolicy,
    resolve: HostMapping,
    trust: Trust,
    clock: Clock,
    delays: Delays,
}

impl ModelEndpoint {
    /// Builds a Model provider endpoint from `settings` (when resolved for a
    /// Run), reading `egress.offline`, `egress.no_private_endpoints`,
    /// `network.resolve`, `resolver.*` delays, and `tls.trusted_cas` (loaded on
    /// `owner`'s blocking work).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the loaded trust store.
    pub async fn of(settings: Option<&Resolved>, clock: Clock, owner: &TaskStarter) -> Self {
        let Some(resolved) = settings else {
            return Self::direct(clock);
        };
        let trust = Trust::of(resolved, owner).await;
        Self {
            offline: resolved.get::<bool>(&EGRESS_OFFLINE),
            policy: EndpointPolicy::of(resolved),
            resolve: HostMapping::of(resolved),
            trust,
            clock,
            delays: Delays::of(resolved),
        }
    }

    /// A default endpoint with Mozilla roots, no private-endpoint block, no
    /// offline lock, and no `network.resolve` overrides (for tests without
    /// resolved settings).
    #[must_use]
    pub fn direct(clock: Clock) -> Self {
        Self {
            offline: false,
            policy: EndpointPolicy::default(),
            resolve: HostMapping::default(),
            trust: Trust::default_roots(),
            clock,
            delays: Delays::default(),
        }
    }

    /// The TLS certificate trust for this endpoint (`tls.trusted_cas` beside
    /// Mozilla's roots).
    #[must_use]
    pub fn trust(&self) -> &Trust {
        &self.trust
    }

    /// Pre-flight egress judgment of `url` before reserving limits or opening a
    /// socket: enforces `egress.offline`, HTTP/HTTPS scheme, and (for literal
    /// IP hosts) `egress.no_private_endpoints`.
    ///
    /// # Errors
    ///
    /// [`Refused`] when `egress.offline` is set, the scheme is disallowed, or a
    /// literal IP address is refused under `egress.no_private_endpoints`.
    pub fn judge(&self, url: &str) -> Result<(), Refused> {
        if self.offline {
            return Err(offline_refusal(url));
        }
        let judged = Gate::Endpoint(self.policy).judge(url)?;
        if let (Some(address), Some(port)) = (judged.host().parse::<IpAddr>().ok(), judged.port()) {
            judged.addresses(&[SocketAddr::new(address, port)])?;
        }
        Ok(())
    }

    /// Resolves `host` through `network.resolve` / DNS, judges every resolved
    /// address under `ConfiguredKind::ModelProvider` (`egress.offline` and
    /// `egress.no_private_endpoints`), and connects via Happy Eyeballs strictly
    /// to those validated addresses.
    ///
    /// # Errors
    ///
    /// - [`ModelEndpointError::Refused`] when `egress.offline` is set or the
    ///   host or any resolved address is refused.
    /// - [`ModelEndpointError::Network`] when resolution or TCP connection
    ///   fails.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes every TCP attempt in flight.
    #[expect(
        clippy::disallowed_types,
        reason = "ModelEndpoint returns the engine's own outbound TCP stream opened through http_client (ADRs 0043 and 0060)"
    )]
    pub async fn connect(
        &self,
        named: &str,
        host: &str,
        port: u16,
    ) -> Result<tokio::net::TcpStream, ModelEndpointError> {
        if self.offline {
            return Err(ModelEndpointError::Refused(offline_refusal(named)));
        }
        http_client::connect_configured(
            ConfiguredKind::ModelProvider,
            Gate::Endpoint(self.policy),
            &self.resolve,
            self.clock,
            self.delays,
            named,
            host,
            port,
            true,
        )
        .await
        .map_err(|failure| match failure {
            WholeFailure::Refused(refused) => ModelEndpointError::Refused(refused),
            WholeFailure::CertificateInvalid(_)
            | WholeFailure::ClientCertificate(_)
            | WholeFailure::Network
            | WholeFailure::TooLong { .. } => ModelEndpointError::Network,
        })
    }
}

fn offline_refusal(url: &str) -> Refused {
    Refused {
        url: url.to_owned(),
        rule: EgressRule::DomainPolicy,
        address: None,
        setting: Some(EGRESS_OFFLINE.name),
    }
}
