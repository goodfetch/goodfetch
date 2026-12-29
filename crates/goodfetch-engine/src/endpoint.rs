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

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::sync::Mutex;

pub use goodfetch_endpoint_guard::{
    Authorities, BearerRefusal, Hosts, OriginScheme, Origins, REFUSAL_TARGET, Refusal,
    TLS_HANDSHAKE_RECORD_TYPE, bearer_token, check_bearer_token, is_tls_client_hello, new_token,
    query_carries_token, refusal, same_token, trusts_proxy,
};
use goodfetch_protocol::audit::{
    AUDIT_REFUSALS_PER_MINUTE, Actor, ENDPOINT_AUTHENTICATION_FAILED, ENDPOINT_REFUSALS_FOLDED,
    EndpointRefusal, FoldedRefusals, Listener, RefusalReason, TLS_TERMINATED_UPSTREAM,
};
use goodfetch_protocol::catalog::SharedTypeValue;
use goodfetch_protocol::daemon::TrustedProxy;
use jiff::Timestamp;
use tokio::time::Instant;

use crate::audit::{AuditLog, Origin};
use crate::clock::Clock;
use crate::settings::{Settings, get_or_default};
use crate::tasks::TaskOwner;
use crate::tls::ServingCertificate;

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
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the entry recorded or unrecorded.
    pub async fn record_upstream(&self, audit: &AuditLog, address: String, now: Timestamp) {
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
            Self::Upstream(proxies) => trusts_proxy(proxies, peer),
            Self::Plain | Self::Tls(_) => false,
        }
    }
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
