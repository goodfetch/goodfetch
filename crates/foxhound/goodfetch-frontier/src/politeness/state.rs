//! Per-domain Politeness state, SQLite/in-memory/store persistence
//! ([`KeyState`]), and send/start/crawl-delay/latency transitions
//! (ADRs 0086, 0118 and 0142).

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, SystemTime};

use goodfetch_engine::politeness::{KeyState, MemoryTables, milliseconds, moment};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::pace::Pace;
use super::starts::document_waits;
use super::{
    ASK_CRAWL_DELAY, CRAWL_DELAYS, DROP_CRAWL_DELAY, Limits, Pacing, averaged,
    duration_milliseconds, milliseconds_from,
};

/// The parts of a domain key's state a change reads; the others load as if
/// never written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Parts {
    pub(super) limits: bool,
    pub(super) pacing: bool,
    pub(super) crawl_delays: bool,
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
    pub(super) const LIMITS: Self = Self {
        limits: true,
        pacing: false,
        crawl_delay: None,
        read_an_ask: false,
    };
    /// Its pacing.
    pub(super) const PACING: Self = Self {
        limits: false,
        pacing: true,
        crawl_delay: None,
        read_an_ask: false,
    };

    /// What it and `other` wrote.
    pub(super) fn and(self, other: Self) -> Self {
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
    pub(super) limits: Limits,
    pub(super) pacing: Pacing,
    pub(super) crawl_delays: BTreeMap<String, Duration>,
}

/// Typed JSON schema for [`DomainState`] stored in the shared Politeness
/// store (Valkey/Redis).
#[derive(Serialize, Deserialize)]
struct StoredDomainState {
    #[serde(default)]
    ready_at: Option<i64>,
    #[serde(default)]
    backoff: Option<i64>,
    #[serde(default)]
    ceiling: Option<u64>,
    #[serde(default)]
    ceiling_changed_at: Option<i64>,
    #[serde(default)]
    last_start: Option<i64>,
    #[serde(default)]
    last_send: Option<i64>,
    #[serde(default)]
    latency: Option<i64>,
    #[serde(default)]
    theoretical_start: Option<i64>,
    #[serde(default)]
    interval: Option<i64>,
    #[serde(default)]
    theoretical_send: Option<i64>,
    #[serde(default)]
    crawl_delays: BTreeMap<String, i64>,
}

impl StoredDomainState {
    fn from_state(state: &DomainState) -> Self {
        let crawl_delays = state
            .crawl_delays
            .iter()
            .map(|(loc, delay)| (loc.clone(), duration_milliseconds(*delay)))
            .collect();
        Self {
            ready_at: state.limits.ready_at,
            backoff: state.limits.backoff,
            ceiling: state.limits.ceiling,
            ceiling_changed_at: state.limits.ceiling_changed_at,
            last_start: state.limits.last_start,
            last_send: state.limits.last_send,
            latency: state.pacing.latency,
            theoretical_start: state.pacing.theoretical_start,
            interval: state.pacing.interval,
            theoretical_send: state.pacing.theoretical_send,
            crawl_delays,
        }
    }

    fn into_state(self) -> DomainState {
        let crawl_delays = self
            .crawl_delays
            .into_iter()
            .filter_map(|(loc, ms)| {
                u64::try_from(ms)
                    .ok()
                    .map(|ms| (loc, Duration::from_millis(ms)))
            })
            .collect();
        DomainState {
            limits: Limits {
                ready_at: self.ready_at,
                backoff: self.backoff,
                ceiling: self.ceiling,
                ceiling_changed_at: self.ceiling_changed_at,
                last_start: self.last_start,
                last_send: self.last_send,
            },
            pacing: Pacing {
                latency: self.latency,
                theoretical_start: self.theoretical_start,
                interval: self.interval,
                theoretical_send: self.theoretical_send,
            },
            crawl_delays,
        }
    }
}

/// The domain keys' states a Run's own Politeness keeps in memory, by key.
#[derive(Default)]
pub(super) struct Domains(HashMap<String, DomainState>);

impl Domains {
    /// The state kept under `key`, or none yet.
    pub(super) fn of<'a>(tables: &'a MemoryTables, key: &str) -> Option<&'a DomainState> {
        tables.get::<Self>().and_then(|domains| domains.0.get(key))
    }

    /// The limits kept under `key`, or the defaults.
    pub(super) fn limits_in(tables: &MemoryTables, key: &str) -> Limits {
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
        match serde_json::to_vec(&StoredDomainState::from_state(self)) {
            Ok(bytes) => Some(bytes),
            Err(error) => {
                tracing::warn!(%error, "failed to serialize domain_state for Politeness store");
                None
            }
        }
    }

    fn load_store(bytes: Option<&[u8]>, reads: Parts) -> Option<Self> {
        let kept = bytes.and_then(Self::decode_store_bytes).unwrap_or_default();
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
        if let Some(state) = Self::decode_store_bytes(bytes) {
            tables.get_mut::<Domains>().0.insert(key.to_owned(), state);
        }
    }
}

impl DomainState {
    fn decode_store_bytes(bytes: &[u8]) -> Option<Self> {
        match serde_json::from_slice::<StoredDomainState>(bytes) {
            Ok(stored) => Some(stored.into_state()),
            Err(error) => {
                tracing::warn!(
                    %error,
                    bytes = bytes.len(),
                    "ignoring malformed domain_state entry in Politeness store"
                );
                None
            }
        }
    }

    /// Saves `limits` for `key` into the in-memory `Domains` table.
    pub(super) fn save_limits_to(tables: &mut MemoryTables, key: &str, limits: Limits) {
        Self {
            limits,
            ..Self::default()
        }
        .save_to(tables, key, &Wrote::LIMITS);
    }

    /// The Crawl-delays the robots.txt of its hosts ask for.
    pub(super) fn asked(&self) -> impl Iterator<Item = Duration> + '_ {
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
    /// ([`send_taken`](Self::send_taken)).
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
    /// reserved after `reserved` first.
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
    /// own domain key under `pace`, whose host's robots.txt asks for
    /// `crawl_delay` and, when freshly fetched, completed at
    /// `robots_txt_fetched_at` (#1621).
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

    /// Moves the token a request sent at `sent` took to its send.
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
