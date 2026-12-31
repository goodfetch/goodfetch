//! Async Politeness operations on a domain key (ADRs 0086, 0118 and 0140):
//! post-robots.txt document start spacing ([`DocumentStart`], [`PacedStart`]),
//! send settlement, Crawl-delay recording ([`CrawlDelays`]), and latency
//! measurement against a shared [`Politeness`] handle.

use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::politeness::{KeyState, MemoryTables, Politeness, PolitenessError, moment};
use rusqlite::Connection;

use super::Limits;
use super::pace::Pace;
use super::state::{DomainState, Domains, Parts, Wrote};
use crate::robots_txt;

/// The moment a document after a robots.txt fetched at `after` counts its
/// start from, while that fetch is less than `spacing` before `now`: the
/// document may have been admitted before its Crawl-delay was known.
/// `None` when its admission kept the delay.
pub(super) fn document_waits(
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
    pub(super) fetched: Option<SystemTime>,
    pub(super) spacing: Duration,
    pub(super) now: SystemTime,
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
struct PacedStart {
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
/// 0086: a start is its send, the later of the two instants).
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
/// `spacing` before, and after the last start any sharing run took.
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
