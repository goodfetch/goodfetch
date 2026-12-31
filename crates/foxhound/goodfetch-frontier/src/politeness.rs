//! A crawl's per-domain Politeness (ADRs 0021, 0053, 0086 and 0118): the
//! rule its domain keys follow in the per-user Politeness file, so every
//! run of the user that shares Politeness, in any engine, obeys it
//! together. A run admits a request to a domain key only while the count in
//! flight there, across every sharing run, is below its own
//! `politeness.domain.concurrency` and below the key's ceiling a 429
//! lowered; once its own `politeness.domain.delay` passed since the last
//! request start there by any sharing run, raised to the largest
//! Crawl-delay the robots.txt of the key's hosts ask for, as any sharing
//! run read it, up to its own `site_preferences.max_crawl_delay` while
//! `site_preferences.respect_robots_txt` is on (ADR 0086); and once a
//! `Retry-After` or a backoff any sharing run met has ended.
//!
//! Submodules separate the per-domain state and store codec ([`state`]),
//! pacing math ([`pace`]), and async start/delay operations ([`starts`]).

mod pace;
mod starts;
mod state;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_engine::CallError;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::politeness::{
    Ending, Hold, PermitRule, PolitenessTables, SharedRule, Step, Verdict, milliseconds, moment,
};
use goodfetch_engine::settings::{Resolved, catalog_default};
use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::foxhound::settings::{
    POLITENESS_BACKOFF_ENABLED, POLITENESS_BACKOFF_INITIAL, POLITENESS_BACKOFF_MAX,
    POLITENESS_DOMAIN_CONCURRENCY, POLITENESS_RETRY_AFTER_MAX,
};
use goodfetch_protocol::settings::{SETTING_NOT_APPLICABLE, SettingNotApplicableDetails};
use rusqlite::{Connection, OptionalExtension as _};
use serde_json::Value;

use crate::sync::Mutex;

pub use pace::Pace;
pub use starts::{
    CrawlDelays, crawl_delay_read, last_start, latency_measured, settle_late_send, settled_at_send,
    start_after_robots_txt, start_paced, started_again, started_at_send,
};
pub(crate) use state::{DomainState, Parts, Wrote};

/// The table the rule keeps each domain key's shared state in.
pub const TABLES: PolitenessTables = PolitenessTables {
    name: "goodfetch-frontier",
    statements: &[
        "CREATE TABLE IF NOT EXISTS domain_limits (
            key TEXT NOT NULL PRIMARY KEY,
            ready_at INTEGER,
            backoff INTEGER,
            ceiling INTEGER,
            ceiling_changed_at INTEGER,
            last_start INTEGER,
            last_send INTEGER
        ) STRICT",
        "CREATE TABLE IF NOT EXISTS crawl_delays (
            key TEXT NOT NULL,
            location TEXT NOT NULL,
            delay INTEGER NOT NULL,
            PRIMARY KEY (key, location)
        ) STRICT",
        "CREATE TABLE IF NOT EXISTS domain_pacing (
            key TEXT NOT NULL PRIMARY KEY,
            latency INTEGER,
            theoretical_start INTEGER,
            interval INTEGER,
            theoretical_send INTEGER
        ) STRICT",
    ],
    prepared: &[
        READ_LIMITS,
        WRITE_LIMITS,
        READ_PACING,
        WRITE_PACING,
        ASK_CRAWL_DELAY,
        DROP_CRAWL_DELAY,
        CRAWL_DELAYS,
    ],
};

// The statements the rule runs on the Politeness file, prepared when it opens.
const READ_LIMITS: &str =
    "SELECT ready_at, backoff, ceiling, ceiling_changed_at, last_start, last_send
    FROM domain_limits WHERE key = ?1";
const WRITE_LIMITS: &str = "INSERT INTO domain_limits
    (key, ready_at, backoff, ceiling, ceiling_changed_at, last_start, last_send)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
    ON CONFLICT (key) DO UPDATE SET ready_at = ?2, backoff = ?3, ceiling = ?4,
    ceiling_changed_at = ?5, last_start = ?6, last_send = ?7";
const READ_PACING: &str = "SELECT latency, theoretical_start, interval, theoretical_send
    FROM domain_pacing WHERE key = ?1";
const WRITE_PACING: &str =
    "INSERT INTO domain_pacing (key, latency, theoretical_start, interval, theoretical_send)
    VALUES (?1, ?2, ?3, ?4, ?5)
    ON CONFLICT (key) DO UPDATE SET latency = ?2, theoretical_start = ?3, interval = ?4,
    theoretical_send = ?5";
const ASK_CRAWL_DELAY: &str = "INSERT INTO crawl_delays (key, location, delay) VALUES (?1, ?2, ?3)
    ON CONFLICT (key, location) DO UPDATE SET delay = ?3";
const DROP_CRAWL_DELAY: &str = "DELETE FROM crawl_delays WHERE key = ?1 AND location = ?2";
const CRAWL_DELAYS: &str = "SELECT location, delay FROM crawl_delays WHERE key = ?1";

/// The `Entropy` a crawl's gate draws its backoffs from, shared by the
/// rules it names.
pub(crate) type SharedEntropy = Arc<Mutex<Entropy>>;

/// A domain's backoff under a run's settings: each wait drawn with
/// decorrelated jitter (ADR 0118).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Backoff {
    /// `politeness.backoff.initial`.
    initial: Duration,
    /// `politeness.backoff.max`.
    max: Duration,
}

impl Backoff {
    /// The wait that follows `previous` in a row, `None` for the first:
    /// drawn from `entropy` between `initial` and three times `previous`
    /// (three times `initial` for the first), and never above `max` nor
    /// below `initial`, which a `max` shorter than `initial` leaves as the
    /// only wait.
    pub(crate) fn next(&self, previous: Option<Duration>, entropy: &mut Entropy) -> Duration {
        let low = whole_milliseconds(self.initial);
        let high = whole_milliseconds(previous.unwrap_or(self.initial))
            .saturating_mul(3)
            .min(whole_milliseconds(self.max))
            .max(low);
        let drawn = match (high - low).checked_add(1) {
            Some(choices) => entropy.next_u64() % choices,
            None => entropy.next_u64(),
        };
        Duration::from_millis(low + drawn)
    }

    /// Its longest wait.
    fn max(&self) -> Duration {
        self.max.max(self.initial)
    }
}

fn whole_milliseconds(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// One domain key's shared state, or the state a run that paces nothing
/// keeps of it in memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Limits {
    /// No request before this moment, in milliseconds.
    ready_at: Option<i64>,
    /// The last wait of the backoffs in a row, in milliseconds; `None`
    /// once a request succeeded.
    backoff: Option<i64>,
    /// The most requests in flight a 429 left it.
    ceiling: Option<u64>,
    /// When the ceiling last changed, in milliseconds.
    ceiling_changed_at: Option<i64>,
    /// The last request start by any sharing run, in milliseconds.
    last_start: Option<i64>,
    /// The last send any sharing run recorded when it sent, in
    /// milliseconds: what a crawl request's own send counts its delay from.
    last_send: Option<i64>,
}

impl Limits {
    /// Whether it keeps nothing of a backoff or a 429 for its key: no
    /// backoff in a row, and no ceiling.
    pub(crate) fn is_clear(&self) -> bool {
        self.backoff.is_none() && self.ceiling.is_none()
    }

    /// Whether `in_flight` requests reach or exceed the 429 ceiling.
    pub(crate) fn is_full(&self, in_flight: usize) -> bool {
        self.ceiling
            .is_some_and(|ceiling| u64::try_from(in_flight).unwrap_or(u64::MAX) >= ceiling)
    }

    /// The remaining wait duration until `ready_at` after `wall_now`; `None`
    /// when none applies or it has already elapsed.
    pub(crate) fn wait_duration(&self, wall_now: i64) -> Option<Duration> {
        self.ready_at
            .and_then(|ready_at| u64::try_from(ready_at - wall_now).ok())
            .filter(|wait| *wait > 0)
            .map(Duration::from_millis)
    }

    fn read(connection: &Connection, key: &str) -> rusqlite::Result<Self> {
        Ok(connection
            .prepare_cached(READ_LIMITS)
            .and_then(|mut cached| {
                cached.query_row([key], |row| {
                    Ok(Self {
                        ready_at: row.get(0)?,
                        backoff: row.get(1)?,
                        ceiling: row
                            .get::<_, Option<i64>>(2)?
                            .and_then(|ceiling| u64::try_from(ceiling).ok()),
                        ceiling_changed_at: row.get(3)?,
                        last_start: row.get(4)?,
                        last_send: row.get(5)?,
                    })
                })
            })
            .optional()?
            .unwrap_or_default())
    }

    fn write(&self, connection: &Connection, key: &str) -> rusqlite::Result<()> {
        connection
            .prepare_cached(WRITE_LIMITS)
            .and_then(|mut cached| {
                cached.execute((
                    key,
                    self.ready_at,
                    self.backoff,
                    self.ceiling
                        .map(|ceiling| i64::try_from(ceiling).unwrap_or(i64::MAX)),
                    self.ceiling_changed_at,
                    self.last_start,
                    self.last_send,
                ))
            })?;
        Ok(())
    }

    /// Whether one more request may start at `now` with `in_flight` in
    /// flight, under a run's own rule, its domain's hosts asking for
    /// `crawl_delays` and its pacing `pacing`.
    fn admit(
        &self,
        in_flight: u64,
        now: i64,
        rule: &DomainRule,
        crawl_delays: impl IntoIterator<Item = Duration>,
        pacing: &Pacing,
    ) -> Verdict {
        if let Some(longest) = rule.waits.longest()
            && let Some(ready_at) = self.ready_at.filter(|ready_at| *ready_at > now)
        {
            return if ready_at.saturating_sub(now) > duration_milliseconds(longest) {
                Verdict::Refused(moment(ready_at))
            } else {
                Verdict::Until(moment(ready_at), Hold::BackOff)
            };
        }
        let delayed = rule
            .pace
            .between_starts(crawl_delays, pacing.latency)
            .zip(self.last_start)
            .map(|(delay, last_start)| last_start.saturating_add(duration_milliseconds(delay)))
            .filter(|next| *next > now);
        let rated = rule.pace.rate_waits_until(pacing.theoretical_start, now);
        if let Some(next) = delayed.max(rated) {
            return Verdict::Until(moment(next), Hold::Delay);
        }
        let cap = match (rule.concurrency, self.ceiling) {
            (Some(own), Some(ceiling)) => Some(own.min(ceiling)),
            (own, ceiling) => own.or(ceiling),
        };
        if cap.is_some_and(|cap| in_flight >= cap) {
            return Verdict::Busy;
        }
        Verdict::Go
    }

    /// Takes the next start for a request that may go `spacing` after
    /// `after`: no sooner than `spacing` after the last start any sharing
    /// run took either, which it then becomes. Answers when it is.
    fn start_taken(&mut self, after: SystemTime, spacing: Duration) -> SystemTime {
        let after = milliseconds_from(after);
        let start = self
            .last_start
            .map_or(after, |last| last.max(after))
            .saturating_add(duration_milliseconds(spacing));
        self.last_start = Some(start);
        moment(start)
    }

    /// The state after a request ended at `now` as `ending` says, with
    /// `others` still in flight, under what a run waits for, `waits`,
    /// drawing a backoff from `entropy`.
    pub(crate) fn ended(
        mut self,
        others: u64,
        ending: Ending,
        now: i64,
        waits: &Waits,
        entropy: &mut Entropy,
    ) -> Self {
        let (backs_off, asked) = match ending {
            Ending::Done => {
                self.backoff = None;
                if let (Some(ceiling), Some(changed_at)) = (self.ceiling, self.ceiling_changed_at)
                    && now >= changed_at.saturating_add(duration_milliseconds(waits.recovery))
                {
                    self.ceiling = Some(ceiling.saturating_add(1));
                    self.ceiling_changed_at = Some(now);
                }
                return self;
            }
            Ending::BackOff(asked) => (true, asked),
            Ending::Until(asked) => (false, Some(asked)),
            Ending::TooManyRequests(asked) => {
                let base = self.ceiling.unwrap_or(others.saturating_add(1));
                self.ceiling = Some((base / 2).max(1));
                self.ceiling_changed_at = Some(now);
                (true, asked)
            }
        };
        let Some((backoff, until)) = waits.next_wait(backs_off, self.backoff, asked, now, entropy)
        else {
            return self;
        };
        if let Some(wait) = backoff {
            self.backoff = Some(wait);
        }
        if let Some(until) = until {
            self.ready_at = Some(self.ready_at.map_or(until, |ready_at| ready_at.max(until)));
        }
        self
    }
}

/// One domain key's shared pacing (spec #582's Settings).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Pacing {
    /// The weighted mean of its responses' latency, in milliseconds.
    latency: Option<i64>,
    /// Its token bucket's theoretical start (GCRA's theoretical arrival
    /// time): the bucket is full again at this moment, in milliseconds.
    theoretical_start: Option<i64>,
    /// The interval the last rated start took, in milliseconds.
    interval: Option<i64>,
    /// Its sends' token bucket's theoretical start: the moment the rated
    /// runs' sends may again go a burst at once, in milliseconds.
    theoretical_send: Option<i64>,
}

impl Pacing {
    fn read(connection: &Connection, key: &str) -> rusqlite::Result<Self> {
        Ok(connection
            .prepare_cached(READ_PACING)
            .and_then(|mut cached| {
                cached.query_row([key], |row| {
                    Ok(Self {
                        latency: row.get(0)?,
                        theoretical_start: row.get(1)?,
                        interval: row.get(2)?,
                        theoretical_send: row.get(3)?,
                    })
                })
            })
            .optional()?
            .unwrap_or_default())
    }

    fn write(&self, connection: &Connection, key: &str) -> rusqlite::Result<()> {
        connection
            .prepare_cached(WRITE_PACING)
            .and_then(|mut cached| {
                cached.execute((
                    key,
                    self.latency,
                    self.theoretical_start,
                    self.interval,
                    self.theoretical_send,
                ))
            })?;
        Ok(())
    }
}

/// The weighted mean of a key's latency after one more response of
/// `measured` milliseconds: the new one weighs 0.3, the mean before 0.7,
/// in whole milliseconds rounded to the nearest; the first is its own.
fn averaged(previous: Option<i64>, measured: i64) -> i64 {
    previous.map_or(measured, |previous| {
        let mean = (i128::from(measured) * 3 + i128::from(previous) * 7 + 5) / 10;
        i64::try_from(mean).unwrap_or(i64::MAX)
    })
}

/// The first whole millisecond at or after `wall`, as the Politeness file
/// keeps moments: a start counted from it is never sooner than from `wall`.
fn milliseconds_from(wall: SystemTime) -> i64 {
    let whole = milliseconds(wall);
    let past = wall
        .duration_since(moment(whole))
        .is_ok_and(|past| !past.is_zero());
    whole.saturating_add(i64::from(past))
}

fn duration_milliseconds(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// The longest a crawl under `settings` waits for its domain: the longer of
/// `politeness.retry_after.max` and `politeness.backoff.max`; `None` when
/// `politeness.backoff.enabled` is off, which waits for nothing. A site
/// that asks for a time further away gets its requests refused unsent
/// (ADR 0118).
pub fn longest_wait(settings: &Resolved) -> Option<Duration> {
    Waits::of(settings).longest()
}

/// Refuses a crawl whose `switch`, such as `fetch.hedge.enabled`, sends a
/// second copy of a request beside its first while `settings` admit one
/// request at a time to a domain, where the copy could never start (ADR
/// 0086): the one rule hedges and `fetch.tier_race` share. A crawl that
/// raises `politeness.domain.concurrency`, which is recorded as pressing
/// harder, lifts it; the second copy then takes a slot of its own, as any
/// crawl request does.
///
/// # Errors
///
/// `setting_not_applicable` naming `switch` and the layer that set it.
pub fn refuse_second_copies(settings: &Resolved, switch: &Setting) -> Result<(), CallError> {
    let Some(switched) = settings.effective(switch) else {
        return Ok(());
    };
    let one_at_a_time = settings
        .get::<Option<u64>>(&POLITENESS_DOMAIN_CONCURRENCY)
        .is_some_and(|concurrency| concurrency < 2);
    if switched.value != Value::Bool(true) || !one_at_a_time {
        return Ok(());
    }
    let name = switch.name;
    let concurrency = POLITENESS_DOMAIN_CONCURRENCY.name;
    Err(CallError::new(
        &SETTING_NOT_APPLICABLE,
        format!(
            "`{name}` sends a second copy of a request to its domain, which `{concurrency}` admits only one request at a time to: raise `{concurrency}` to 2 or more, or switch `{name}` off."
        ),
        &SettingNotApplicableDetails {
            key: name.to_owned(),
            layer: switched.layer,
            fix: format!("`{concurrency}` of 2 or more"),
        },
    ))
}

/// What a crawl waits for under its own settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Waits {
    /// `None` when `politeness.backoff.enabled` is off.
    backoff: Option<Backoff>,
    /// `politeness.retry_after.max`.
    retry_after_max: Duration,
    /// Quiet recovery window before raising a 429 ceiling (`Waits::politeness_recovery`).
    recovery: Duration,
}

impl Waits {
    pub(crate) fn of(settings: &Resolved) -> Self {
        Self {
            backoff: settings
                .get::<bool>(&POLITENESS_BACKOFF_ENABLED)
                .then(|| Backoff {
                    initial: settings.get(&POLITENESS_BACKOFF_INITIAL),
                    max: settings.get(&POLITENESS_BACKOFF_MAX),
                }),
            retry_after_max: settings.get(&POLITENESS_RETRY_AFTER_MAX),
            recovery: settings.waits().politeness_recovery,
        }
    }

    fn longest(&self) -> Option<Duration> {
        let backoff = self.backoff?;
        Some(self.retry_after_max.max(backoff.max()))
    }

    /// Whether `politeness.backoff.enabled` is on.
    pub(crate) fn backs_off(&self) -> bool {
        self.backoff.is_some()
    }

    /// Computes the next backoff wait (in ms) and target `ready_at` (in ms)
    /// when backoff is enabled; `None` while `politeness.backoff.enabled` is
    /// off.
    fn next_wait(
        &self,
        backs_off: bool,
        previous_ms: Option<i64>,
        asked: Option<SystemTime>,
        now: i64,
        entropy: &mut Entropy,
    ) -> Option<(Option<i64>, Option<i64>)> {
        let backoff = self.backoff?;
        let mut until = asked.map(milliseconds);
        let next_backoff = if backs_off {
            let previous = previous_ms
                .and_then(|wait| u64::try_from(wait).ok())
                .map(Duration::from_millis);
            let wait = duration_milliseconds(backoff.next(previous, entropy));
            until = until.max(Some(now.saturating_add(wait)));
            Some(wait)
        } else {
            None
        };
        Some((next_backoff, until))
    }
}

impl Default for Waits {
    /// What a crawl waits for under the catalog's defaults: a backoff from
    /// 2 s up to 60 s, and a `Retry-After` up to 15 minutes.
    fn default() -> Self {
        Self {
            backoff: catalog_default::<bool>(&POLITENESS_BACKOFF_ENABLED).then(|| Backoff {
                initial: catalog_default(&POLITENESS_BACKOFF_INITIAL),
                max: catalog_default(&POLITENESS_BACKOFF_MAX),
            }),
            retry_after_max: catalog_default(&POLITENESS_RETRY_AFTER_MAX),
            recovery: goodfetch_engine::waits::Waits::catalog_defaults().politeness_recovery,
        }
    }
}

/// Whether a crawl under `settings` paces its domain keys: it caps them
/// with `politeness.domain.concurrency`, or spaces or rates their starts
/// ([`Pace`]). One that does not consults no Politeness store for them
/// (ADR 0138).
pub fn paces(settings: &Resolved) -> bool {
    settings
        .get::<Option<u64>>(&POLITENESS_DOMAIN_CONCURRENCY)
        .is_some()
        || Pace::of(settings).paces()
}

/// A crawl's per-domain rule under its own settings.
#[derive(Clone, Debug)]
pub(crate) struct DomainRule {
    concurrency: Option<u64>,
    /// Its delay between starts and its rate.
    pub(crate) pace: Pace,
    waits: Waits,
    entropy: SharedEntropy,
}

impl DomainRule {
    /// The rule `settings` give a crawl, drawing its backoffs from
    /// `entropy`.
    pub(crate) fn of(settings: &Resolved, entropy: SharedEntropy) -> Self {
        Self {
            concurrency: settings.get(&POLITENESS_DOMAIN_CONCURRENCY),
            pace: Pace::of(settings),
            waits: Waits::of(settings),
            entropy,
        }
    }
}

/// Builds a type-erased [`SharedRule`] backed by Foxhound's real per-domain
/// Politeness rule (`DomainRule`) for `settings` and `entropy`.
#[must_use]
pub fn domain_rule(settings: &Resolved, entropy: Entropy) -> SharedRule {
    SharedRule::new(DomainRule::of(settings, Arc::new(Mutex::new(entropy))))
}

impl PermitRule for DomainRule {
    type State = DomainState;

    fn paces(&self) -> bool {
        self.concurrency.is_some() || self.pace.paces()
    }

    /// `politeness.domain.concurrency`: a 429's ceiling only lowers the
    /// cap below it ([`Limits::admit`]).
    fn concurrency(&self) -> Option<u64> {
        self.concurrency
    }

    fn effective_cap(&self, state: &DomainState) -> Option<u64> {
        match (self.concurrency, state.limits.ceiling) {
            (Some(own), Some(ceiling)) => Some(own.min(ceiling)),
            (own, ceiling) => own.or(ceiling),
        }
    }

    fn store_pace(&self) -> Option<(Duration, u32)> {
        self.pace.store_pace()
    }

    fn store_delay(&self, state: &DomainState) -> Option<Duration> {
        self.pace
            .between_starts(state.asked(), state.pacing.latency)
    }

    fn store_admit(&self, state: &DomainState, in_flight: u64, now: SystemTime) -> Verdict {
        let now = milliseconds(now);
        if let Some(longest) = self.waits.longest()
            && let Some(ready_at) = state.limits.ready_at.filter(|ready_at| *ready_at > now)
        {
            return if ready_at.saturating_sub(now) > duration_milliseconds(longest) {
                Verdict::Refused(moment(ready_at))
            } else {
                Verdict::Until(moment(ready_at), Hold::BackOff)
            };
        }
        if self
            .effective_cap(state)
            .is_some_and(|cap| in_flight >= cap)
        {
            return Verdict::Busy;
        }
        Verdict::Go
    }

    fn reads(&self, step: Step) -> Parts {
        match step {
            Step::Take => Parts::ALL,
            Step::GiveBack => Parts::LIMITS,
        }
    }

    fn admit(&self, state: &DomainState, in_flight: u64, now: SystemTime) -> Verdict {
        state.limits.admit(
            in_flight,
            milliseconds(now),
            self,
            state.asked(),
            &state.pacing,
        )
    }

    fn started(&self, state: &mut DomainState, now: SystemTime) -> Wrote {
        let now = milliseconds(now);
        state.limits.last_start = Some(now);
        let Some((next_start, interval)) =
            self.pace.take_start(state.pacing.theoretical_start, now)
        else {
            return Wrote::LIMITS;
        };
        state.pacing.theoretical_start = Some(next_start);
        state.pacing.interval = Some(interval);
        Wrote::LIMITS.and(Wrote::PACING)
    }

    fn ended(
        &self,
        state: &mut DomainState,
        in_flight: u64,
        ending: Ending,
        now: SystemTime,
    ) -> (Option<SystemTime>, Wrote) {
        let now = milliseconds(now);
        state.limits = {
            let mut entropy = self.entropy.lock();
            state
                .limits
                .ended(in_flight, ending, now, &self.waits, &mut entropy)
        };
        let longest = self.waits.longest().map(duration_milliseconds);
        let ready_at = state
            .limits
            .ready_at
            .filter(|ready_at| {
                *ready_at > now
                    && longest.is_some_and(|longest| ready_at.saturating_sub(now) <= longest)
            })
            .map(moment);
        (ready_at, Wrote::LIMITS)
    }

    /// The send of a crawl request granted at `now`, reserved with its
    /// grant on a Politeness held in memory (`DomainState::send_reserved`).
    fn reserved(&self, state: &mut DomainState, now: SystemTime) -> Option<(SystemTime, Wrote)> {
        Some(state.send_reserved(now, self.pace))
    }
}

#[cfg(test)]
mod tests;
