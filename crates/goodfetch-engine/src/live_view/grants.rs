//! Live view grant lifecycle actor and RPC handlers (`session.grant_live_view`,
//! `session.revoke_live_view`; ADRs 0031, 0128 and 0149; issue 1014).
//!
//! Each grant is owned by `LiveView`'s actor, changes state strictly through
//! [`super::grant::transition`], is single-use for opening one channel, checks
//! `Origin` against its allowed origins list, closes its open channel on
//! revocation, expiry or Session end, and records issuance, opening and ending
//! in the Audit log without ever recording the grant token.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::catalog::SharedTypeValue;
use goodfetch_protocol::daemon::DaemonToken;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::live_view::{
    GRANT_MAX_TTL, LIVE_VIEW_GRANT_ISSUED, LIVE_VIEW_GRANT_OPENED, LIVE_VIEW_GRANT_REVOKED,
    LiveViewEnd, LiveViewGrant, LiveViewGrantId, LiveViewGrantMode, LiveViewGrantRefusalReason,
};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::{SETTING_INVALID, SettingInvalidDetails};
use jiff::Timestamp;
use serde_json::{Value, json};
use tokio::sync::{Notify, oneshot, watch};
use tokio::time::Instant;

use super::grant::{self, GrantEffect, GrantEvent, GrantState, origin_matches};
use crate::audit::{AuditLog, Origin};
use crate::call_error::CallError;
use crate::clock::Clock;
use crate::endpoint::{new_token, same_token};
use crate::sync::{Mutex, StateOwner};
use crate::tasks::TaskStarter;

/// Maximum number of terminal (ended) grant records kept in memory so late
/// attempts still report exact `used` / `revoked` / `expired` reasons without
/// unbounded memory growth.
const MAX_ENDED_GRANTS: usize = 1024;

/// Maximum number of concurrent active (`Issued` or `Open`) grants and their
/// watcher tasks per Daemon, keeping memory and task counts bounded.
pub(super) const MAX_ACTIVE_GRANTS: usize = 256;

/// One deferred Audit entry produced synchronously while mutating the grant
/// table, recorded once the lock is released.
pub(super) type GrantAuditTask = (Origin, &'static SharedTypeValue, Value);

/// A grant admitted on a Live view channel's `open` message.
pub(crate) struct OpenedGrant {
    /// The grant identifier.
    pub(crate) id: LiveViewGrantId,
    /// Whether this grant is view-only or control.
    pub(crate) mode: LiveViewGrantMode,
    /// Receives the end reason if the grant is revoked, expires, or its Session
    /// ends while this channel is open.
    pub(crate) close_rx: oneshot::Receiver<LiveViewEnd>,
}

/// Outcome of presenting a token on a Live view channel's `open` message.
pub(crate) enum GrantOpenAttempt {
    /// The token did not match any known grant.
    NotAGrant,
    /// The token matched a grant and admitted this channel.
    Admitted(OpenedGrant),
    /// The token matched an openable grant, but the `open` message itself was
    /// malformed; the grant was left untouched (`Issued`) so it is not burned.
    MalformedOpen,
    /// The token matched a grant but was refused (`live_view_grant_invalid`).
    Refused(LiveViewGrantRefusalReason),
    /// The token matched a grant scoped to another Session.
    WrongSession,
}

struct GrantRecord {
    id: LiveViewGrantId,
    session: SessionId,
    run_id: Option<RunId>,
    token: DaemonToken,
    mode: LiveViewGrantMode,
    origins: Vec<String>,
    state: GrantState,
    expires_at: Instant,
    close_tx: Option<oneshot::Sender<LiveViewEnd>>,
    done: Arc<Notify>,
    ended_seq: Option<u64>,
}

#[derive(Default)]
pub(super) struct GrantTable {
    records: BTreeMap<LiveViewGrantId, GrantRecord>,
    ended_counter: u64,
}

impl GrantTable {
    fn find_by_token_mut(&mut self, given: &str) -> Option<&mut GrantRecord> {
        self.records
            .values_mut()
            .find(|record| same_token(given, record.token.expose()))
    }

    fn active_count(&self) -> usize {
        self.records
            .values()
            .filter(|record| !matches!(record.state, GrantState::Ended(_)))
            .count()
    }

    /// Seeds a single `Issued` grant into an isolated table for fuzzing the
    /// production `open` path without spawning tasks.
    pub(super) fn seed_fuzz_grant(
        &mut self,
        token: &str,
        session: SessionId,
        origin: String,
        now: Instant,
    ) {
        let id = LiveViewGrantId("lvg_fuzz".to_owned());
        self.records.insert(
            id.clone(),
            GrantRecord {
                id,
                session,
                run_id: None,
                token: DaemonToken::new(token.to_owned()),
                mode: LiveViewGrantMode::View,
                origins: vec![origin],
                state: GrantState::Issued,
                expires_at: crate::waits::saturating_deadline(now, Duration::from_secs(3600)),
                close_tx: None,
                done: Arc::new(Notify::new()),
                ended_seq: None,
            },
        );
    }

    /// Evaluates a grant `open` attempt synchronously against the table.
    ///
    /// When `open_valid` is `false`, a valid grant that would otherwise admit
    /// the channel returns [`GrantOpenAttempt::MalformedOpen`] without mutating
    /// grant state or emitting Audit entries.
    pub(super) fn try_open(
        &mut self,
        token: &str,
        session: &SessionId,
        origin: Option<&str>,
        now: Instant,
        open_valid: bool,
    ) -> (GrantOpenAttempt, Vec<GrantAuditTask>) {
        let mut audit_tasks: Vec<GrantAuditTask> = Vec::new();
        let Some(record) = self.find_by_token_mut(token) else {
            return (GrantOpenAttempt::NotAGrant, audit_tasks);
        };
        if record.session != *session {
            return (GrantOpenAttempt::WrongSession, audit_tasks);
        }
        let grant_id = record.id.clone();
        let run_id = record.run_id.clone();
        let session_id = record.session.0.clone();
        let mode = record.mode;

        // Lazy expiry check before opening in case the timer task hasn't run
        // yet after `Clock::advance`.
        if record.state == GrantState::Issued && now >= record.expires_at {
            let expired = grant::transition(record.state, GrantEvent::Expire);
            record.state = expired.state;
            record.done.notify_one();
            for effect in expired.effects {
                if let GrantEffect::AuditEnded(reason) = effect {
                    audit_tasks.push((
                        Origin {
                            actor: Actor::Engine,
                            surface: None,
                            layer: None,
                            run_id: run_id.clone(),
                        },
                        &LIVE_VIEW_GRANT_REVOKED,
                        json!({
                            "grant_id": grant_id.0,
                            "session_id": session_id,
                            "reason": reason.as_str(),
                        }),
                    ));
                }
            }
            self.mark_ended(&grant_id);
            return (
                GrantOpenAttempt::Refused(LiveViewGrantRefusalReason::Expired),
                audit_tasks,
            );
        }

        let event = if origin_matches(&record.origins, origin) {
            GrantEvent::Open
        } else {
            GrantEvent::OpenBadOrigin
        };
        let outcome = grant::transition(record.state, event);
        if let Some(reason) = outcome.refusal {
            return (GrantOpenAttempt::Refused(reason), audit_tasks);
        }
        if !open_valid {
            return (GrantOpenAttempt::MalformedOpen, audit_tasks);
        }

        record.state = outcome.state;
        let mut opened = None;
        for effect in outcome.effects {
            match effect {
                GrantEffect::AdmitChannel => {
                    let (close_tx, close_rx) = oneshot::channel();
                    record.close_tx = Some(close_tx);
                    opened = Some(OpenedGrant {
                        id: grant_id.clone(),
                        mode,
                        close_rx,
                    });
                }
                GrantEffect::AuditOpened => {
                    audit_tasks.push((
                        Origin {
                            actor: Actor::Person {
                                name: grant_principal(&grant_id),
                            },
                            surface: None,
                            layer: None,
                            run_id: run_id.clone(),
                        },
                        &LIVE_VIEW_GRANT_OPENED,
                        json!({
                            "grant_id": grant_id.0,
                            "session_id": session_id,
                            "mode": grant_mode_str(mode),
                            "origin": origin,
                        }),
                    ));
                }
                GrantEffect::CloseChannel(_) | GrantEffect::AuditEnded(_) => {}
            }
        }
        let attempt = opened.map_or(
            GrantOpenAttempt::Refused(LiveViewGrantRefusalReason::Used),
            GrantOpenAttempt::Admitted,
        );
        (attempt, audit_tasks)
    }

    fn mark_ended(&mut self, id: &LiveViewGrantId) {
        self.ended_counter += 1;
        let seq = self.ended_counter;
        if let Some(record) = self.records.get_mut(id) {
            record.ended_seq = Some(seq);
        }
        let ended_count = self
            .records
            .values()
            .filter(|r| matches!(r.state, GrantState::Ended(_)))
            .count();
        if ended_count > MAX_ENDED_GRANTS
            && let Some(oldest_id) = self
                .records
                .iter()
                .filter_map(|(k, v)| v.ended_seq.map(|s| (s, k.clone())))
                .min_by_key(|(s, _)| *s)
                .map(|(_, k)| k)
        {
            self.records.remove(&oldest_id);
        }
    }
}

/// Factory producing a Daemon idle-stop hold guard kept for the lifetime of an
/// active Live view grant (`Issued` or `Open`, ADR 0031).
pub(crate) type IdleHoldFactory = Arc<dyn Fn() -> Box<dyn Send + Sync> + Send + Sync>;

/// Grants store owned by [`super::LiveView`].
#[derive(Clone)]
pub(crate) struct Grants {
    table: Arc<Mutex<GrantTable>>,
    owner: TaskStarter,
    clock: Clock,
    audit: Arc<OnceLock<AuditLog>>,
    idle_hold: Arc<OnceLock<IdleHoldFactory>>,
}

impl Grants {
    pub(crate) fn new(
        owner: TaskStarter,
        state_owner: StateOwner,
        clock: Clock,
        audit: Arc<OnceLock<AuditLog>>,
    ) -> Self {
        let table = Arc::new(Mutex::owned(GrantTable::default(), state_owner));
        Self {
            table,
            owner,
            clock,
            audit,
            idle_hold: Arc::new(OnceLock::new()),
        }
    }

    /// Registers a factory that holds the Daemon alive while any grant is
    /// active (`Issued` or `Open`), so an auto-started Daemon never idle-stops
    /// before a grant is opened or while its channel runs (ADR 0031).
    pub(crate) fn set_idle_hold(&self, factory: IdleHoldFactory) {
        let _ = self.idle_hold.set(factory);
    }

    /// Whether any grant known to this Daemon admits `origin` on the Live view
    /// channel WebSocket handshake (ADR 0149).
    pub(crate) fn admits_handshake_origin(&self, origin: Option<&str>) -> bool {
        let table = self.table.lock();
        table
            .records
            .values()
            .any(|record| origin_matches(&record.origins, origin))
    }

    /// Issues a new short-lived single-use grant for `session`, spawns its
    /// expiry and Session-end watcher task, and audits issuance (without the
    /// token).
    #[expect(
        clippy::too_many_arguments,
        reason = "internal grant issuance aggregates validated RPC inputs and session watch handle"
    )]
    pub(crate) async fn issue(
        &self,
        session: SessionId,
        run_id: Option<RunId>,
        tabs: watch::Receiver<Vec<PageId>>,
        mode: LiveViewGrantMode,
        ttl: Duration,
        origins: Vec<String>,
        url: String,
        actor: Origin,
    ) -> Result<LiveViewGrant, CallError> {
        let id_hex = new_token().map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("OS random generator unavailable for grant ID: {error}"),
            )
        })?;
        let token_hex = new_token().map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("OS random generator unavailable for grant token: {error}"),
            )
        })?;
        let id = LiveViewGrantId(format!("lvg_{}", &id_hex[..16]));
        let token = DaemonToken::new(token_hex);
        let (expires_instant, expires_system, expires_ts) = compute_grant_expiry(self.clock, ttl)?;
        let done = Arc::new(Notify::new());

        let record = GrantRecord {
            id: id.clone(),
            session: session.clone(),
            run_id: run_id.clone(),
            token: token.clone(),
            mode,
            origins: origins.clone(),
            state: GrantState::Issued,
            expires_at: expires_instant,
            close_tx: None,
            done: Arc::clone(&done),
            ended_seq: None,
        };
        {
            let mut table = self.table.lock();
            if table.active_count() >= MAX_ACTIVE_GRANTS {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidRequest,
                    format!(
                        "this Daemon already has {MAX_ACTIVE_GRANTS} active Live view grants: revoke or wait for an existing grant to expire before issuing another"
                    ),
                ));
            }
            table.records.insert(id.clone(), record);
        }

        // Spawn watcher task for TTL expiry and Session end (zero polling).
        let grants = self.clone();
        let watch_id = id.clone();
        let stopping = self.owner.child_token();
        let idle_hold = self.idle_hold.get().map(|make| make());
        self.owner.spawn(async move {
            let _idle_hold = idle_hold;
            let clock = grants.clock;
            tokio::select! {
                biased;
                () = stopping.cancelled() => {}
                () = done.notified() => {}
                () = clock.sleep_until(expires_instant) => {
                    grants.apply_event(&watch_id, GrantEvent::Expire, Origin {
                        actor: Actor::Engine,
                        surface: None,
                        layer: None,
                        run_id: run_id.clone(),
                    }).await;
                }
                () = wait_session_closed(tabs) => {
                    grants.apply_event(&watch_id, GrantEvent::SessionEnded, Origin {
                        actor: Actor::Engine,
                        surface: None,
                        layer: None,
                        run_id,
                    }).await;
                }
            }
        });

        let ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
        self.record_audit(
            &actor,
            &LIVE_VIEW_GRANT_ISSUED,
            json!({
                "grant_id": id.0,
                "session_id": session.0,
                "mode": grant_mode_str(mode),
                "ttl_ms": ttl_ms,
                "origins": origins,
                "expires_at": expires_ts.to_string(),
            }),
        )
        .await;

        Ok(LiveViewGrant {
            id,
            session_id: session,
            token,
            url,
            expires_at: expires_system,
        })
    }

    /// Evaluates a Live view channel's `open` attempt synchronously against
    /// the grant table and returns any Audit entries to record afterward.
    pub(super) fn try_open_sync(
        &self,
        token: &str,
        session: &SessionId,
        origin: Option<&str>,
        open_valid: bool,
    ) -> (GrantOpenAttempt, Vec<GrantAuditTask>) {
        let now = self.clock.now();
        let mut table = self.table.lock();
        table.try_open(token, session, origin, now, open_valid)
    }

    /// Records deferred Audit entries returned by [`Self::try_open_sync`].
    pub(super) async fn record_audits(&self, tasks: Vec<GrantAuditTask>) {
        for (actor, kind, details) in tasks {
            self.record_audit(&actor, kind, details).await;
        }
    }

    /// Marks an open grant as closed (`Open -> Ended(Used)`) when its channel
    /// disconnects normally.
    pub(crate) async fn close(&self, grant_id: &LiveViewGrantId) {
        let run_id = {
            let table = self.table.lock();
            table.records.get(grant_id).and_then(|r| r.run_id.clone())
        };
        self.apply_event(
            grant_id,
            GrantEvent::Close,
            Origin {
                actor: Actor::Person {
                    name: grant_principal(grant_id),
                },
                surface: None,
                layer: None,
                run_id,
            },
        )
        .await;
    }

    /// Revokes `grant_id` on `session`, closing any open channel immediately.
    /// Returns `true` if an active grant was revoked, `false` if already ended
    /// or not found.
    pub(crate) async fn revoke(
        &self,
        session: &SessionId,
        grant_id: &LiveViewGrantId,
        actor: Origin,
    ) -> bool {
        let matches_session = {
            let table = self.table.lock();
            table
                .records
                .get(grant_id)
                .is_some_and(|r| r.session == *session)
        };
        if !matches_session {
            return false;
        }
        self.apply_event(grant_id, GrantEvent::Revoke, actor).await
    }

    /// Applies a lifecycle event (`Close`, `Revoke`, `SessionEnded`, `Expire`)
    /// to `grant_id`, returning `true` when state changed to `Ended(_)`.
    async fn apply_event(
        &self,
        grant_id: &LiveViewGrantId,
        event: GrantEvent,
        mut actor: Origin,
    ) -> bool {
        let mut audit_entry: Option<(Origin, Value)> = None;
        let transitioned = {
            let mut table = self.table.lock();
            let Some(record) = table.records.get_mut(grant_id) else {
                return false;
            };
            let prev = record.state;
            let outcome = grant::transition(record.state, event);
            record.state = outcome.state;
            let changed = prev != outcome.state;
            let session_id = record.session.0.clone();
            if actor.run_id.is_none() {
                actor.run_id.clone_from(&record.run_id);
            }
            for effect in outcome.effects {
                match effect {
                    GrantEffect::CloseChannel(end_reason) => {
                        if let Some(tx) = record.close_tx.take() {
                            let _ = tx.send(end_reason);
                        }
                    }
                    GrantEffect::AuditEnded(reason) => {
                        audit_entry = Some((
                            actor.clone(),
                            json!({
                                "grant_id": grant_id.0,
                                "session_id": session_id,
                                "reason": reason.as_str(),
                            }),
                        ));
                    }
                    GrantEffect::AdmitChannel | GrantEffect::AuditOpened => {}
                }
            }
            if matches!(outcome.state, GrantState::Ended(_)) {
                record.close_tx = None;
                record.done.notify_one();
                table.mark_ended(grant_id);
            }
            changed
        };

        if let Some((origin, details)) = audit_entry {
            self.record_audit(&origin, &LIVE_VIEW_GRANT_REVOKED, details)
                .await;
        }
        transitioned
    }

    async fn record_audit(&self, origin: &Origin, kind: &'static SharedTypeValue, details: Value) {
        let Some(audit) = self.audit.get() else {
            return;
        };
        let now = self.clock.timestamp();
        if let Err(error) = audit.record(origin, kind, details, now).await {
            tracing::warn!(%error, kind = kind.name, "could not record Live view grant entry in Audit log");
        }
    }
}

/// The principal string used for a Live view grant holder in control lock
/// messages, consent recording, and Audit entries.
pub(crate) fn grant_principal(id: &LiveViewGrantId) -> String {
    format!("grant:{}", id.0)
}

const fn grant_mode_str(mode: LiveViewGrantMode) -> &'static str {
    match mode {
        LiveViewGrantMode::View => "view",
        LiveViewGrantMode::Control => "control",
    }
}

async fn wait_session_closed(mut tabs: watch::Receiver<Vec<PageId>>) {
    while tabs.changed().await.is_ok() {}
}

/// Computes the monotonic deadline, wall-clock expiry, and ISO timestamp for a
/// Live view grant, refusing durations that overflow `SystemTime` or `Timestamp`.
fn compute_grant_expiry(
    clock: Clock,
    ttl: Duration,
) -> Result<(Instant, SystemTime, Timestamp), CallError> {
    let expires_instant = crate::waits::saturating_deadline(clock.now(), ttl);
    let now_system = SystemTime::from(clock.timestamp());
    let Some(expires_system) = now_system.checked_add(ttl) else {
        return Err(CallError::new(
            &SETTING_INVALID,
            "Live view grant `ttl` overflows representable system time",
            &SettingInvalidDetails {
                key: GRANT_MAX_TTL.name.to_owned(),
                layer: None,
                reason: "requested ttl overflows representable system time".to_owned(),
                limit: None,
                fix: Some("request a shorter `ttl`".to_owned()),
            },
        ));
    };
    let Ok(expires_ts) = Timestamp::try_from(expires_system) else {
        return Err(CallError::new(
            &SETTING_INVALID,
            "Live view grant `ttl` exceeds the representable timestamp range",
            &SettingInvalidDetails {
                key: GRANT_MAX_TTL.name.to_owned(),
                layer: None,
                reason: "requested ttl exceeds the representable timestamp range".to_owned(),
                limit: None,
                fix: Some("request a shorter `ttl`".to_owned()),
            },
        ));
    };
    Ok((expires_instant, expires_system, expires_ts))
}
