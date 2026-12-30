//! The endpoint rule (ADRs 0017, 0049, 0050 and 0067; spec #564): the one
//! rule set every listener `transport` opens holds what reaches it to. A
//! listener binds to loopback unless its configuration names another
//! address. Its token is 256 random bits from the OS generator, never from
//! `Entropy`, compared in time that depends only on its length, and taken
//! as `Authorization: Bearer` on HTTP and in `hello` on a socket, never
//! from a query string. An HTTP request's `Host` must name an IP address or
//! `localhost`, or one of the names the listener is reached at, never a
//! name a DNS-rebinding page could point at it, and a request carrying an
//! `Origin` must carry an allowed one: a missing `Origin` is accepted only
//! where a browser page cannot send the request cross-site, such as a
//! same-origin read or a request with a header token. [`refusal`] holds
//! both rules, each listener naming what it admits. Every refusal, of a
//! token, a `Host` or an `Origin`, is logged under [`REFUSAL_TARGET`] with
//! its [`Listener`] and its reason, and recorded in the Audit log as an
//! endpoint authentication failure, `{listener, reason}`; neither ever
//! holds a token. Listeners of other areas (the HTTP listener, MCP over
//! HTTP, the Live view, raw CDP, the peer link) are wrapped with this
//! module by their own tickets.

use std::fmt::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use crate::sync::Mutex;

use goodfetch_protocol::audit::{
    AUDIT_REFUSALS_PER_MINUTE, Actor, ENDPOINT_AUTHENTICATION_FAILED, ENDPOINT_REFUSALS_FOLDED,
    EndpointRefusal, FoldedRefusals, Listener, RefusalReason, TLS_TERMINATED_UPSTREAM,
};
use goodfetch_protocol::catalog::SharedTypeValue;
use goodfetch_protocol::daemon::TrustedProxy;
use jiff::Timestamp;
use subtle::ConstantTimeEq as _;
use tokio::time::Instant;

use crate::audit::{AuditLog, Origin};
use crate::clock::Clock;
use crate::settings::{Settings, get_or_default};
use crate::tasks::TaskOwner;
use crate::tls::ServingCertificate;

/// The `tracing` target of a listener's refusals.
pub const REFUSAL_TARGET: &str = "goodfetch::rpc::refusal";

/// How many bytes of the OS generator a token takes: 256 bits.
const TOKEN_BYTES: usize = 32;

/// A new token from the OS generator, never from `Entropy` (ADR 0059): 32
/// bytes, in lowercase hex.
///
/// # Errors
///
/// When the OS generator gives nothing.
pub fn new_token() -> Result<String, getrandom::Error> {
    let mut bytes = [0; TOKEN_BYTES];
    getrandom::fill(&mut bytes)?;
    Ok(bytes.iter().fold(String::new(), |mut token, byte| {
        let _ = write!(token, "{byte:02x}");
        token
    }))
}

/// Whether `given` is the secret `expected`, such as a token or a MAC, in
/// time that depends only on their lengths, so a Client cannot guess one
/// byte at a time.
///
/// Accumulates XOR differences branchlessly with [`std::hint::black_box`] and
/// converts to `bool` once at the end, avoiding per-byte `Choice::from`
/// `debug_assert!` branches under debug-assertion builds (`[profile.ci-test]`)
/// that LLVM lowers to secret-dependent branches on `aarch64`.
pub fn same_token(given: &str, expected: &str) -> bool {
    let (given, expected) = (given.as_bytes(), expected.as_bytes());
    if given.len() != expected.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&left, &right) in given.iter().zip(expected.iter()) {
        diff = std::hint::black_box(diff | (left ^ right));
    }
    bool::from(std::hint::black_box(diff).ct_eq(&0))
}

/// Whether `given` carries the same HTTP `Basic` authorization credential as
/// `expected_basic` (`"Basic <base64>"`), normalizing scheme case
/// (`basic`/`Basic`/`BASIC`) and arbitrary ASCII whitespace around the scheme
/// and base64 token (RFC 9110 §11.1, issue #1044 B8) while comparing the
/// base64 token in constant time.
#[must_use]
pub fn same_basic_authorization(given: &str, expected_basic: &str) -> bool {
    let Some((exp_scheme, exp_rest)) = expected_basic
        .trim_ascii()
        .split_once(|c: char| c.is_ascii_whitespace())
    else {
        return false;
    };
    if !exp_scheme.eq_ignore_ascii_case("basic") {
        return false;
    }
    let exp_token = exp_rest.trim_ascii();
    let Some((scheme, rest)) = given
        .trim_ascii()
        .split_once(|c: char| c.is_ascii_whitespace())
    else {
        return false;
    };
    scheme.eq_ignore_ascii_case("basic") && same_token(rest.trim_ascii(), exp_token)
}

/// The names a listener is reached at, as `host:port`, or `host` for a
/// default port: a request's `Host` names one of them, and its `Origin`
/// one of them over `http`, or over `https` on a Connection the listener
/// terminated TLS on (ADRs 0017 and 0049).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Authorities {
    names: Vec<String>,
    /// What its `Origin` starts with: `http://`, or `https://` over TLS.
    origin_scheme: &'static str,
}

impl Authorities {
    /// The names of a listener at the loopback `address`: the address
    /// itself and `localhost`, each with its port.
    pub fn loopback(address: SocketAddr) -> Self {
        let port = address.port();
        Self {
            names: vec![address.to_string(), format!("localhost:{port}")],
            origin_scheme: "http://",
        }
    }

    /// These names on a Connection the listener terminated TLS on, which
    /// reached `local` naming `server_name` in its handshake: also that
    /// address and that name with its port, or bare at `443`, its `Origin`
    /// over `https`. A DNS-rebinding page cannot reach them, since its
    /// browser does not take the listener's certificate for its own name.
    pub(crate) fn over_tls(&self, server_name: Option<&str>, local: Option<SocketAddr>) -> Self {
        let mut names = self.names.clone();
        if let Some(local) = local {
            names.push(local.to_string());
            if let Some(server_name) = server_name {
                names.push(match local.port() {
                    443 => server_name.to_owned(),
                    port => format!("{server_name}:{port}"),
                });
            }
        }
        Self {
            names,
            origin_scheme: "https://",
        }
    }

    /// These names on a request a trusted proxy forwarded with `host` and
    /// `proto`, its `X-Forwarded-Host` and `X-Forwarded-Proto`, each read
    /// for its first value: when `proto` is `https`, also `host`, its
    /// `Origin` over `https`. A name forwarded over plain HTTP joins
    /// nothing, since a DNS-rebinding page could have sent it; over `https`
    /// the proxy served it a certificate for that name, which the page's
    /// browser takes for no other name.
    pub(crate) fn forwarded(&self, host: Option<&str>, proto: Option<&str>) -> Self {
        let first = |value: &str| {
            value
                .split(',')
                .next()
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        if !proto.is_some_and(|proto| first(proto).eq_ignore_ascii_case("https")) {
            return self.clone();
        }
        let mut names = self.names.clone();
        names.extend(host.map(first).filter(|host| !host.is_empty()));
        Self {
            names,
            origin_scheme: "https://",
        }
    }

    /// Whether `host`, a request's `Host`, is one of these names.
    pub fn admits_host(&self, host: &str) -> bool {
        self.names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(host))
    }

    /// Whether `origin`, a request's `Origin`, is one of these names over
    /// its scheme.
    pub fn admits_origin(&self, origin: &str) -> bool {
        origin
            .strip_prefix(self.origin_scheme)
            .is_some_and(|authority| self.admits_host(authority))
    }

    /// An external authority (`host:port` or `host`) for building URLs that
    /// remote callers fetch (such as thin webhook `fetch_url`, ADR 0027):
    /// prefers an explicit non-loopback hostname, then a non-loopback IP, and
    /// avoids unspecified wildcard bind addresses (`0.0.0.0`, `[::]`).
    pub(crate) fn advertised(&self, bound: SocketAddr) -> String {
        fn host_part(name: &str) -> &str {
            if let Some(rest) = name.strip_prefix('[') {
                rest.split(']').next().unwrap_or(name)
            } else {
                name.split(':').next().unwrap_or(name)
            }
        }
        let is_unspecified = |name: &str| {
            name == "0.0.0.0"
                || name.starts_with("0.0.0.0:")
                || name == "[::]"
                || name.starts_with("[::]:")
                || name == "::"
        };
        let is_loopback_name = |name: &str| {
            name.starts_with("127.")
                || name.starts_with("[::1]")
                || name == "localhost"
                || name.starts_with("localhost:")
        };
        if let Some(hostname) = self.names.iter().find(|name| {
            !is_unspecified(name)
                && !is_loopback_name(name)
                && host_part(name).parse::<IpAddr>().is_err()
        }) {
            return hostname.clone();
        }
        if let Some(public_ip) = self
            .names
            .iter()
            .find(|name| !is_unspecified(name) && !is_loopback_name(name))
        {
            return public_ip.clone();
        }
        if !bound.ip().is_unspecified() {
            return bound.to_string();
        }
        if let Some(non_wild) = self.names.iter().find(|name| !is_unspecified(name)) {
            return non_wild.clone();
        }
        format!("localhost:{}", bound.port())
    }
}

/// How an Exposed Daemon's address is reached (ADR 0049): the names its
/// WebSocket handshakes may carry, and where TLS is terminated.
#[derive(Clone, Debug)]
pub struct Exposure {
    /// The names a handshake's `Host` may carry.
    pub authorities: Authorities,
    /// Where its Connections' TLS is terminated.
    pub termination: Termination,
}

impl Exposure {
    /// Records in `audit` at `now`, when TLS is terminated in front of the
    /// Daemon at `address`, that choice and the proxies it trusts, as
    /// `tls_terminated_upstream` (ADR 0049).
    pub(crate) async fn record_upstream(&self, audit: &AuditLog, address: String, now: Timestamp) {
        let Termination::Upstream(proxies) = &self.termination else {
            return;
        };
        let origin = Origin {
            actor: Actor::Engine,
            surface: None,
            layer: None,
            run_id: None,
        };
        let trusted: Vec<String> = proxies.iter().map(ToString::to_string).collect();
        let details = serde_json::json!({ "address": address, "trusted_proxies": trusted });
        if let Err(error) = audit
            .record(&origin, &TLS_TERMINATED_UPSTREAM, details, now)
            .await
        {
            tracing::error!(%error, "the Audit log did not record that TLS is terminated upstream");
        }
    }
}

impl From<Authorities> for Exposure {
    fn from(authorities: Authorities) -> Self {
        Self {
            authorities,
            termination: Termination::Plain,
        }
    }
}

/// Where an Exposed Daemon's TLS is terminated (ADR 0049).
#[derive(Clone, Debug)]
pub enum Termination {
    /// Nowhere: a Daemon on loopback.
    Plain,
    /// By the Daemon, with this certificate served to every Connection's
    /// TLS handshake: a Connection that opens with no handshake is refused.
    Tls(ServingCertificate),
    /// In front of the Daemon (`daemon.tls.upstream`), which serves in
    /// plain and reads a WebSocket handshake's `X-Forwarded-Host` and
    /// `X-Forwarded-Proto` only from a peer one of these proxies holds
    /// (`daemon.trusted_proxies`).
    Upstream(Vec<TrustedProxy>),
}

impl Termination {
    /// Whether a handshake from `peer` has its `X-Forwarded-*` read: only
    /// from a proxy the Daemon trusts, behind TLS terminated upstream.
    pub(crate) fn trusts(&self, peer: Option<SocketAddr>) -> bool {
        match self {
            Self::Upstream(proxies) => {
                peer.is_some_and(|peer| proxies.iter().any(|proxy| proxy.holds(peer.ip())))
            }
            Self::Plain | Self::Tls(_) => false,
        }
    }
}

/// What a listener admits as a request's `Host`.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Hosts<'a> {
    /// An IP address or `localhost`, with any port: a listener whose names
    /// its operator chooses, such as the ops listener a pod's address
    /// reaches.
    Address,
    /// One of the names it is reached at.
    Named(&'a Authorities),
}

/// What a listener admits as a request's `Origin`.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Origins<'a> {
    /// None: no browser page calls the listener.
    Forbidden,
    /// Missing `Origin` is accepted (for requests carrying a header token
    /// that a browser page cannot send cross-site); when present, it must
    /// match one of these names over its scheme.
    Optional(&'a [&'a Authorities]),
    /// One of these names over `http`, and a missing one is refused: a
    /// request a page of another origin could send, such as a WebSocket
    /// handshake.
    Required(&'a [&'a Authorities]),
}

/// Why a request was refused for its `Host` or its `Origin`, by its
/// endpoint table's rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    HostForeign,
    OriginMissing,
    OriginForeign,
}

impl Refusal {
    /// The rule, whose name the refusal's log record and Audit log entry
    /// carry.
    pub(crate) fn reason(self) -> RefusalReason {
        match self {
            Self::HostForeign => RefusalReason::HostForeign,
            Self::OriginMissing => RefusalReason::OriginMissing,
            Self::OriginForeign => RefusalReason::OriginForeign,
        }
    }
}

/// The rule a request with `host` and `origin` breaks at a listener that
/// admits `hosts` and `origins`, if any: its `Host` first, then its
/// `Origin`.
pub(crate) fn refusal(
    host: Option<&str>,
    origin: Option<&str>,
    hosts: Hosts<'_>,
    origins: Origins<'_>,
) -> Option<Refusal> {
    let host_admitted = match hosts {
        Hosts::Address => names_an_address(host),
        Hosts::Named(authorities) => host.is_some_and(|host| authorities.admits_host(host)),
    };
    if !host_admitted {
        return Some(Refusal::HostForeign);
    }
    let admitted = |origin: &str, among: &[&Authorities]| {
        among
            .iter()
            .any(|authorities| authorities.admits_origin(origin))
    };
    match (origins, origin) {
        (Origins::Forbidden | Origins::Optional(_), None) => None,
        (Origins::Required(_), None) => Some(Refusal::OriginMissing),
        (Origins::Forbidden, Some(_)) => Some(Refusal::OriginForeign),
        (Origins::Optional(among) | Origins::Required(among), Some(origin)) => {
            (!admitted(origin, among)).then_some(Refusal::OriginForeign)
        }
    }
}

/// The bearer token of a request's `Authorization` header, if any.
pub(crate) fn bearer(headers: &hyper::header::HeaderMap) -> Option<&str> {
    let value = headers.get(hyper::header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let trimmed = token.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Whether an HTTP request's `Host`, with or without a port, names an IP
/// address or `localhost`: a name a DNS-rebinding page could point at the
/// listener does not, and neither does a missing one.
fn names_an_address(host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    let name = match host.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or_default(),
        None => host.rsplit_once(':').map_or(host, |(name, _)| name),
    };
    name.eq_ignore_ascii_case("localhost") || name.parse::<IpAddr>().is_ok()
}

/// Where a listener records its refusals: the user's Audit log, each entry
/// at the clock's wall time. A listener outside `transport`, such as a Session's proxy relay,
/// takes the engine's ([`crate::EngineContext::refusals`]). Every refusal is
/// logged, and each listener records at most `audit.refusals_per_minute`
/// of them in a minute, from its first: once the minute ends, one
/// `endpoint_refusals_folded` entry counts those past them, so a Client
/// that tries token after token cannot fill the log (#2324). Clones share
/// their minutes.
#[derive(Clone)]
pub struct Refusals {
    audit: AuditLog,
    clock: Clock,
    limited_under: Option<Settings>,
    folding: Arc<Folding>,
}

/// Each listener's current minute, and the owner of the tasks that record
/// what a minute folded once it ends.
struct Folding {
    owner: Arc<TaskOwner>,
    minutes: Mutex<Vec<Minute>>,
}

/// One listener's minute of refusals.
struct Minute {
    listener: Listener,
    ends: Instant,
    recorded: u64,
    folded: u64,
}

impl Minute {
    fn starting(listener: Listener, now: Instant) -> Self {
        Self {
            listener,
            ends: now + REFUSALS_MINUTE,
            recorded: 0,
            folded: 0,
        }
    }
}

/// What becomes of one refusal in the Audit log.
enum Kept {
    /// Recorded as an entry of its own.
    Recorded,
    /// Counted in its minute's `endpoint_refusals_folded` entry; the first
    /// one folded says when its minute ends.
    Folded { first_until: Option<Instant> },
}

/// How long a listener's minute of refusals lasts.
const REFUSALS_MINUTE: Duration = Duration::from_secs(60);

impl Refusals {
    /// Refusals recorded in `audit` at `clock`'s wall time, what a minute
    /// folded recorded by a task of `owner` at its end, or once `owner`
    /// stops; at most `audit.refusals_per_minute`'s default of each
    /// listener in a minute, until [`Refusals::limited_under`].
    pub fn new(audit: AuditLog, clock: Clock, owner: Arc<TaskOwner>) -> Self {
        Self {
            audit,
            clock,
            limited_under: None,
            folding: Arc::new(Folding {
                minutes: Mutex::owned(Vec::new(), owner.state_owner()),
                owner,
            }),
        }
    }

    /// The same refusals, each listener's limit in a minute read from
    /// `settings`' `audit.refusals_per_minute` at each refusal.
    #[must_use]
    pub fn limited_under(mut self, settings: Settings) -> Self {
        self.limited_under = Some(settings);
        self
    }

    /// Logs that `listener` refused an attempt for `reason`, such as
    /// `token_wrong`, and records it in the Audit log, or counts it in its
    /// minute's `endpoint_refusals_folded` entry once that minute recorded
    /// its limit.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the entry recorded, or counted.
    pub async fn refused(&self, listener: Listener, reason: RefusalReason) {
        tracing::warn!(
            target: REFUSAL_TARGET,
            listener = listener.as_str(),
            reason = reason.as_str(),
            "a listener refused an attempt"
        );
        let per_minute = self.per_minute().await;
        match self.keep(listener, per_minute) {
            Kept::Recorded => {
                let details = serde_json::to_value(EndpointRefusal { listener, reason })
                    .expect("invariant: a refusal's details serialize");
                self.record(&ENDPOINT_AUTHENTICATION_FAILED, details).await;
            }
            Kept::Folded {
                first_until: Some(ends),
            } => self.fold_until(listener, ends),
            Kept::Folded { first_until: None } => {}
        }
    }

    /// How many refusals of one listener a minute records.
    async fn per_minute(&self) -> u64 {
        let Some(settings) = &self.limited_under else {
            return get_or_default(None, &AUDIT_REFUSALS_PER_MINUTE);
        };
        let machine = settings.snapshot().await;
        let resolved = machine
            .resolved()
            .inspect_err(|error| {
                tracing::warn!(%error, "`audit.refusals_per_minute` cannot be read, so its default holds");
            })
            .ok();
        get_or_default(resolved, &AUDIT_REFUSALS_PER_MINUTE)
    }

    /// Counts one refusal of `listener` in its minute, which starts at the
    /// first refusal after the last one ended and everything it folded was
    /// recorded.
    fn keep(&self, listener: Listener, per_minute: u64) -> Kept {
        let now = self.clock.now();
        let mut minutes = self.folding.minutes.lock();
        let at = minutes
            .iter()
            .position(|minute| minute.listener == listener)
            .unwrap_or_else(|| {
                minutes.push(Minute::starting(listener, now));
                minutes.len() - 1
            });
        let minute = &mut minutes[at];
        if now >= minute.ends && minute.folded == 0 {
            *minute = Minute::starting(listener, now);
        }
        if now < minute.ends && minute.recorded < per_minute {
            minute.recorded = minute.recorded.saturating_add(1);
            return Kept::Recorded;
        }
        minute.folded = minute.folded.saturating_add(1);
        Kept::Folded {
            first_until: (minute.folded == 1).then_some(minute.ends),
        }
    }

    /// Records, at `ends` or once the owner stops, how many refusals of
    /// `listener` its minute folded.
    fn fold_until(&self, listener: Listener, ends: Instant) {
        let refusals = self.clone();
        let stopping = self.folding.owner.token().clone();
        self.folding.owner.spawn(async move {
            tokio::select! {
                () = stopping.cancelled() => {}
                () = refusals.clock.sleep_until(ends) => {}
            }
            let folded = refusals.take_folded(listener);
            if folded > 0 {
                let details = serde_json::to_value(FoldedRefusals { listener, folded })
                    .expect("invariant: folded refusals' details serialize");
                refusals.record(&ENDPOINT_REFUSALS_FOLDED, details).await;
            }
        });
    }

    /// How many refusals of `listener` its minute folded, from now counted
    /// as recorded.
    fn take_folded(&self, listener: Listener) -> u64 {
        let mut minutes = self.folding.minutes.lock();
        minutes
            .iter_mut()
            .find(|minute| minute.listener == listener)
            .map_or(0, |minute| std::mem::take(&mut minute.folded))
    }

    /// Appends an entry of `kind`, which the engine writes.
    async fn record(&self, kind: &'static SharedTypeValue, details: serde_json::Value) {
        let origin = Origin {
            actor: Actor::Engine,
            surface: None,
            layer: None,
            run_id: None,
        };
        let now = self.clock.timestamp();
        if let Err(error) = self.audit.record(&origin, kind, details, now).await {
            tracing::error!(%error, kind = kind.name, "the Audit log did not record a listener's refusal");
        }
    }
}

#[cfg(test)]
mod tests;
