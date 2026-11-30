//! A crawl's pace on a domain key (spec #582's Settings): its delay
//! between starts, which a Crawl-delay and the adaptive delay lengthen, and
//! its rate, a token bucket every sharing run's starts draw on; its
//! admissions wait for both, and its crawl requests' own sends wait for
//! both again.

use std::time::Duration;

use goodfetch_engine::settings::Resolved;
use goodfetch_protocol::foxhound::settings::{
    POLITENESS_BACKOFF_MAX, POLITENESS_DOMAIN_ADAPTIVE_DELAY, POLITENESS_DOMAIN_BURST,
    POLITENESS_DOMAIN_DELAY, POLITENESS_DOMAIN_RATE, SITE_PREFERENCES_MAX_CRAWL_DELAY,
    SITE_PREFERENCES_RESPECT_ROBOTS_TXT,
};

use super::{Pacing, duration_milliseconds};

/// Minimum overshoot before a reserved send with only dynamic pacing
/// (`politeness.domain.adaptive_delay` or robots.txt `Crawl-delay`) escalates
/// from the one-way `settled_at_send` fast path to a synchronous
/// `settle_late_send` check: absorbs normal execution and timer wake-up jitter
/// on real clocks (#2171) while still catching material stalls such as a slow
/// browser launch.
const DYNAMIC_OVERTAKE_GRACE: Duration = Duration::from_millis(50);

/// A crawl's pacing of its starts on a domain key under its own settings:
/// its delay between starts and its rate, which its admissions wait for
/// and its crawl requests' own sends wait for again
/// ([`started_at_send`](super::started_at_send)).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pace {
    /// `politeness.domain.delay`; `None` for none.
    delay: Option<Duration>,
    /// `site_preferences.max_crawl_delay`; `None` while
    /// `site_preferences.respect_robots_txt` is off, which waits for no
    /// Crawl-delay.
    max_crawl_delay: Option<Duration>,
    /// `politeness.backoff.max`, which caps the latency's mean, while
    /// `politeness.domain.adaptive_delay` is on; `None` while it is off.
    adaptive_max: Option<Duration>,
    /// `politeness.domain.rate` and `politeness.domain.burst`.
    rate: Option<Rate>,
}

impl Pace {
    /// The pace `settings` give a crawl.
    pub fn of(settings: &Resolved) -> Self {
        Self {
            delay: settings
                .get::<Option<Duration>>(&POLITENESS_DOMAIN_DELAY)
                .filter(|delay| !delay.is_zero()),
            max_crawl_delay: settings
                .get::<bool>(&SITE_PREFERENCES_RESPECT_ROBOTS_TXT)
                .then(|| settings.get(&SITE_PREFERENCES_MAX_CRAWL_DELAY)),
            adaptive_max: settings
                .get::<bool>(&POLITENESS_DOMAIN_ADAPTIVE_DELAY)
                .then(|| settings.get(&POLITENESS_BACKOFF_MAX)),
            rate: Rate::of(settings),
        }
    }

    /// Whether it may hold a start back: a delay, a Crawl-delay waited
    /// out, the adaptive delay or a rate.
    pub(crate) fn paces(&self) -> bool {
        self.delay.is_some()
            || self.max_crawl_delay.is_some_and(|max| !max.is_zero())
            || self.adaptive_max.is_some()
            || self.rate.is_some()
    }

    /// Whether a per-domain rate (`politeness.domain.rate`) is set.
    pub fn is_rated(&self) -> bool {
        self.rate.is_some()
    }

    /// Earliest lateness after a reserved send at which another request under
    /// this pace could have overtaken the reservation and require this send to
    /// wait; `None` when this pace cannot hold a send back (#2171, #1621).
    pub fn overtake_threshold(&self) -> Option<Duration> {
        let interval = self
            .rate
            .map(|rate| Duration::from_millis(u64::try_from(rate.interval).unwrap_or(u64::MAX)));
        let single_burst = self.rate.is_some_and(|rate| rate.burst == 1);
        let dynamic =
            self.adaptive_max.is_some() || self.max_crawl_delay.is_some_and(|max| !max.is_zero());
        match (self.delay, interval) {
            // Static delay + burst == 1 rate: admission waits max(delay, interval).
            (Some(delay), Some(interval)) if single_burst => Some(delay.max(interval)),
            // Static delay with burst > 1 or no rate: next request waits at least
            // delay (Crawl-delay / adaptive can only lengthen it).
            (Some(delay), _) => Some(delay),
            // Rate only with burst == 1: admission waits at least interval
            // (Crawl-delay / adaptive can only lengthen it).
            (None, Some(interval)) if single_burst => Some(interval),
            // Rate with burst > 1: without dynamic delay, concurrent burst
            // siblings never hold this send until `interval` elapses; with
            // dynamic delay, a sibling could send after a Crawl-delay or
            // adaptive delay.
            (None, Some(interval)) => Some(if dynamic {
                DYNAMIC_OVERTAKE_GRACE.min(interval)
            } else {
                interval
            }),
            // No static delay or rate: only dynamic Crawl-delay / adaptive delay.
            (None, None) => dynamic.then_some(DYNAMIC_OVERTAKE_GRACE),
        }
    }

    /// The delay between starts on a domain key whose hosts ask for
    /// `crawl_delays` (ADR 0086) and whose responses' latency averages
    /// `latency` milliseconds: the longest of `politeness.domain.delay`,
    /// each Crawl-delay up to `site_preferences.max_crawl_delay`, so a
    /// shorter one never shortens it and a longer one never raises it, and,
    /// with the adaptive delay on, that latency up to
    /// `politeness.backoff.max`; `None` for no wait.
    pub(super) fn between_starts(
        &self,
        crawl_delays: impl IntoIterator<Item = Duration>,
        latency: Option<i64>,
    ) -> Option<Duration> {
        let honoured = self
            .max_crawl_delay
            .and_then(|max| crawl_delays.into_iter().filter(|asked| *asked <= max).max());
        let adaptive = self.adaptive_max.zip(latency).map(|(max, latency)| {
            Duration::from_millis(u64::try_from(latency).unwrap_or_default()).min(max)
        });
        self.delay
            .max(honoured)
            .max(adaptive)
            .filter(|delay| !delay.is_zero())
    }

    /// The moment a send at `now` waits for under this pace's delay alone
    /// (`between_starts` after `last_send`); `None` when no delay holds it.
    pub(super) fn delay_waits_until(
        &self,
        last_send: Option<i64>,
        pacing: &Pacing,
        crawl_delays: impl IntoIterator<Item = Duration>,
        now: i64,
    ) -> Option<i64> {
        self.between_starts(crawl_delays, pacing.latency)
            .zip(last_send)
            .map(|(delay, last_send)| last_send.saturating_add(duration_milliseconds(delay)))
            .filter(|next| *next > now)
    }

    /// The moment a crawl request's own send at `now` waits for on a key
    /// whose last send was `last_send`, whose pacing is `pacing`, and whose
    /// hosts ask for `crawl_delays`: its delay after the key's last send, as
    /// the key's latency now lengthens it, and its rate's token of the key's
    /// sends; `None` when it may go. `now` is the whole millisecond the send
    /// falls in, rounded down: the key's last send and theoretical send are
    /// kept rounded up, so the send then never goes sooner than either allows.
    pub(super) fn send_waits_until(
        &self,
        last_send: Option<i64>,
        pacing: &Pacing,
        crawl_delays: impl IntoIterator<Item = Duration>,
        now: i64,
    ) -> Option<i64> {
        let delayed = self.delay_waits_until(last_send, pacing, crawl_delays, now);
        let rated = self
            .rate
            .and_then(|rate| rate.waits_until(pacing.theoretical_send, now));
        delayed.max(rated)
    }

    /// The rate token interval in milliseconds; `None` when no rate is set.
    pub(super) fn rate_interval_ms(&self) -> Option<i64> {
        self.rate.map(|rate| rate.interval)
    }

    /// The moment a start at `now` waits for under this pace's rate token
    /// bucket whose theoretical start is `theoretical_start`; `None` when
    /// no rate is set or a token is available.
    pub(super) fn rate_waits_until(&self, theoretical_start: Option<i64>, now: i64) -> Option<i64> {
        self.rate
            .and_then(|rate| rate.waits_until(theoretical_start, now))
    }

    /// The next theoretical send after a send at `now` takes a rate token;
    /// `None` when no rate is set.
    pub(super) fn take_send(&self, theoretical_send: Option<i64>, now: i64) -> Option<i64> {
        self.rate.map(|rate| rate.taken(theoretical_send, now))
    }

    /// The next theoretical start and token interval after a start at `now`
    /// takes a rate token; `None` when no rate is set.
    pub(super) fn take_start(
        &self,
        theoretical_start: Option<i64>,
        now: i64,
    ) -> Option<(i64, i64)> {
        self.rate
            .map(|rate| (rate.taken(theoretical_start, now), rate.interval))
    }

    /// The token interval and burst allowance for a store-backed permit
    /// bucket; `None` when no rate is set.
    pub(super) fn store_pace(&self) -> Option<(Duration, u32)> {
        self.rate.map(|rate| {
            let interval = Duration::from_millis(u64::try_from(rate.interval).unwrap_or(1).max(1));
            let burst = u32::try_from(rate.burst.saturating_sub(1)).unwrap_or(u32::MAX);
            (interval, burst)
        })
    }
}

/// A run's per-domain rate: a token bucket of `burst` tokens, one coming
/// back every `interval`, as GCRA keeps it, one theoretical start per key
/// for the admissions and one for the sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rate {
    /// A minute divided by `politeness.domain.rate`, rounded up to the
    /// millisecond so the rate is never exceeded.
    interval: i64,
    /// `politeness.domain.burst`, at least 1.
    burst: u64,
}

impl Rate {
    /// The rate `settings` give a crawl; `None` without
    /// `politeness.domain.rate`, or with one of 0.
    fn of(settings: &Resolved) -> Option<Self> {
        Self::per_minute(
            settings.get::<Option<u64>>(&POLITENESS_DOMAIN_RATE)?,
            settings.get(&POLITENESS_DOMAIN_BURST),
        )
    }

    /// `rate` requests a minute in bursts of `burst`, a burst of 0 read as
    /// 1; `None` for a rate of 0.
    fn per_minute(rate: u64, burst: u64) -> Option<Self> {
        (rate > 0).then(|| Self {
            interval: i64::try_from(60_000_u64.div_ceil(rate)).unwrap_or(i64::MAX),
            burst: burst.max(1),
        })
    }

    /// The moment a start at `now` must wait for, when the bucket whose
    /// theoretical start is `theoretical` holds no token; `None` when one
    /// is there.
    fn waits_until(&self, theoretical: Option<i64>, now: i64) -> Option<i64> {
        let tolerance = self
            .interval
            .saturating_mul(i64::try_from(self.burst - 1).unwrap_or(i64::MAX));
        theoretical
            .map(|theoretical| theoretical.saturating_sub(tolerance))
            .filter(|earliest| *earliest > now)
    }

    /// The theoretical start after a start at `now` took a token.
    fn taken(&self, theoretical: Option<i64>, now: i64) -> i64 {
        theoretical
            .map_or(now, |theoretical| theoretical.max(now))
            .saturating_add(self.interval)
    }
}
