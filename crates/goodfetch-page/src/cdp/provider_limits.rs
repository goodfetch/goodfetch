//! Cloud-browser provider limits (ADRs 0040, 0053, 0088; spec #577, #743):
//! the ceiling learned per provider from HTTP 429 refusals, shared across
//! every run of the user through Politeness (`politeness.sharing`), so a
//! second Run waits for room rather than turning plan refusals into failed
//! calls.
//!
//! State lives in `cdp_provider_limits` inside the per-user Politeness file;
//! the engine's own tables hold active Permits and waiters.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::politeness::{
    Ending, Holder, KeyState, MemoryTables, Permit, PermitRule, Politeness, PolitenessTables,
    SharedRule, Step, Verdict, milliseconds,
};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::waits::Waits;
use rusqlite::{Connection, OptionalExtension as _};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

use crate::browser_run::BrowserRun;
pub(crate) use crate::proxy::take_politeness_permit as taken;

/// The table the rule keeps each cloud-browser provider key's shared state in.
pub(crate) const TABLES: PolitenessTables = PolitenessTables {
    name: "goodfetch-page-cdp-providers",
    statements: &["CREATE TABLE IF NOT EXISTS cdp_provider_limits (
            key TEXT NOT NULL PRIMARY KEY,
            ceiling INTEGER,
            ceiling_changed_at INTEGER
        ) STRICT"],
    prepared: &[READ_LIMITS, WRITE_LIMITS],
};

const READ_LIMITS: &str =
    "SELECT ceiling, ceiling_changed_at FROM cdp_provider_limits WHERE key = ?1";
const WRITE_LIMITS: &str = "INSERT INTO cdp_provider_limits (key, ceiling, ceiling_changed_at)
    VALUES (?1, ?2, ?3)
    ON CONFLICT (key) DO UPDATE SET ceiling = ?2, ceiling_changed_at = ?3";

/// One cloud-browser provider key's shared ceiling state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ProviderState {
    /// The highest concurrent Sessions the provider's refusals left it.
    ceiling: Option<u64>,
    /// When the ceiling last changed, in milliseconds.
    ceiling_changed_at: Option<i64>,
}

impl ProviderState {
    fn read(connection: &Connection, key: &str) -> rusqlite::Result<Self> {
        Ok(connection
            .prepare_cached(READ_LIMITS)?
            .query_row([key], |row| {
                Ok(Self {
                    ceiling: row
                        .get::<_, Option<i64>>(0)?
                        .and_then(|ceiling| u64::try_from(ceiling).ok()),
                    ceiling_changed_at: row.get(1)?,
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
        ))?;
        Ok(())
    }
}

/// The provider keys' states a Run's own Politeness keeps in memory, by key.
#[derive(Default)]
struct Providers(HashMap<String, ProviderState>);

impl KeyState for ProviderState {
    type Key = str;
    type Reads = ();
    type Writes = ();

    fn load(connection: &Connection, key: &str, (): ()) -> rusqlite::Result<Self> {
        Self::read(connection, key)
    }

    fn save(&self, connection: &Connection, key: &str, (): &()) -> rusqlite::Result<()> {
        self.write(connection, key)
    }

    fn load_from(tables: &MemoryTables, key: &str, (): ()) -> Self {
        tables
            .get::<Providers>()
            .and_then(|providers| providers.0.get(key).copied())
            .unwrap_or_default()
    }

    fn save_to(&self, tables: &mut MemoryTables, key: &str, (): &()) {
        tables
            .get_mut::<Providers>()
            .0
            .insert(key.to_owned(), *self);
    }

    const DELEGATES: bool = true;

    fn delegated_under(key: &str) -> Option<&str> {
        Some(key)
    }

    fn delegate(
        connection: &Connection,
        key: &str,
        tables: &mut MemoryTables,
    ) -> rusqlite::Result<()> {
        let state = Self::load(connection, key, ())?;
        tables
            .get_mut::<Providers>()
            .0
            .insert(key.to_owned(), state);
        Ok(())
    }

    fn write_back(
        tables: &MemoryTables,
        key: &str,
        connection: &Connection,
    ) -> rusqlite::Result<()> {
        let Some(kept) = tables
            .get::<Providers>()
            .and_then(|providers| providers.0.get(key))
        else {
            return Ok(());
        };
        kept.save(connection, key, &())
    }

    fn forget(tables: &mut MemoryTables, key: &str) {
        tables.get_mut::<Providers>().0.remove(key);
    }

    const STORE_PART: Option<&'static str> = Some("cdp_provider_limits");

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

    fn encode_store_from(tables: &MemoryTables, key: &str) -> Option<Vec<u8>> {
        let entry = tables.get::<Providers>()?.0.get(key)?;
        entry.encode_store()
    }

    fn decode_store_into(tables: &mut MemoryTables, key: &str, bytes: &[u8]) {
        if let Ok(entry) = serde_json::from_slice::<Self>(bytes) {
            tables
                .get_mut::<Providers>()
                .0
                .insert(key.to_owned(), entry);
        }
    }
}

fn duration_milliseconds(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// The rule governing concurrent Sessions on one cloud-browser provider key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProviderRule {
    recovery: Duration,
}

impl Default for ProviderRule {
    fn default() -> Self {
        Self {
            recovery: Waits::default().politeness_recovery,
        }
    }
}

impl PermitRule for ProviderRule {
    type State = ProviderState;

    fn concurrency(&self) -> Option<u64> {
        None
    }

    fn effective_cap(&self, state: &ProviderState) -> Option<u64> {
        state.ceiling
    }

    fn store_pace(&self) -> Option<(Duration, u32)> {
        None
    }

    fn store_admit(&self, state: &ProviderState, in_flight: u64, _now: SystemTime) -> Verdict {
        if state.ceiling.is_some_and(|cap| in_flight >= cap) {
            Verdict::Busy
        } else {
            Verdict::Go
        }
    }

    fn reads(&self, _: Step) {}

    fn admit(&self, state: &ProviderState, in_flight: u64, _now: SystemTime) -> Verdict {
        if state.ceiling.is_some_and(|cap| in_flight >= cap) {
            Verdict::Busy
        } else {
            Verdict::Go
        }
    }

    fn started(&self, _state: &mut ProviderState, _now: SystemTime) {}

    fn ended(
        &self,
        state: &mut ProviderState,
        in_flight: u64,
        ending: Ending,
        now: SystemTime,
    ) -> (Option<SystemTime>, ()) {
        let now = milliseconds(now);
        match ending {
            Ending::TooManyRequests(_) => {
                // The provider refused this many concurrent Sessions, the
                // ending one included.
                let tried = in_flight.saturating_add(1);
                let base = state.ceiling.map_or(tried, |ceiling| ceiling.min(tried));
                state.ceiling = Some((base / 2).max(1));
                state.ceiling_changed_at = Some(now);
            }
            Ending::Done => {
                if let (Some(ceiling), Some(changed_at)) = (state.ceiling, state.ceiling_changed_at)
                    && in_flight.saturating_add(1) >= ceiling
                    && now >= changed_at.saturating_add(duration_milliseconds(self.recovery))
                {
                    state.ceiling = Some(ceiling.saturating_add(1));
                    state.ceiling_changed_at = Some(now);
                }
            }
            // Abandoned opens (non-429 failures) release the Permit without
            // changing the learned ceiling.
            Ending::BackOff(_) | Ending::Until(_) => {}
        }
        (None, ())
    }
}

/// Builds the canonical Politeness key for a `cdp_url` provider endpoint
/// without leaking passwords, query strings, or Secret values.
pub(crate) fn provider_key(url: &str, headers: &BTreeMap<String, String>) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let default_port = match parsed.scheme() {
        "http" | "ws" => 80,
        "https" | "wss" => 443,
        _ => return None,
    };
    let host = match parsed.host()? {
        Host::Domain(domain) => domain.to_ascii_lowercase(),
        Host::Ipv4(ip) => ip.to_string(),
        Host::Ipv6(ip) => format!("[{ip}]"),
    };
    let port = parsed.port_or_known_default().unwrap_or(default_port);
    let mut key = format!("cdp_provider {host}:{port}");
    if !parsed.username().is_empty() {
        key.push(' ');
        key.push_str(parsed.username());
    }
    if !headers.is_empty() {
        let mut normalized: Vec<(String, &str)> = headers
            .iter()
            .map(|(name, reference)| (name.to_ascii_lowercase(), reference.as_str()))
            .collect();
        normalized.sort();
        for (name, reference) in normalized {
            key.push(' ');
            key.push_str(&name);
            key.push('=');
            key.push_str(reference);
        }
    }
    Some(key)
}

/// A Run's handle to a cloud-browser provider's shared Politeness limits.
pub(crate) struct ProviderLimits {
    run: RunIdentity,
    ending: CancellationToken,
    politeness: Politeness,
    holder: Holder,
    key: String,
    rule: SharedRule,
    reclaim_check: Duration,
}

impl std::fmt::Debug for ProviderLimits {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderLimits")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// Outcome of asking for a cloud-browser provider Permit: granted, unlimited
/// (Politeness unavailable), or cancelled before a Permit was obtained.
pub(crate) enum PermitOutcome<P = ProviderPermit> {
    Granted(P),
    Unlimited,
    Cancelled,
}

async fn take_outcome(
    politeness: &Politeness,
    key: &str,
    holder: &Holder,
    rule: &SharedRule,
    clock: &Clock,
    ending: &CancellationToken,
    reclaim_check: Duration,
) -> PermitOutcome<Permit> {
    if ending.is_cancelled() {
        return PermitOutcome::Cancelled;
    }
    match taken(politeness, key, holder, rule, clock, ending, reclaim_check).await {
        Some(permit) => PermitOutcome::Granted(permit),
        None if ending.is_cancelled() => PermitOutcome::Cancelled,
        None => PermitOutcome::Unlimited,
    }
}

impl ProviderLimits {
    /// Opens shared Politeness limits for `url` and `headers` under `run`;
    /// returns `None` (with a warning) if Politeness cannot be opened so the
    /// Session still proceeds unlimited.
    pub(crate) async fn open(
        run: &BrowserRun,
        settings: Option<&Resolved>,
        url: &str,
        headers: &BTreeMap<String, String>,
        ending: CancellationToken,
    ) -> Option<Arc<Self>> {
        let key = provider_key(url, headers)?;
        let resolved = settings?;
        let waits = resolved.waits();
        match run.politeness.open(resolved).await {
            Ok((politeness, holder)) => Some(Arc::new(Self {
                run: run.identity.clone(),
                ending,
                politeness,
                holder,
                key,
                rule: SharedRule::new(ProviderRule {
                    recovery: waits.politeness_recovery,
                }),
                reclaim_check: waits.politeness_reclaim_check,
            })),
            Err(error) => {
                tracing::warn!(%error, "the Politeness file did not open: the `cdp_url` provider goes unlimited");
                None
            }
        }
    }

    /// Acquires a Permit for one `cdp_url` Session on this provider, waiting
    /// for room when the learned ceiling is reached.
    pub(crate) async fn take(self: &Arc<Self>) -> PermitOutcome {
        match take_outcome(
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
            PermitOutcome::Granted(permit) => PermitOutcome::Granted(ProviderPermit {
                permit: Some(permit),
                limits: Arc::clone(self),
            }),
            PermitOutcome::Unlimited => PermitOutcome::Unlimited,
            PermitOutcome::Cancelled => PermitOutcome::Cancelled,
        }
    }
}

/// One `cdp_url` Session's Permit on its cloud-browser provider, given back
/// when dropped as [`Ending::Done`], or explicitly via [`Self::refused`],
/// [`Self::abandoned`], or [`Self::release`].
#[must_use = "a cloud-browser provider Permit is given back when dropped"]
pub(crate) struct ProviderPermit {
    permit: Option<Permit>,
    limits: Arc<ProviderLimits>,
}

impl std::fmt::Debug for ProviderPermit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderPermit")
            .field("key", &self.limits.key)
            .finish_non_exhaustive()
    }
}

impl ProviderPermit {
    /// Gives the Permit back for an HTTP 429 refusal from the provider,
    /// halving its learned ceiling before the call answers.
    pub(crate) async fn refused(mut self) {
        if let Some(permit) = self.permit.take() {
            give_back(&self.limits, permit, Ending::TooManyRequests(None)).await;
        }
    }

    /// Gives the Permit back after a non-429 open failure without altering the
    /// learned ceiling.
    pub(crate) async fn abandoned(mut self) {
        if let Some(permit) = self.permit.take() {
            give_back(&self.limits, permit, Ending::BackOff(None)).await;
        }
    }

    /// Gives the Permit back synchronously on clean Session close, waking any
    /// waiting Run before `session.close` answers.
    pub(crate) async fn release(mut self) {
        if let Some(permit) = self.permit.take() {
            give_back(&self.limits, permit, Ending::Done).await;
        }
    }
}

impl Drop for ProviderPermit {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            let limits = Arc::clone(&self.limits);
            self.limits.run.spawn(async move {
                give_back(&limits, permit, Ending::Done).await;
            });
        }
    }
}

async fn give_back(limits: &ProviderLimits, permit: Permit, ending: Ending) {
    let rule = limits.rule.clone();
    let wall = limits.run.clock().wall();
    if let Err(error) = limits
        .politeness
        .give_back(permit, rule, ending, wall)
        .await
    {
        tracing::warn!(%error, key = %limits.key, "a `cdp_url` provider's Permit was not given back; its Run's end or another engine's reclaim frees it");
    }
}

#[cfg(test)]
mod tests;
