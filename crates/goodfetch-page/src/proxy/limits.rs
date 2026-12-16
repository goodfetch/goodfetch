//! A proxy's limits (ADRs 0053, 0086 and 0088; spec #577): what one proxy
//! endpoint and credential admits, shared by every run of the user that
//! shares Politeness, since a vendor's plan limits the whole account. A
//! navigation through a Session's proxy takes a Permit under the proxy's
//! key, a program's own navigation included, and gives it back once its
//! hop ended. A run admits one while the count in flight there, across
//! every sharing run, is below its own `politeness.proxy.concurrency` and
//! below the ceiling the proxy's own refusals taught, and once a second
//! divided by its own `politeness.proxy.rate` passed since the last start
//! there by any sharing run.
//!
//! A refusal of the proxy itself (its own 429 or 502, or a tunnel it
//! refused) halves the key's ceiling, from the count in flight with it, or
//! from the ceiling when that is lower; the ceiling grows back by one with
//! each request that ends well at the ceiling, while it binds, after a
//! quiet [`RECOVERY`] since it last changed. A site's answer, a 429
//! included, never changes it. Each rule is a pure function of the wall
//! time it is given (ADR 0059).
//!
//! **Withheld unsent vs. sent requests (ADR 0053, #4904):** a proxied hop's
//! Permit is mandatory. If the required Politeness file or store cannot open
//! or fails to grant a Permit, the hop is **withheld unsent** with
//! `run_state_unavailable` (zero bytes leave through the proxy or a direct
//! fallback, and neither the site's backoff nor the proxy's learned ceiling
//! changes). Only a hop that was actually **sent** through the proxy can
//! produce a proxy failure (`proxy_unavailable` / `proxy_auth_failed`) or
//! lower the proxy's ceiling on a proxy capacity refusal (`429`/`502`/refused
//! tunnel). Within the Politeness store's bounded degraded window
//! (`politeness.degraded_max`), degraded admission still grants Permits as
//! contracted.
//!
//! The per-proxy state lives in the `proxy_limits` table the page crate
//! adds to the per-user Politeness file; the engine's own tables hold the
//! Permits and their waiters.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::FutureExt as _;
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::politeness::{
    Ending, Hold, Holder, Permit, PermitRule, Politeness, PolitenessError, PolitenessTables,
    SharedRule, Step, Taken, Verdict, milliseconds, moment,
};
use goodfetch_engine::run::{limit_reached, state_unavailable};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::Resolved;
use goodfetch_protocol::connection::{
    CALL_CANCELLED, CallCancelledDetails, CancelledBy, ClosedValue,
};
use goodfetch_protocol::page::proxy::ProxyServer;
use goodfetch_protocol::politeness::{POLITENESS_PROXY_CONCURRENCY, POLITENESS_PROXY_RATE};
use goodfetch_protocol::run::StopReason;
use rusqlite::{Connection, OptionalExtension as _};
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

/// The table the rule keeps each proxy key's shared state in.
pub(crate) const TABLES: PolitenessTables = PolitenessTables {
    name: "goodfetch-page",
    statements: &["CREATE TABLE IF NOT EXISTS proxy_limits (
            key TEXT NOT NULL PRIMARY KEY,
            ceiling INTEGER,
            ceiling_changed_at INTEGER,
            last_start INTEGER
        ) STRICT"],
    prepared: &[READ_LIMITS, WRITE_LIMITS],
};

// The statements the rule runs on the Politeness file, prepared when it opens.
const READ_LIMITS: &str =
    "SELECT ceiling, ceiling_changed_at, last_start FROM proxy_limits WHERE key = ?1";
const WRITE_LIMITS: &str = "INSERT INTO proxy_limits (key, ceiling, ceiling_changed_at, last_start)
    VALUES (?1, ?2, ?3, ?4)
    ON CONFLICT (key) DO UPDATE SET ceiling = ?2, ceiling_changed_at = ?3, last_start = ?4";

/// One proxy key's shared state, as plain values the Politeness file
/// loads and saves whole.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Limits {
    /// The most requests in flight the proxy's refusals left it.
    ceiling: Option<u64>,
    /// When the ceiling last changed, in milliseconds.
    ceiling_changed_at: Option<i64>,
    /// The last request start by any sharing run, in milliseconds.
    last_start: Option<i64>,
}

impl Limits {
    fn read(connection: &Connection, key: &str) -> rusqlite::Result<Self> {
        Ok(connection
            .prepare_cached(READ_LIMITS)?
            .query_row([key], |row| {
                Ok(Self {
                    ceiling: row
                        .get::<_, Option<i64>>(0)?
                        .and_then(|ceiling| u64::try_from(ceiling).ok()),
                    ceiling_changed_at: row.get(1)?,
                    last_start: row.get(2)?,
                })
            })
            .optional()?
            .unwrap_or_default())
    }

    fn write(&self, connection: &Connection, key: &str) -> rusqlite::Result<()> {
        connection.prepare_cached(WRITE_LIMITS)?.execute((
            key,
            self.ceiling
                .map(|ceiling| i64::try_from(ceiling).unwrap_or(i64::MAX)),
            self.ceiling_changed_at,
            self.last_start,
        ))?;
        Ok(())
    }
}

/// Proxy and cloud-browser limits always read and write a key's whole state.
/// Each supplies its own SQL and store field. The engine owns `KeyState`,
/// so Rust requires a separate implementation for each local type.
macro_rules! whole_key_state {
    ($state:ty, $part:literal) => {
        impl $state {
            // MemoryTables indexes by type, so the two maps stay separate.
            fn kept<'a>(
                tables: &'a goodfetch_engine::politeness::MemoryTables,
                key: &str,
            ) -> Option<&'a Self> {
                tables
                    .get::<std::collections::HashMap<String, Self>>()?
                    .get(key)
            }
        }

        impl goodfetch_engine::politeness::KeyState for $state {
            type Key = str;
            type Reads = ();
            type Writes = ();

            fn load(
                connection: &rusqlite::Connection,
                key: &str,
                (): (),
            ) -> rusqlite::Result<Self> {
                Self::read(connection, key)
            }

            fn save(
                &self,
                connection: &rusqlite::Connection,
                key: &str,
                (): &(),
            ) -> rusqlite::Result<()> {
                self.write(connection, key)
            }

            fn load_from(
                tables: &goodfetch_engine::politeness::MemoryTables,
                key: &str,
                (): (),
            ) -> Self {
                Self::kept(tables, key).copied().unwrap_or_default()
            }

            fn save_to(
                &self,
                tables: &mut goodfetch_engine::politeness::MemoryTables,
                key: &str,
                (): &(),
            ) {
                tables
                    .get_mut::<std::collections::HashMap<String, Self>>()
                    .insert(key.to_owned(), *self);
            }

            /// A Delegation holds the state in memory until it returns or is
            /// recalled, then writes it back to the Politeness file (ADR 0142).
            const DELEGATES: bool = true;

            fn delegated_under(key: &str) -> Option<&str> {
                Some(key)
            }

            fn delegate(
                connection: &rusqlite::Connection,
                key: &str,
                tables: &mut goodfetch_engine::politeness::MemoryTables,
            ) -> rusqlite::Result<()> {
                Self::load(connection, key, ())?.save_to(tables, key, &());
                Ok(())
            }

            fn write_back(
                tables: &goodfetch_engine::politeness::MemoryTables,
                key: &str,
                connection: &rusqlite::Connection,
            ) -> rusqlite::Result<()> {
                if let Some(state) = Self::kept(tables, key) {
                    state.save(connection, key, &())?;
                }
                Ok(())
            }

            fn forget(tables: &mut goodfetch_engine::politeness::MemoryTables, key: &str) {
                tables
                    .get_mut::<std::collections::HashMap<String, Self>>()
                    .remove(key);
            }

            const STORE_PART: Option<&'static str> = Some($part);

            fn store_key(key: &str) -> Option<&str> {
                Some(key)
            }

            fn encode_store(&self) -> Option<Vec<u8>> {
                serde_json::to_vec(self).ok()
            }

            fn load_store(bytes: Option<&[u8]>, (): ()) -> Option<Self> {
                let decoded = bytes.and_then(|raw| serde_json::from_slice(raw).ok());
                Some(decoded.unwrap_or_default())
            }

            fn encode_store_from(
                tables: &goodfetch_engine::politeness::MemoryTables,
                key: &str,
            ) -> Option<Vec<u8>> {
                Self::kept(tables, key)?.encode_store()
            }

            fn decode_store_into(
                tables: &mut goodfetch_engine::politeness::MemoryTables,
                key: &str,
                bytes: &[u8],
            ) {
                if let Ok(state) = serde_json::from_slice::<Self>(bytes) {
                    state.save_to(tables, key, &());
                }
            }
        }
    };
}
pub(crate) use whole_key_state;

whole_key_state!(Limits, "proxy_limits");

/// A run's rule for its Sessions' proxies, under its own settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProxyRule {
    /// `politeness.proxy.concurrency`.
    concurrency: Option<u64>,
    /// The least time between two starts, from `politeness.proxy.rate`.
    interval: Option<Duration>,
    /// Quiet recovery window before raising a 429 ceiling (`Waits::politeness_recovery`).
    recovery: Duration,
}

impl ProxyRule {
    /// The rule `settings` give a Session's proxy.
    ///
    /// # Errors
    ///
    /// Why `politeness.proxy.concurrency` is refused: `0` admits no
    /// request, so every navigation through the proxy would wait forever.
    pub(crate) fn of(settings: &Resolved) -> Result<Self, String> {
        let concurrency = settings.get(&POLITENESS_PROXY_CONCURRENCY);
        if concurrency == Some(0) {
            return Err(
                "it is 0, which admits no request through the proxy: it is at least 1, or unset for no cap"
                    .to_owned(),
            );
        }
        Ok(Self {
            concurrency,
            interval: settings
                .get::<Option<u64>>(&POLITENESS_PROXY_RATE)
                .filter(|rate| *rate > 0)
                .map(|rate| Duration::from_secs(1) / u32::try_from(rate).unwrap_or(u32::MAX)),
            recovery: settings.waits().politeness_recovery,
        })
    }
}

fn duration_milliseconds(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// The ceiling one proxy or provider key learned and when it last changed,
/// borrowed from the rule's own state, so each rule keeps its own table.
pub(crate) struct AdaptiveCeiling<'a> {
    ceiling: &'a mut Option<u64>,
    changed_at: &'a mut Option<i64>,
}

impl<'a> AdaptiveCeiling<'a> {
    pub(crate) fn new(ceiling: &'a mut Option<u64>, changed_at: &'a mut Option<i64>) -> Self {
        Self {
            ceiling,
            changed_at,
        }
    }

    /// Halves the ceiling, to no less than one: the key refused this many at
    /// once, `in_flight` and the ending one, whatever the ceiling allowed.
    pub(crate) fn refused(self, in_flight: u64, now: SystemTime) {
        let tried = in_flight.saturating_add(1);
        let base = self.ceiling.map_or(tried, |ceiling| ceiling.min(tried));
        *self.ceiling = Some((base / 2).max(1));
        *self.changed_at = Some(milliseconds(now));
    }

    /// Raises the ceiling by one when it last changed `recovery` ago or more.
    /// Only one that ended well at the ceiling shows the key takes as many:
    /// one below it teaches nothing.
    pub(crate) fn completed(self, in_flight: u64, now: SystemTime, recovery: Duration) {
        let now = milliseconds(now);
        if let (Some(ceiling), Some(changed_at)) = (*self.ceiling, *self.changed_at)
            && in_flight.saturating_add(1) >= ceiling
            && now >= changed_at.saturating_add(duration_milliseconds(recovery))
        {
            *self.ceiling = Some(ceiling.saturating_add(1));
            *self.changed_at = Some(now);
        }
    }
}

impl PermitRule for ProxyRule {
    type State = Limits;

    fn concurrency(&self) -> Option<u64> {
        self.concurrency
    }

    fn effective_cap(&self, limits: &Limits) -> Option<u64> {
        match (self.concurrency, limits.ceiling) {
            (Some(own), Some(ceiling)) => Some(own.min(ceiling)),
            (own, ceiling) => own.or(ceiling),
        }
    }

    fn store_pace(&self) -> Option<(Duration, u32)> {
        self.interval.map(|interval| (interval, 0))
    }

    fn store_admit(&self, limits: &Limits, in_flight: u64, _now: SystemTime) -> Verdict {
        if self
            .effective_cap(limits)
            .is_some_and(|cap| in_flight >= cap)
        {
            Verdict::Busy
        } else {
            Verdict::Go
        }
    }

    fn reads(&self, _: Step) {}

    fn admit(&self, limits: &Limits, in_flight: u64, now: SystemTime) -> Verdict {
        if let (Some(interval), Some(last_start)) = (self.interval, limits.last_start) {
            let next = last_start.saturating_add(duration_milliseconds(interval));
            if next > milliseconds(now) {
                return Verdict::Until(moment(next), Hold::Delay);
            }
        }
        self.store_admit(limits, in_flight, now)
    }

    fn started(&self, limits: &mut Limits, now: SystemTime) {
        limits.last_start = Some(milliseconds(now));
    }

    fn ended(
        &self,
        limits: &mut Limits,
        in_flight: u64,
        ending: Ending,
        now: SystemTime,
    ) -> (Option<SystemTime>, ()) {
        let ceiling = AdaptiveCeiling::new(&mut limits.ceiling, &mut limits.ceiling_changed_at);
        match ending {
            Ending::TooManyRequests(_) => ceiling.refused(in_flight, now),
            // The proxy carried a response that asks its site's key to wait.
            Ending::Done | Ending::BackOff(_) | Ending::Until(_) => {
                ceiling.completed(in_flight, now, self.recovery);
            }
        }
        (None, ())
    }
}

/// The account a proxy's Permits count under, since a vendor's plan caps
/// the whole account (ADR 0088), so two accounts with one vendor are two
/// keys and every Session of one account shares one.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Account<'a> {
    /// A proxy the Session names, or a `list` server: its endpoint and the
    /// credential it is used with.
    Proxy {
        server: &'a ProxyServer,
        username: Option<&'a str>,
    },
    /// A hosted Proxy provider's: the provider and the account's own
    /// username as configuration names it, never the sticky username each
    /// Session builds on it (the deep review's 599-4 and D18).
    Provider {
        name: &'a str,
        username: Option<&'a str>,
    },
}

/// The key `account`'s Permits count under.
fn key(account: Account<'_>) -> String {
    match account {
        Account::Proxy { server, username } => {
            format!("proxy {server} {}", username.unwrap_or_default())
        }
        Account::Provider { name, username } => {
            format!("provider {name} {}", username.unwrap_or_default())
        }
    }
}

/// A Session's proxy's limits: the Politeness its Run shares, under the
/// proxy's key and the Run's rule.
pub(crate) struct ProxyLimits {
    /// Its Run's identity, whose owner, its Session's, gives a Permit back
    /// on a task of its own and ends a wait when it stops (ADR 0146).
    run: RunIdentity,
    /// Cancelled with that owner, which ends a wait for a Permit.
    ending: CancellationToken,
    politeness: Politeness,
    holder: Holder,
    key: String,
    rule: SharedRule,
    reclaim_check: Duration,
}

impl std::fmt::Debug for ProxyLimits {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProxyLimits")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// Why a Session proxy's mandatory Politeness limits failed to open.
#[derive(Debug)]
pub(crate) enum ProxyLimitsOpenError {
    /// `politeness.proxy.concurrency` was invalid (for example `0`).
    InvalidRule(String),
    /// The Run's Politeness file or store could not be opened.
    Politeness(PolitenessError),
}

/// Outcome of asking Politeness for one Permit under a key.
#[derive(Debug)]
pub(crate) enum TakenPermit {
    /// A Permit was granted and must be held for the hop.
    Granted(Permit),
    /// The caller's cancellation token fired before a Permit was granted.
    Cancelled,
    /// Politeness explicitly refused admission until the given instant.
    Refused(SystemTime),
    /// The local Politeness file or store failed while taking a Permit.
    Unavailable(PolitenessError),
}

/// What a proxy Permit wait raises when `run` or its Session stops under it:
/// the Limit the Run reached (ADR 0041), `call_cancelled` closing the Run
/// when the Run itself is stopping, or `call_cancelled` closing the Session
/// when only the Session ended while the Run stays alive (ADR 0113).
pub(crate) fn proxy_wait_stopped(run: &RunIdentity) -> CallError {
    match run.stopping().now_or_never() {
        Some(StopReason::Limit(reached)) => limit_reached(&reached),
        Some(StopReason::Abort { by, person }) => CallError::new(
            &CALL_CANCELLED,
            "the page's Run was stopped while the call was in flight",
            &CallCancelledDetails {
                by: by.into(),
                closed: Some(ClosedValue::Run),
                person,
            },
        ),
        Some(_) => CallError::new(
            &CALL_CANCELLED,
            "the page's Run was stopped while the call was in flight",
            &CallCancelledDetails {
                by: CancelledBy::Program,
                closed: Some(ClosedValue::Run),
                person: None,
            },
        ),
        None => CallError::new(
            &CALL_CANCELLED,
            "the page's Session was closed while the call was in flight",
            &CallCancelledDetails {
                by: CancelledBy::Program,
                closed: Some(ClosedValue::Session),
                person: None,
            },
        ),
    }
}

/// `run_state_unavailable` when a mandatory proxy Permit cannot be established:
/// the hop is withheld unsent (zero bytes sent to proxy or origin, never
/// recorded as a site refusal or a proxy capacity response).
pub(crate) fn proxy_permit_unavailable(
    run: &RunIdentity,
    phase: &str,
    error: &dyn std::fmt::Display,
) -> CallError {
    state_unavailable(
        run.id().clone(),
        run.folder(),
        &format!("mandatory proxy Politeness {phase}; hop withheld unsent: {error}"),
    )
}

impl ProxyLimits {
    /// The limits of `account`'s proxy, used by a Session of `run`'s Run
    /// under `settings`.
    ///
    /// # Errors
    ///
    /// [`ProxyLimitsOpenError::InvalidRule`] when `settings` give no valid rule
    /// ([`ProxyRule::of`]), or [`ProxyLimitsOpenError::Politeness`] when the
    /// Run's Politeness file or store cannot be opened.
    pub(crate) async fn open(
        settings: &Resolved,
        run: &super::RunPowers,
        account: Account<'_>,
    ) -> Result<Arc<Self>, ProxyLimitsOpenError> {
        let rule = ProxyRule::of(settings).map_err(ProxyLimitsOpenError::InvalidRule)?;
        let reclaim_check = settings.waits().politeness_reclaim_check;
        let (politeness, holder) = run
            .politeness
            .open(settings)
            .await
            .map_err(ProxyLimitsOpenError::Politeness)?;
        Ok(Arc::new(Self {
            run: run.identity.clone(),
            ending: run.identity.owner().child_token(),
            politeness,
            holder,
            key: key(account),
            rule: SharedRule::new(rule),
            reclaim_check,
        }))
    }

    /// A mandatory Permit for one request through the proxy, once the rule
    /// admits it: a wait for a start's interval sleeps until then, and a wait
    /// for room until the Permit's give back wakes this Run, or the check for a
    /// holder that died.
    ///
    /// # Errors
    ///
    /// - `call_cancelled` (or `limit_reached` if the Run hit a Limit) once its
    ///   Session's or Run's owner is cancelled.
    /// - `run_state_unavailable` ("withheld unsent") when the Politeness file
    ///   or store fails or refuses the take, so the hop never leaves unlimited.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave a Permit taken for no request, which
    /// its Run's end or another engine's reclaim gives back.
    pub(crate) async fn take(self: &Arc<Self>) -> Result<ProxyPermit, CallError> {
        match taken(
            &self.politeness,
            &self.key,
            &self.holder,
            &self.rule,
            &self.run.clock(),
            &self.ending,
            self.reclaim_check,
        )
        .await
        {
            TakenPermit::Granted(permit) => Ok(ProxyPermit {
                permit: Some(permit),
                limits: Arc::clone(self),
            }),
            TakenPermit::Cancelled => Err(proxy_wait_stopped(&self.run)),
            TakenPermit::Refused(until) => {
                tracing::warn!(
                    key = %self.key,
                    ?until,
                    "the Politeness store refused a proxy's take; the hop is withheld unsent"
                );
                Err(proxy_permit_unavailable(
                    &self.run,
                    "Permit was refused",
                    &"admission refused by Politeness",
                ))
            }
            TakenPermit::Unavailable(error) => {
                tracing::warn!(
                    %error,
                    key = %self.key,
                    "the Politeness store failed a proxy's take; the hop is withheld unsent"
                );
                Err(proxy_permit_unavailable(
                    &self.run,
                    "Permit could not be taken",
                    &error,
                ))
            }
        }
    }
}

/// A Permit under `key` for `holder` from `politeness`, once `rule` admits
/// it: a wait for a start's interval sleeps on `clock` until then, and a
/// wait for room until a give back wakes `holder`'s Run, or the check for a
/// holder that died. Returns [`TakenPermit::Cancelled`] once `ending`, the
/// Run's cancellation, comes, so its end never waits on another Run's request;
/// returns [`TakenPermit::Refused`] or [`TakenPermit::Unavailable`] when
/// Politeness refuses or fails the take so callers can fail closed (mandatory
/// proxy Permits) or apply contracted degradation (cloud-browser providers).
///
/// # Cancel safety
///
/// Dropping the future may leave a Permit taken for no request, which its
/// Run's end or another engine's reclaim gives back.
pub(crate) async fn taken(
    politeness: &Politeness,
    key: &str,
    holder: &Holder,
    rule: &SharedRule,
    clock: &Clock,
    ending: &CancellationToken,
    reclaim_check: Duration,
) -> TakenPermit {
    loop {
        if ending.is_cancelled() {
            return TakenPermit::Cancelled;
        }
        let mut wakes = politeness.wakes();
        let wall = clock.wall();
        let take = politeness.take(key, holder, rule.clone(), wall);
        let taken = tokio::select! {
            () = ending.cancelled() => return TakenPermit::Cancelled,
            taken = take => taken,
        };
        match taken {
            Ok(Taken::Granted(permit)) => return TakenPermit::Granted(permit),
            Ok(Taken::Wait(Some((until, _)))) => {
                tokio::select! {
                    () = ending.cancelled() => return TakenPermit::Cancelled,
                    () = clock.sleep(until.duration_since(wall).unwrap_or_default()) => {}
                }
            }
            Ok(Taken::Wait(None)) => {
                let check = clock.sleep(reclaim_check);
                tokio::pin!(check);
                loop {
                    tokio::select! {
                        () = ending.cancelled() => return TakenPermit::Cancelled,
                        () = &mut check => break,
                        wake = wakes.recv() => match wake {
                            Ok(wake) if wake.run_id == holder.run_id && wake.key == key => break,
                            Ok(_) => {}
                            Err(RecvError::Lagged(_)) => break,
                            Err(RecvError::Closed) => {
                                tokio::select! {
                                    () = ending.cancelled() => return TakenPermit::Cancelled,
                                    () = &mut check => break,
                                }
                            }
                        },
                    }
                }
            }
            Ok(Taken::Refused(until)) => return TakenPermit::Refused(until),
            Err(error) => return TakenPermit::Unavailable(error),
        }
    }
}

/// One request's Permit through a Session's proxy, given back when dropped
/// as a request that ended well, or by [`ProxyPermit::refused`].
#[must_use = "a proxy's Permit is given back when dropped"]
pub(crate) struct ProxyPermit {
    permit: Option<Permit>,
    limits: Arc<ProxyLimits>,
}

impl std::fmt::Debug for ProxyPermit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProxyPermit")
            .field("key", &self.limits.key)
            .finish_non_exhaustive()
    }
}

impl ProxyPermit {
    /// Gives the Permit back now for a request the proxy itself refused,
    /// lowering the key's ceiling before the request's call answers.
    pub(crate) async fn refused(mut self) {
        if let Some(permit) = self.permit.take() {
            give_back(&self.limits, permit, Ending::TooManyRequests(None)).await;
        }
    }
}

impl Drop for ProxyPermit {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            let limits = Arc::clone(&self.limits);
            self.limits.run.spawn(async move {
                give_back(&limits, permit, Ending::Done).await;
            });
        }
    }
}

async fn give_back(limits: &ProxyLimits, permit: Permit, ending: Ending) {
    let rule = limits.rule.clone();
    let wall = limits.run.clock().wall();
    if let Err(error) = limits
        .politeness
        .give_back(permit, rule, ending, wall)
        .await
    {
        tracing::warn!(%error, key = %limits.key, "a proxy's Permit was not given back; its Run's end or another engine's reclaim frees it");
    }
}

#[cfg(test)]
mod tests;
