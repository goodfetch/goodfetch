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
//! `site_preferences.respect_robots_txt` is on (ADR 0086; a longer one
//! leaves the delay, its host's requests skipped); and once a `Retry-After` or a
//! backoff any sharing run met has ended. Each wait of a backoff is drawn
//! with decorrelated jitter ([`Backoff`]), between
//! `politeness.backoff.initial` and three times the previous wait, never
//! above `politeness.backoff.max`. A `Retry-After` holds the key until the
//! time the site asked, when that is later than the backoff: a run waits
//! for it up to its `politeness.retry_after.max`, and refuses its requests
//! unsent while the time is further away ([`Verdict::Refused`]). A run with
//! `politeness.backoff.enabled` off ignores backoffs and `Retry-After`, its
//! own and every other run's. A 429 halves the key's ceiling (from the
//! count in flight when it had none) and backs it off; the ceiling then
//! grows back by one with each request that succeeds after a quiet
//! [`RECOVERY`] since it last changed. Each rule is a pure function of the
//! wall time it is given and of the `Entropy` its gate holds (ADR 0059).
//!
//! A crawl's pacing (spec #582's Settings) adds two opt-in rules on top,
//! neither pressing harder than the delay alone. With
//! `politeness.domain.adaptive_delay` on, the delay between starts is also
//! at least the exponentially weighted mean (weight 0.3) of the key's
//! responses' latency, as any sharing run measured it, that mean capped at
//! `politeness.backoff.max`. With `politeness.domain.rate`, a run also
//! starts a request only while the key's token bucket, which every sharing
//! run's rated starts draw on, holds a token (a GCRA of
//! `politeness.domain.burst` tokens); a start counts from its request's
//! send when that is later than its admission. A crawl request's own send
//! also waits for its delay after the key's last send and for a token of
//! the key's sends ([`Pace`]), so a send that came later than the next
//! request's admission is never overtaken within the delay or the
//! interval.
//!
//! The per-domain state lives in the `domain_limits`, `crawl_delays` and
//! `domain_pacing` tables Foxhound adds to the file; a Collie engine adds
//! none and touches none (ADR 0098).
//!
//! A run whose rule paces nothing ([`paces`]: no
//! `politeness.domain.concurrency`, no delay, no rate, no adaptive delay
//! and no Crawl-delay, robots.txt not obeyed) consults no Politeness store
//! (ADR 0138): its per-domain queues back its domains off themselves, by
//! the same rule over a domain's state they keep in memory, so the backoff,
//! a `Retry-After` and a 429's halving stay their own features.
//!
//! Size: one concern, a domain key's shared state and the rule over it:
//! its limits, pacing and Crawl-delays as plain values, how the Politeness
//! file loads and saves them, and the steps that change them, which read
//! side by side so the rule and the state it reads change together.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Weak};

use crate::sync::Mutex;
use std::time::{Duration, SystemTime};

use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::politeness::{
    Ending, Hold, KeyState, MemoryTables, PermitRule, Politeness, PolitenessError,
    PolitenessTables, SharedRule, Step, Verdict, milliseconds, moment,
};
use goodfetch_engine::settings::{Resolved, catalog_default};
use goodfetch_protocol::catalog::Setting;
use goodfetch_protocol::foxhound::settings::{
    POLITENESS_BACKOFF_ENABLED, POLITENESS_BACKOFF_INITIAL, POLITENESS_BACKOFF_MAX,
    POLITENESS_DOMAIN_CONCURRENCY, POLITENESS_RETRY_AFTER_MAX,
};
use goodfetch_protocol::settings::{SETTING_NOT_APPLICABLE, SettingNotApplicableDetails};
use rusqlite::{Connection, OptionalExtension as _};

use crate::robots_txt;
use serde_json::Value;

mod pace;

pub use pace::Pace;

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

/// The parts of a domain key's state a change reads; the others load as if
/// never written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Parts {
    limits: bool,
    pacing: bool,
    crawl_delays: bool,
}

impl Parts {
    /// Nothing.
    pub(crate) const NONE: Self = Self {
        limits: false,
        pacing: false,
        crawl_delays: false,
    };
    /// Its limits alone.
    pub(crate) const LIMITS: Self = Self {
        limits: true,
        ..Self::NONE
    };
    /// Its pacing alone.
    pub(crate) const PACING: Self = Self {
        pacing: true,
        ..Self::NONE
    };
    /// The Crawl-delays its hosts' robots.txt ask for, alone.
    pub(crate) const CRAWL_DELAYS: Self = Self {
        crawl_delays: true,
        ..Self::NONE
    };
    /// Its limits and its pacing.
    pub(crate) const PACED: Self = Self {
        limits: true,
        pacing: true,
        ..Self::NONE
    };
    /// All of it.
    pub(crate) const ALL: Self = Self {
        limits: true,
        pacing: true,
        crawl_delays: true,
    };
}

/// The parts of a domain key's state a change wrote, the only ones saved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Wrote {
    limits: bool,
    pacing: bool,
    /// The location whose Crawl-delay it asked for or dropped.
    crawl_delay: Option<String>,
    /// Whether it read a robots.txt's Crawl-delay, changed or not: a
    /// site's ask (`KeyState::read_an_ask`), which saves nothing itself.
    read_an_ask: bool,
}

impl Wrote {
    /// Its limits.
    const LIMITS: Self = Self {
        limits: true,
        pacing: false,
        crawl_delay: None,
        read_an_ask: false,
    };
    /// Its pacing.
    const PACING: Self = Self {
        limits: false,
        pacing: true,
        crawl_delay: None,
        read_an_ask: false,
    };

    /// What it and `other` wrote.
    fn and(self, other: Self) -> Self {
        Self {
            limits: self.limits || other.limits,
            pacing: self.pacing || other.pacing,
            crawl_delay: self.crawl_delay.or(other.crawl_delay),
            read_an_ask: self.read_an_ask || other.read_an_ask,
        }
    }
}

/// One domain key's shared state, as plain values: its limits, its pacing
/// and the Crawl-delay the robots.txt at each of its hosts' locations asks
/// for. The Politeness file loads and saves it ([`KeyState`]); the rules
/// change it in memory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DomainState {
    limits: Limits,
    pacing: Pacing,
    crawl_delays: BTreeMap<String, Duration>,
}

/// The domain keys' states a Run's own Politeness keeps in memory, by key.
#[derive(Default)]
pub(crate) struct Domains(HashMap<String, DomainState>);

impl Domains {
    /// The state kept under `key`, or none yet.
    fn of<'a>(tables: &'a MemoryTables, key: &str) -> Option<&'a DomainState> {
        tables.get::<Self>().and_then(|domains| domains.0.get(key))
    }

    /// The limits kept under `key`, or the defaults.
    fn limits_in(tables: &MemoryTables, key: &str) -> Limits {
        Self::of(tables, key)
            .map(|kept| kept.limits)
            .unwrap_or_default()
    }
}

impl KeyState for DomainState {
    type Key = str;
    type Reads = Parts;
    type Writes = Wrote;

    fn load(connection: &Connection, key: &str, reads: Parts) -> rusqlite::Result<Self> {
        Ok(Self {
            limits: if reads.limits {
                Limits::read(connection, key)?
            } else {
                Limits::default()
            },
            pacing: if reads.pacing {
                Pacing::read(connection, key)?
            } else {
                Pacing::default()
            },
            crawl_delays: if reads.crawl_delays {
                crawl_delays(connection, key)?
            } else {
                BTreeMap::new()
            },
        })
    }

    fn save(&self, connection: &Connection, key: &str, wrote: &Wrote) -> rusqlite::Result<()> {
        if wrote.limits {
            self.limits.write(connection, key)?;
        }
        if wrote.pacing {
            self.pacing.write(connection, key)?;
        }
        if let Some(location) = &wrote.crawl_delay {
            match self.crawl_delays.get(location) {
                Some(delay) => {
                    connection
                        .prepare_cached(ASK_CRAWL_DELAY)
                        .and_then(|mut cached| {
                            cached.execute((key, location, duration_milliseconds(*delay)))
                        })?
                }
                None => connection
                    .prepare_cached(DROP_CRAWL_DELAY)
                    .and_then(|mut cached| cached.execute((key, location)))?,
            };
        }
        Ok(())
    }

    fn load_from(tables: &MemoryTables, key: &str, reads: Parts) -> Self {
        let Some(kept) = Domains::of(tables, key) else {
            return Self::default();
        };
        Self {
            limits: if reads.limits {
                kept.limits
            } else {
                Limits::default()
            },
            pacing: if reads.pacing {
                kept.pacing
            } else {
                Pacing::default()
            },
            crawl_delays: if reads.crawl_delays {
                kept.crawl_delays.clone()
            } else {
                BTreeMap::new()
            },
        }
    }

    fn save_to(&self, tables: &mut MemoryTables, key: &str, wrote: &Wrote) {
        let kept = tables
            .get_mut::<Domains>()
            .0
            .entry(key.to_owned())
            .or_default();
        if wrote.limits {
            kept.limits = self.limits;
        }
        if wrote.pacing {
            kept.pacing = self.pacing;
        }
        if let Some(location) = &wrote.crawl_delay {
            match self.crawl_delays.get(location) {
                Some(delay) => kept.crawl_delays.insert(location.clone(), *delay),
                None => kept.crawl_delays.remove(location),
            };
        }
    }

    /// A domain key's Delegation holds its whole state in memory (ADR
    /// 0142): its limits and pacing go back to the file with the
    /// Delegation, or as soon as a site asks to back off.
    const DELEGATES: bool = true;

    fn delegated_under(key: &str) -> Option<&str> {
        Some(key)
    }

    /// A Crawl-delay a robots.txt asks for reaches the file at once, for
    /// every engine.
    fn asked(wrote: &Wrote) -> bool {
        wrote.crawl_delay.is_some()
    }

    fn read_an_ask(wrote: &Wrote) -> bool {
        wrote.read_an_ask
    }

    fn delegate(
        connection: &Connection,
        key: &str,
        tables: &mut MemoryTables,
    ) -> rusqlite::Result<()> {
        let state = Self::load(connection, key, Parts::ALL)?;
        tables.get_mut::<Domains>().0.insert(key.to_owned(), state);
        Ok(())
    }

    /// Its Crawl-delays were written as they were asked for
    /// ([`asked`](KeyState::asked)).
    fn write_back(
        tables: &MemoryTables,
        key: &str,
        connection: &Connection,
    ) -> rusqlite::Result<()> {
        let Some(kept) = Domains::of(tables, key) else {
            return Ok(());
        };
        kept.save(connection, key, &Wrote::LIMITS.and(Wrote::PACING))
    }

    fn forget(tables: &mut MemoryTables, key: &str) {
        tables.get_mut::<Domains>().0.remove(key);
    }

    const STORE_PART: Option<&'static str> = Some("domain_state");

    fn store_key(key: &str) -> Option<&str> {
        Some(key)
    }

    fn encode_store(&self) -> Option<Vec<u8>> {
        let crawl_delays: serde_json::Map<String, Value> = self
            .crawl_delays
            .iter()
            .map(|(loc, delay)| (loc.clone(), Value::from(duration_milliseconds(*delay))))
            .collect();
        serde_json::to_vec(&serde_json::json!({
            "ready_at": self.limits.ready_at,
            "backoff": self.limits.backoff,
            "ceiling": self.limits.ceiling,
            "ceiling_changed_at": self.limits.ceiling_changed_at,
            "last_start": self.limits.last_start,
            "last_send": self.limits.last_send,
            "latency": self.pacing.latency,
            "theoretical_start": self.pacing.theoretical_start,
            "interval": self.pacing.interval,
            "theoretical_send": self.pacing.theoretical_send,
            "crawl_delays": crawl_delays,
        }))
        .ok()
    }

    fn load_store(bytes: Option<&[u8]>, reads: Parts) -> Option<Self> {
        let value = bytes
            .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
            .unwrap_or(Value::Null);
        let kept = Self::from_store_value(&value);
        Some(Self {
            limits: if reads.limits {
                kept.limits
            } else {
                Limits::default()
            },
            pacing: if reads.pacing {
                kept.pacing
            } else {
                Pacing::default()
            },
            crawl_delays: if reads.crawl_delays {
                kept.crawl_delays
            } else {
                BTreeMap::new()
            },
        })
    }

    fn encode_store_from(tables: &MemoryTables, key: &str) -> Option<Vec<u8>> {
        Domains::of(tables, key).and_then(Self::encode_store)
    }

    fn decode_store_into(tables: &mut MemoryTables, key: &str, bytes: &[u8]) {
        if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
            tables
                .get_mut::<Domains>()
                .0
                .insert(key.to_owned(), Self::from_store_value(&value));
        }
    }
}

impl DomainState {
    fn from_store_value(value: &Value) -> Self {
        let crawl_delays = value
            .get("crawl_delays")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .filter_map(|(loc, ms)| {
                        ms.as_i64()
                            .and_then(|ms| u64::try_from(ms).ok())
                            .map(|ms| (loc.clone(), Duration::from_millis(ms)))
                    })
                    .collect()
            })
            .unwrap_or_default();
        DomainState {
            limits: Limits {
                ready_at: value.get("ready_at").and_then(Value::as_i64),
                backoff: value.get("backoff").and_then(Value::as_i64),
                ceiling: value.get("ceiling").and_then(Value::as_u64),
                ceiling_changed_at: value.get("ceiling_changed_at").and_then(Value::as_i64),
                last_start: value.get("last_start").and_then(Value::as_i64),
                last_send: value.get("last_send").and_then(Value::as_i64),
            },
            pacing: Pacing {
                latency: value.get("latency").and_then(Value::as_i64),
                theoretical_start: value.get("theoretical_start").and_then(Value::as_i64),
                interval: value.get("interval").and_then(Value::as_i64),
                theoretical_send: value.get("theoretical_send").and_then(Value::as_i64),
            },
            crawl_delays,
        }
    }
}

impl DomainState {
    /// Saves `limits` for `key` into the in-memory `Domains` table.
    fn save_limits_to(tables: &mut MemoryTables, key: &str, limits: Limits) {
        Self {
            limits,
            ..Self::default()
        }
        .save_to(tables, key, &Wrote::LIMITS);
    }

    /// The Crawl-delays the robots.txt of its hosts ask for.
    fn asked(&self) -> impl Iterator<Item = Duration> + '_ {
        self.crawl_delays.values().copied()
    }

    /// The parts [`send_taken`](Self::send_taken) reads for a run of
    /// `pace`.
    pub(crate) fn send_reads(pace: Option<&Pace>) -> Parts {
        if pace.is_some() {
            Parts::ALL
        } else {
            Parts::PACED
        }
    }

    /// Takes the start of a request sent at `now`, a crawl request's own by
    /// a run of `pace`; when the key's last send or sends leave that run's
    /// delay or rate unmet, it takes nothing and answers when to ask again.
    /// The send is checked at the whole millisecond it falls in and
    /// recorded at the next one: the last send is kept rounded up, so a
    /// check rounded up as well would let a send go up to 1 ms before the
    /// delay or the interval after it.
    pub(crate) fn send_taken(
        &mut self,
        now: SystemTime,
        pace: Option<Pace>,
    ) -> (Option<SystemTime>, Wrote) {
        let checked = milliseconds(now);
        let now = milliseconds_from(now);
        let mut wrote = Wrote::default();
        if let Some(pace) = pace {
            if let Some(until) =
                pace.send_waits_until(self.limits.last_send, &self.pacing, self.asked(), checked)
            {
                return (Some(moment(until)), wrote);
            }
            if let Some(next_send) = pace.take_send(self.pacing.theoretical_send, now) {
                self.pacing.theoretical_send = Some(next_send);
                wrote = Wrote::PACING;
            }
        }
        self.limits.last_send = Some(self.limits.last_send.map_or(now, |last| last.max(now)));
        (None, wrote.and(self.start_noted(moment(now))))
    }

    /// Reserves the send of a crawl request granted at `now` by a run of
    /// `pace`, on a Politeness held in memory (#2171): the earliest moment
    /// its delay after the key's last send and its rate's token allow, the
    /// send then taken as if it went at that moment
    /// ([`send_taken`](Self::send_taken)). Its page's task waits until it,
    /// sends, and notes the true send, of which the later is kept.
    pub(crate) fn send_reserved(&mut self, now: SystemTime, pace: Pace) -> (SystemTime, Wrote) {
        let at = pace
            .send_waits_until(
                self.limits.last_send,
                &self.pacing,
                self.asked(),
                milliseconds(now),
            )
            .map_or(now, moment);
        let (_, wrote) = self.send_taken(at, Some(pace));
        (at, wrote)
    }

    /// Settles at `now` the send [`send_reserved`](Self::send_reserved)
    /// reserved for `reserved`: the later of the two becomes the key's
    /// last send and start, and a send later than its reservation moves
    /// the rate's token of the sends as late, so the next reservation
    /// counts its interval from the true send.
    pub(crate) fn send_settled(&mut self, now: SystemTime, reserved: SystemTime) -> Wrote {
        let late = milliseconds_from(now).saturating_sub(milliseconds_from(reserved));
        let before_send = self.pacing.theoretical_send;
        let wrote = self.send_taken(now, None).1;
        match (before_send, self.pacing.theoretical_send) {
            (Some(before), Some(after)) if late > 0 => {
                let target = after.max(before.saturating_add(late));
                if target != after {
                    self.pacing.theoretical_send = Some(target);
                    return wrote.and(Wrote::PACING);
                }
                wrote
            }
            _ => wrote,
        }
    }

    /// Settles at `now` the send [`send_reserved`](Self::send_reserved)
    /// reserved for `reserved`, checking whether another request sent or
    /// reserved after `reserved` first: when one did, always honours unmet
    /// delay after the key's last send, and checks the rate bucket / takes a
    /// fresh token only when the reserved token expired unused before the
    /// overtaking send (`last_send >= reserved + interval`), never
    /// double-charging a concurrent burst reservation whose token is still
    /// stacked in `theoretical_send`; otherwise settles as
    /// [`send_settled`](Self::send_settled).
    pub(crate) fn send_settled_checked(
        &mut self,
        now: SystemTime,
        reserved: SystemTime,
        pace: Pace,
    ) -> (Option<SystemTime>, Wrote) {
        let reserved_ms = milliseconds_from(reserved);
        if let Some(last) = self.limits.last_send.filter(|last| *last > reserved_ms) {
            let checked = milliseconds(now);
            if let Some(until) =
                pace.delay_waits_until(Some(last), &self.pacing, self.asked(), checked)
            {
                return (Some(moment(until)), Wrote::default());
            }
            if let Some(interval) = pace.rate_interval_ms()
                && last >= reserved_ms.saturating_add(interval)
            {
                if let Some(until) = pace.rate_waits_until(self.pacing.theoretical_send, checked) {
                    return (Some(moment(until)), Wrote::default());
                }
                let (_, wrote) = self.take_paced_at(milliseconds_from(now), pace);
                return (None, wrote);
            }
        }
        (None, self.send_settled(now, reserved))
    }

    /// Records a second start at `now`: the later of it and the last start
    /// becomes the last, and the rate's token moves to it
    /// ([`start_moved`](Self::start_moved)).
    pub(crate) fn start_noted(&mut self, now: SystemTime) -> Wrote {
        let at = milliseconds(now);
        self.limits.last_start = Some(self.limits.last_start.map_or(at, |last| last.max(at)));
        Wrote::LIMITS.and(self.start_moved(now))
    }

    /// Records a second start at `now`, advancing the send bucket too when
    /// `pace` carries a rate (such as a cross-domain hop whose admission
    /// took its `theoretical_start` token beside the Run's own, #1621).
    pub(crate) fn start_noted_with_pace(&mut self, now: SystemTime, pace: Option<Pace>) -> Wrote {
        let wrote = self.start_noted(now);
        let Some(pace) = pace else {
            return wrote;
        };
        let now_ms = milliseconds_from(now);
        let Some(next_send) = pace.take_send(self.pacing.theoretical_send, now_ms) else {
            return wrote;
        };
        self.limits.last_send = Some(
            self.limits
                .last_send
                .map_or(now_ms, |last| last.max(now_ms)),
        );
        self.pacing.theoretical_send = Some(next_send);
        wrote.and(Wrote::PACING)
    }

    /// Takes the next start at or after `now` for a request on the attempt's
    /// own domain key (a redirect hop or a handler's navigation) under
    /// `pace`, whose host's robots.txt asks for `crawl_delay` and, when
    /// freshly fetched, completed at `robots_txt_fetched_at` (#1621):
    /// no sooner than `pace.between_starts` (its delay, its Crawl-delays and
    /// its adaptive delay) after the key's last start or send by any sharing
    /// run and after any fresh robots.txt fetch, and once the key's rate
    /// bucket holds a token. Advances both the admission and send buckets at
    /// that moment so every sharing run's admissions and sends count from it
    /// (ADR 0086). Answers when it is.
    pub(crate) fn start_paced(
        &mut self,
        now: SystemTime,
        crawl_delay: Option<Duration>,
        pace: Pace,
        robots_txt_fetched_at: Option<SystemTime>,
    ) -> (SystemTime, Wrote) {
        let checked = milliseconds(now);
        let now_ms = milliseconds_from(now);
        let spacing = pace.between_starts(self.asked().chain(crawl_delay), self.pacing.latency);
        let delayed = spacing
            .zip(self.limits.last_start.max(self.limits.last_send))
            .map(|(delay, last)| last.saturating_add(duration_milliseconds(delay)))
            .filter(|next| *next > checked);
        let after_robots = spacing.and_then(|spacing| {
            document_waits(robots_txt_fetched_at, spacing, now).map(|after| {
                milliseconds_from(after).saturating_add(duration_milliseconds(spacing))
            })
        });
        let rated = pace
            .rate_waits_until(self.pacing.theoretical_start, checked)
            .max(pace.rate_waits_until(self.pacing.theoretical_send, checked));
        let start = delayed
            .max(after_robots)
            .max(rated)
            .map_or(now_ms, |earliest| earliest.max(now_ms));
        self.take_paced_at(start, pace)
    }

    /// Records a paced start at `start` milliseconds across both admission
    /// and send buckets.
    fn take_paced_at(&mut self, start: i64, pace: Pace) -> (SystemTime, Wrote) {
        self.limits.last_start = Some(self.limits.last_start.map_or(start, |last| last.max(start)));
        self.limits.last_send = Some(self.limits.last_send.map_or(start, |last| last.max(start)));
        let mut wrote = Wrote::LIMITS;
        if let Some((next_start, interval)) = pace.take_start(self.pacing.theoretical_start, start)
        {
            self.pacing.theoretical_start = Some(next_start);
            self.pacing.interval = Some(interval);
            if let Some(next_send) = pace.take_send(self.pacing.theoretical_send, start) {
                self.pacing.theoretical_send = Some(next_send);
            }
            wrote = wrote.and(Wrote::PACING);
        }
        (moment(start), wrote)
    }

    /// Records that the robots.txt at `location` asks for the Crawl-delay
    /// `delay`, or for none, replacing what it asked before; a state that
    /// read its Crawl-delays ([`Parts::CRAWL_DELAYS`]) and holds that one
    /// already writes nothing, so no ask reaches the file.
    pub(crate) fn crawl_delay_asked(&mut self, location: String, delay: Option<Duration>) -> Wrote {
        let before = match delay {
            Some(delay) => self.crawl_delays.insert(location.clone(), delay),
            None => self.crawl_delays.remove(&location),
        };
        Wrote {
            crawl_delay: (before != delay).then_some(location),
            read_an_ask: true,
            ..Wrote::default()
        }
    }

    /// Records that a response arrived `latency` after its request was
    /// sent, into the weighted mean of its latency.
    pub(crate) fn latency_noted(&mut self, latency: Duration) -> Wrote {
        self.pacing.latency = Some(averaged(
            self.pacing.latency,
            duration_milliseconds(latency),
        ));
        Wrote::PACING
    }

    /// Moves the token a request sent at `sent` took to its send: while
    /// either the admission or send bucket is still refilling past `sent`, it
    /// is full again no sooner than one interval after the send, so a start
    /// whose send came after its admission never lets the next admission or
    /// send come sooner than the rate (ADR 0086's starts are sends). It only
    /// ever moves the buckets later.
    pub(crate) fn start_moved(&mut self, sent: SystemTime) -> Wrote {
        let sent = milliseconds_from(sent);
        let Some(interval) = self.pacing.interval else {
            return Wrote::default();
        };
        let shifted = sent.saturating_add(interval);
        let mut wrote = Wrote::default();
        if let Some(theoretical) = self.pacing.theoretical_start
            && theoretical > sent
            && shifted > theoretical
        {
            self.pacing.theoretical_start = Some(shifted);
            wrote = Wrote::PACING;
        }
        if let Some(theoretical) = self.pacing.theoretical_send
            && theoretical > sent
            && shifted > theoretical
        {
            self.pacing.theoretical_send = Some(shifted);
            wrote = Wrote::PACING;
        }
        wrote
    }
}

/// The moment a document after a robots.txt fetched at `after` counts its
/// start from, while that fetch is less than `spacing` before `now`: the
/// document may have been admitted before its Crawl-delay was known.
/// `None` when its admission kept the delay.
fn document_waits(
    after: Option<SystemTime>,
    spacing: Duration,
    now: SystemTime,
) -> Option<SystemTime> {
    after.filter(|after| *after + spacing > now)
}

/// The fetch of the robots.txt copy at a location, in milliseconds, and
/// its domain key's limits: what a document's start after that robots.txt
/// reads ([`DocumentStart::taken`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DocumentStart {
    /// When the copy was fetched, `None` without one or when the attempt
    /// fetched it itself.
    copy_fetched_at: Option<i64>,
    limits: Limits,
}

/// What a document's start after a robots.txt reads: `fetched` when its
/// attempt fetched it, and `spacing` and `now`, which decide whether it
/// reads the key's limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DocumentReads {
    fetched: Option<SystemTime>,
    spacing: Duration,
    now: SystemTime,
}

impl DocumentStart {
    /// Its value for a copy fetched at `copy_fetched_at`: the key's limits,
    /// which `limits` reads, only when its document waits.
    fn read<E>(
        copy_fetched_at: Option<i64>,
        reads: DocumentReads,
        limits: impl FnOnce() -> Result<Limits, E>,
    ) -> Result<Self, E> {
        let limits = match document_waits(
            Self::after(reads.fetched, copy_fetched_at),
            reads.spacing,
            reads.now,
        ) {
            Some(_) => limits()?,
            None => Limits::default(),
        };
        Ok(Self {
            copy_fetched_at,
            limits,
        })
    }

    /// The moment its document counts from: `fetched`, else the copy's
    /// fetch. The copy keeps the millisecond its fetch ended in: it ended
    /// before the next.
    fn after(fetched: Option<SystemTime>, copy_fetched_at: Option<i64>) -> Option<SystemTime> {
        fetched.or_else(|| copy_fetched_at.map(|at| moment(at.saturating_add(1))))
    }

    /// Takes the next start for a document whose attempt read the
    /// robots.txt as `reads` says: while that robots.txt's fetch is less
    /// than `spacing` before `now`, no sooner than `spacing` after that
    /// fetch and after the last start any sharing run took
    /// ([`Limits::start_taken`]); answers when it is. Otherwise its
    /// admission kept the delay: `None`.
    pub(crate) fn taken(&mut self, reads: DocumentReads) -> (Option<SystemTime>, bool) {
        let Some(after) = document_waits(
            Self::after(reads.fetched, self.copy_fetched_at),
            reads.spacing,
            reads.now,
        ) else {
            return (None, false);
        };
        (Some(self.limits.start_taken(after, reads.spacing)), true)
    }
}

impl KeyState for DocumentStart {
    /// The domain key, then the robots.txt's location.
    type Key = (String, String);
    type Reads = DocumentReads;
    /// Whether it took a start.
    type Writes = bool;

    fn load(
        connection: &Connection,
        (key, location): &(String, String),
        reads: DocumentReads,
    ) -> rusqlite::Result<Self> {
        let copy_fetched_at = match reads.fetched {
            Some(_) => None,
            None => robots_txt::stored(connection, location)?.map(|copy| copy.fetched_at),
        };
        Self::read(copy_fetched_at, reads, || Limits::read(connection, key))
    }

    fn save(
        &self,
        connection: &Connection,
        (key, _): &(String, String),
        took: &bool,
    ) -> rusqlite::Result<()> {
        if *took {
            self.limits.write(connection, key)?;
        }
        Ok(())
    }

    fn load_from(
        tables: &MemoryTables,
        (key, location): &(String, String),
        reads: DocumentReads,
    ) -> Self {
        let copy_fetched_at = match reads.fetched {
            Some(_) => None,
            None => robots_txt::kept_in(tables, location).map(|copy| copy.fetched_at),
        };
        let kept = || Ok::<_, std::convert::Infallible>(Domains::limits_in(tables, key));
        match Self::read(copy_fetched_at, reads, kept) {
            Ok(start) => start,
            Err(never) => match never {},
        }
    }

    fn save_to(&self, tables: &mut MemoryTables, (key, _): &(String, String), took: &bool) {
        if *took {
            DomainState::save_limits_to(tables, key, self.limits);
        }
    }

    /// Its domain key's limits are held by that key's Delegation.
    fn delegated_under((key, _): &(String, String)) -> Option<&str> {
        Some(key)
    }

    /// The robots.txt copy is the file's, shared by every engine; the
    /// limits are the Delegation's.
    fn load_delegated(
        connection: &Connection,
        tables: &MemoryTables,
        (key, location): &(String, String),
        reads: DocumentReads,
    ) -> rusqlite::Result<Self> {
        let copy_fetched_at = match reads.fetched {
            Some(_) => None,
            None => robots_txt::stored(connection, location)?.map(|copy| copy.fetched_at),
        };
        Self::read(copy_fetched_at, reads, || {
            Ok(Domains::limits_in(tables, key))
        })
    }
}

/// A domain key's full state together with an optional cached robots.txt
/// fetch timestamp, so [`start_paced`] applies post-robots.txt spacing,
/// `politeness.domain.delay`, Crawl-delays, `politeness.domain.adaptive_delay`
/// and `politeness.domain.rate`/`burst` in one Politeness step (#1621).
#[derive(Clone, Debug, Default)]
pub(crate) struct PacedStart {
    copy_fetched_at: Option<i64>,
    domain: DomainState,
}

impl KeyState for PacedStart {
    /// The domain key and optional robots.txt location.
    type Key = (String, Option<String>);
    /// When the attempt fetched robots.txt itself; `None` reads any stored copy.
    type Reads = Option<SystemTime>;
    type Writes = Wrote;

    fn load(
        connection: &Connection,
        (key, location): &Self::Key,
        fetched: Self::Reads,
    ) -> rusqlite::Result<Self> {
        let copy_fetched_at = match (location, fetched) {
            (Some(location), None) => {
                robots_txt::stored(connection, location)?.map(|copy| copy.fetched_at)
            }
            _ => None,
        };
        let domain = DomainState::load(connection, key, Parts::ALL)?;
        Ok(Self {
            copy_fetched_at,
            domain,
        })
    }

    fn save(
        &self,
        connection: &Connection,
        (key, _): &Self::Key,
        wrote: &Self::Writes,
    ) -> rusqlite::Result<()> {
        self.domain.save(connection, key, wrote)
    }

    fn load_from(tables: &MemoryTables, (key, location): &Self::Key, fetched: Self::Reads) -> Self {
        let copy_fetched_at = match (location, fetched) {
            (Some(location), None) => {
                robots_txt::kept_in(tables, location).map(|copy| copy.fetched_at)
            }
            _ => None,
        };
        let domain = DomainState::load_from(tables, key, Parts::ALL);
        Self {
            copy_fetched_at,
            domain,
        }
    }

    fn save_to(&self, tables: &mut MemoryTables, (key, _): &Self::Key, wrote: &Self::Writes) {
        self.domain.save_to(tables, key, wrote);
    }

    fn delegated_under((key, _): &Self::Key) -> Option<&str> {
        Some(key)
    }

    fn load_delegated(
        connection: &Connection,
        tables: &MemoryTables,
        (key, location): &Self::Key,
        fetched: Self::Reads,
    ) -> rusqlite::Result<Self> {
        let copy_fetched_at = match (location, fetched) {
            (Some(location), None) => {
                robots_txt::stored(connection, location)?.map(|copy| copy.fetched_at)
            }
            _ => None,
        };
        let domain = DomainState::load_from(tables, key, Parts::ALL);
        Ok(Self {
            copy_fetched_at,
            domain,
        })
    }

    const STORE_PART: Option<&'static str> = DomainState::STORE_PART;

    fn store_key((key, _): &Self::Key) -> Option<&str> {
        Some(key)
    }

    fn encode_store(&self) -> Option<Vec<u8>> {
        self.domain.encode_store()
    }

    fn load_store(bytes: Option<&[u8]>, _reads: Self::Reads) -> Option<Self> {
        DomainState::load_store(bytes, Parts::ALL).map(|domain| Self {
            copy_fetched_at: None,
            domain,
        })
    }

    fn encode_store_from(tables: &MemoryTables, (key, _): &Self::Key) -> Option<Vec<u8>> {
        DomainState::encode_store_from(tables, key)
    }

    fn decode_store_into(tables: &mut MemoryTables, (key, _): &Self::Key, bytes: &[u8]) {
        DomainState::decode_store_into(tables, key, bytes);
    }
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

/// A second request under the Permit a request of `key` holds started at
/// `now`, such as its document after its origin's robots.txt or a
/// cross-domain navigation beside the Run's own: every run sharing
/// `politeness` counts its delay from it (ADR 0086). When `pace` carries a
/// rate, its send bucket advances too so sharing runs' sends wait an
/// interval after it (#1621). On a Politeness held in memory it is noted
/// without waiting (#2171).
///
/// # Errors
///
/// When the Politeness file's transaction failed.
///
/// # Cancel safety
///
/// Dropping the future does not withdraw a transaction already queued.
pub async fn started_again(
    politeness: &Politeness,
    key: &str,
    now: SystemTime,
    pace: Option<Pace>,
) -> Result<(), PolitenessError> {
    politeness
        .note(
            key.to_owned(),
            Parts::PACED,
            move |state: &mut DomainState| state.start_noted_with_pace(now, pace),
        )
        .await
}

/// A request of `key` sent now: every run sharing `politeness` counts its
/// delay and its rate's interval from the moment `clock` reads once the
/// file records the send, so a send that waited for the file, which
/// another engine or run held, never counts from before that wait (ADR
/// 0086: a start is its send, the later of the two instants). A crawl
/// request's own send, by a run of `pace`, also waits for its delay after
/// the key's last send by any sharing run, the delay as the key's latency
/// lengthened it meanwhile, and takes a token of the key's sends under its
/// rate, every sharing rated run's together: when either holds it, it
/// records nothing and answers when to ask again, which the caller waits
/// for, so its start is taken when the request goes. An admission that
/// counted from an earlier start therefore never lets a request reach the
/// site within the delay or the interval of one whose send came later than
/// its own admission. Hops and a handler's navigations pass `None`: they
/// wait for nothing here, and their sends still count, on a Politeness
/// held in memory noted without waiting, ahead of any take queued after
/// it (#2171). A crawl request's own send whose grant
/// reserved its moment there goes through [`settled_at_send`] instead.
///
/// # Errors
///
/// When the Politeness file's transaction failed.
///
/// # Cancel safety
///
/// Dropping the future does not withdraw a transaction already queued.
pub async fn started_at_send(
    politeness: &Politeness,
    key: &str,
    clock: Clock,
    pace: Option<Pace>,
) -> Result<Option<SystemTime>, PolitenessError> {
    if pace.is_none() {
        let sent = sent_now(politeness, clock);
        return politeness
            .note(
                key.to_owned(),
                DomainState::send_reads(None),
                move |state: &mut DomainState| {
                    state
                        .send_taken(sent.unwrap_or_else(|| clock.wall()), None)
                        .1
                },
            )
            .await
            .map(|()| None);
    }
    politeness
        .change(
            key.to_owned(),
            DomainState::send_reads(pace.as_ref()),
            move |state: &mut DomainState| state.send_taken(clock.wall(), pace),
        )
        .await
}

/// A crawl request's own send of `key`, now, after it waited for the
/// moment `reserved` its grant reserved on a Politeness held in memory
/// (`DomainState::send_reserved`, #2171): noted without waiting, ahead of
/// any take queued after it, the later of the two kept as the key's last
/// send and the rate's token of the sends moved as late as the send came.
///
/// # Errors
///
/// When the task that holds the Politeness stopped.
///
/// # Cancel safety
///
/// Dropping the future before the note is queued drops it.
pub async fn settled_at_send(
    politeness: &Politeness,
    key: &str,
    clock: Clock,
    reserved: SystemTime,
) -> Result<(), PolitenessError> {
    let sent = sent_now(politeness, clock);
    politeness
        .note(
            key.to_owned(),
            Parts::PACED,
            move |state: &mut DomainState| {
                state.send_settled(sent.unwrap_or_else(|| clock.wall()), reserved)
            },
        )
        .await
}

/// The instant a send noted on `politeness` went, read now when its note
/// runs later on the task that holds a Politeness held in memory, which
/// the page does not wait for (#2171); `None` on the file, whose page
/// sends only once the transaction recorded it, the transaction reading
/// it then.
fn sent_now(politeness: &Politeness, clock: Clock) -> Option<SystemTime> {
    politeness.held_in_memory().then(|| clock.wall())
}

/// Settles a crawl request's own send of `key` whose reserved moment
/// `reserved` has already passed (e.g. after a slow browser launch): when
/// another request sent or reserved after `reserved` and the delay under
/// `pace` has not yet elapsed, records nothing and answers when to ask
/// again; otherwise settles as [`settled_at_send`].
///
/// # Errors
///
/// When the Politeness file's transaction failed.
///
/// # Cancel safety
///
/// Dropping the future does not withdraw a transaction already queued.
pub async fn settle_late_send(
    politeness: &Politeness,
    key: &str,
    clock: Clock,
    reserved: SystemTime,
    pace: Pace,
) -> Result<Option<SystemTime>, PolitenessError> {
    politeness
        .change(
            key.to_owned(),
            Parts::ALL,
            move |state: &mut DomainState| state.send_settled_checked(clock.wall(), reserved, pace),
        )
        .await
}

/// Takes the next paced start of `key` at or after `now`, for every run
/// sharing `politeness`, for a redirect hop or handler navigation on the
/// attempt's own domain key under `pace`, `crawl_delay`, and optional
/// `robots_txt` (`(location, fetched)`) (#1621): obeys post-robots.txt
/// spacing, `politeness.domain.delay`, Crawl-delays,
/// `politeness.domain.adaptive_delay` and `politeness.domain.rate`/`burst` in
/// one Politeness step (ADR 0086, ADR 0140). Answers when it is; the caller
/// waits until then.
///
/// # Errors
///
/// When the Politeness file's transaction failed.
///
/// # Cancel safety
///
/// Dropping the future does not withdraw a transaction already queued.
pub async fn start_paced(
    politeness: &Politeness,
    key: &str,
    now: SystemTime,
    crawl_delay: Option<Duration>,
    pace: Pace,
    robots_txt: Option<(&str, Option<SystemTime>)>,
) -> Result<SystemTime, PolitenessError> {
    let (location, fetched) = match robots_txt {
        Some((location, fetched)) => (Some(location.to_owned()), fetched),
        None => (None, None),
    };
    politeness
        .change(
            (key.to_owned(), location),
            fetched,
            move |state: &mut PacedStart| {
                let after = DocumentStart::after(fetched, state.copy_fetched_at);
                state.domain.start_paced(now, crawl_delay, pace, after)
            },
        )
        .await
}

/// Takes the next start of `key`, for every run sharing `politeness`, for
/// a document whose attempt read the robots.txt at `location` at `now`
/// ([`DocumentStart::taken`]): `spacing` after that robots.txt's fetch,
/// `fetched` when the attempt fetched it, while that fetch is less than
/// `spacing` before, and after the last start any sharing run took. So two
/// runs that read robots.txt at once, before either knew its Crawl-delay,
/// start their documents `spacing` apart, and the site receives neither
/// sooner than `spacing` after the robots.txt request (ADR 0086). Answers
/// when it is, for the caller to wait until then; `None` when the
/// document's admission kept the delay.
///
/// # Errors
///
/// When the Politeness file's transaction failed.
///
/// # Cancel safety
///
/// Dropping the future does not withdraw a transaction already queued.
pub async fn start_after_robots_txt(
    politeness: &Politeness,
    key: &str,
    location: &str,
    fetched: Option<SystemTime>,
    spacing: Duration,
    now: SystemTime,
) -> Result<Option<SystemTime>, PolitenessError> {
    let reads = DocumentReads {
        fetched,
        spacing,
        now,
    };
    politeness
        .change(
            (key.to_owned(), location.to_owned()),
            reads,
            move |state: &mut DocumentStart| state.taken(reads),
        )
        .await
}

/// When the last request of `key` started, by any run sharing
/// `politeness`; `None` before the first.
///
/// # Errors
///
/// When the Politeness file's transaction failed.
///
/// # Cancel safety
///
/// Dropping the future only loses the reading.
pub async fn last_start(
    politeness: &Politeness,
    key: &str,
) -> Result<Option<SystemTime>, PolitenessError> {
    let last = politeness
        .change(key.to_owned(), Parts::LIMITS, |state: &mut DomainState| {
            (state.limits.last_start, Wrote::default())
        })
        .await?;
    Ok(last
        .and_then(|last| u64::try_from(last).ok())
        .map(|last| SystemTime::UNIX_EPOCH + Duration::from_millis(last)))
}

/// The Crawl-delay the robots.txt at each location of `key`'s hosts asks
/// for.
fn crawl_delays(
    connection: &Connection,
    key: &str,
) -> rusqlite::Result<BTreeMap<String, Duration>> {
    let mut statement = connection.prepare_cached(CRAWL_DELAYS)?;
    statement
        .query_map([key], |row| {
            let delay = row.get::<_, i64>(1)?;
            Ok((
                row.get::<_, String>(0)?,
                Duration::from_millis(u64::try_from(delay).unwrap_or(0)),
            ))
        })?
        .collect()
}

/// Records, for every run sharing `politeness`, that the robots.txt at
/// `location` asks the requests of `key` for the Crawl-delay `delay`, or
/// for none (ADR 0086): each such run then waits it between starts on
/// `key`, up to its own `site_preferences.max_crawl_delay`. On a
/// Politeness of its Run's own it is noted without waiting (#2171).
///
/// # Errors
///
/// When the Politeness file's transaction failed.
///
/// # Cancel safety
///
/// Dropping the future does not withdraw a transaction already queued.
pub async fn crawl_delay_read(
    politeness: &Politeness,
    key: &str,
    location: &str,
    delay: Option<Duration>,
) -> Result<(), PolitenessError> {
    let location = location.to_owned();
    politeness
        .note(
            key.to_owned(),
            Parts::CRAWL_DELAYS,
            move |state: &mut DomainState| state.crawl_delay_asked(location, delay),
        )
        .await
}

/// The most asks a Run's [`CrawlDelays`] remembers: past it, one it let go
/// is recorded again by its next read, as every read was before #1899.
const REMEMBERED_ASKS: u64 = 10_000;

/// The Crawl-delays a Run recorded in the Politeness it shares: each read
/// of a robots.txt records what it asks ([`crawl_delay_read`]) only when
/// the Run has not recorded that copy of it already, so a Run's attempts on
/// one host cost the file one transaction a copy, not one each (#1899). A
/// newer copy, fetched by this Run or another, is recorded once this Run
/// reads it, whatever it asks. Clones share what they remember.
#[derive(Clone)]
pub struct CrawlDelays {
    politeness: Politeness,
    /// The copy this Run last recorded for each key and robots.txt
    /// location, at most [`REMEMBERED_ASKS`]: held weakly, so it keeps no
    /// copy the Run let go, and none of its addresses is another copy's.
    recorded: moka::sync::Cache<Asked, Weak<goodfetch_engine::robots_txt::Fetched>>,
}

/// A key and the location of the robots.txt it read, as [`CrawlDelays`]
/// remembers them.
#[derive(Debug, Hash, PartialEq, Eq)]
struct Asked {
    key: Box<str>,
    location: Box<str>,
}

/// An [`Asked`] borrowed for a lookup, so a read of a recorded copy
/// allocates nothing. Its derived hash is the key's, field for field.
#[derive(Hash)]
struct AskedLookup<'a> {
    key: &'a str,
    location: &'a str,
}

impl moka::Equivalent<Asked> for AskedLookup<'_> {
    fn equivalent(&self, asked: &Asked) -> bool {
        self.key == &*asked.key && self.location == &*asked.location
    }
}

impl CrawlDelays {
    /// What a Run records in `politeness`, nothing yet.
    pub fn new(politeness: Politeness) -> Self {
        Self {
            politeness,
            recorded: moka::sync::Cache::new(REMEMBERED_ASKS),
        }
    }

    /// Records that the robots.txt at `location` asks the requests of `key`
    /// for the Crawl-delay `delay`, or for none, as [`crawl_delay_read`]
    /// does, unless this Run recorded the ask of `copy`, the copy `delay`
    /// was read from, already.
    ///
    /// # Errors
    ///
    /// As [`crawl_delay_read`]; the ask is then recorded again by the next
    /// read.
    ///
    /// # Cancel safety
    ///
    /// As [`crawl_delay_read`].
    pub async fn read(
        &self,
        key: &str,
        location: &str,
        copy: &Arc<goodfetch_engine::robots_txt::Fetched>,
        delay: Option<Duration>,
    ) -> Result<(), PolitenessError> {
        let asked = AskedLookup { key, location };
        if self
            .recorded
            .get(&asked)
            .is_some_and(|recorded| std::ptr::eq(recorded.as_ptr(), Arc::as_ptr(copy)))
        {
            return Ok(());
        }
        crawl_delay_read(&self.politeness, key, location, delay).await?;
        self.recorded.insert(
            Asked {
                key: key.into(),
                location: location.into(),
            },
            Arc::downgrade(copy),
        );
        Ok(())
    }
}

/// Records, for every run sharing `politeness`, that a response of `key`
/// arrived `latency` after its request was sent: each run with
/// `politeness.domain.adaptive_delay` on then waits at least the weighted
/// mean of that latency between starts on `key`, up to its own
/// `politeness.backoff.max`. On a Politeness held in memory it is noted
/// without waiting (#2171).
///
/// # Errors
///
/// When the Politeness file's transaction failed.
///
/// # Cancel safety
///
/// Dropping the future does not withdraw a transaction already queued.
pub async fn latency_measured(
    politeness: &Politeness,
    key: &str,
    latency: Duration,
) -> Result<(), PolitenessError> {
    politeness
        .note(
            key.to_owned(),
            Parts::PACING,
            move |state: &mut DomainState| state.latency_noted(latency),
        )
        .await
}

#[cfg(test)]
mod tests;
