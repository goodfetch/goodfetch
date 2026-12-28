//! Politeness shared on one machine (ADRs 0053, 0060, 0086, 0088 and 0098):
//! the per-user Politeness file, outside the per-major folders, which every
//! engine of the user, of either Product, opens. An engine takes a Permit
//! for each request in flight under a key, such as a domain key, and gives
//! it back once the request ended, each in one SQLite transaction, so the
//! count in flight under a key is every sharing run's together. What a key
//! admits is a rule a Product's composition passes in, such as Foxhound's
//! per-domain cap, delay, backoff and 429 halving, kept in the tables it
//! adds to the file; a Collie engine adds none and touches none.
//!
//! An engine refused for want of room registers its wake endpoint (from
//! `transport`) as a waiter of the key; the engine that gives a Permit of
//! that key back wakes the waiter whose turn it is, whose room is kept for
//! it a moment ([`WAKE_GRACE`]) so a run that did not wait cannot take it
//! first; a waiter woken but still refused, by a stricter cap of its own,
//! passes the wake to the next, so waiters take turns and nothing polls. A wait for a deadline (a delay,
//! a `Retry-After`, a backoff) is a timer the caller sets.
//!
//! A Permit records its Run, run epoch and folder: an engine refused for
//! want of room first reclaims the Permits of each Run whose writer lock is
//! free, or held at a later epoch, as ADR 0041 reclaims slices.
//!
//! The file holds nothing to keep, so it skips `fsync`; it opens through a
//! VFS named by a value (ADR 0060). Its format is of the Usage ledger's
//! family (ADR 0066): its major never changes and newer minors only add. A
//! Run with `politeness.sharing = run` takes its Permits from tables of
//! its own in memory, without SQLite ([`MemoryTables`]), under the same
//! rules, its waiters woken within the engine: it opens nothing and runs
//! no transaction (ADR 0140's `E6.private_transactions`). A crawl's
//! admission holds that Politeness itself ([`OwnPoliteness`]): its takes
//! and give backs wait on no task, and the writes of its pages' tasks are
//! one-way messages its driver runs (#2171). A live Run's
//! [`RunPoliteness`] opens the one it shares on its first ask (ADR 0145).
//!
//! Size: one file's protocol, its Permits, waiters, wakes and reclaim, each
//! in one transaction, and the Run's own Politeness held in memory under
//! the same rules, kept whole so the rules that guard the count in flight
//! under a key change together.

use std::borrow::{Borrow, Cow};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::formats::{Compatibility, POLITENESS_FILE};
use rusqlite::{Connection, OptionalExtension as _};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::sqlite_store::{
    self, Access, Counting, Durability, File, Folder, FullFsync, OpenError, Opening, Schema,
    Synchronous, Wait, WalOnClose,
};
use crate::tasks::TaskOwner;
use crate::transport;
use delegation::FileBackend;

mod coordinator;
mod delegation;
mod live;
mod memory;
pub mod store;
mod store_backend;

pub use live::{
    OnStorageFailures, OnStoreDegraded, RunPoliteness, RunPolitenessParts, SharedPoliteness,
    SharedPolitenessParts,
};
pub use memory::MemoryTables;

/// How many jobs wait for the task that holds a Politeness before their
/// callers wait.
const MAILBOX: usize = 256;

/// How many wakes a subscriber may fall behind; one further behind reads
/// as woken for every key.
const WAKES: usize = 256;

/// How its commits reach the disk: never synced, as it holds nothing to
/// keep.
const DURABILITY: Durability = Durability {
    synchronous: Synchronous::Off,
    opening: Synchronous::Off,
    full_fsync: FullFsync::Off,
    wal_on_close: WalOnClose::Checkpointed,
};

/// How many prepared statements the file's connection keeps: more than
/// the engine and its tables' contributions prepare together, so the
/// connection prepares none twice.
const STATEMENTS: usize = 64;

/// The wake endpoint's name in its folder.
const WAKE_SOCKET: &str = "wake.sock";

/// The endpoint a Politeness file of one Run's own, in memory, names for
/// its waiters: every one is in this engine, woken without a socket.
const IN_MEMORY_ENDPOINT: &str = "in-memory";

/// The engine's own tables, which every Politeness file holds.
const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS permits (
        permit_id INTEGER NOT NULL PRIMARY KEY,
        key TEXT NOT NULL,
        run_id TEXT NOT NULL,
        epoch INTEGER NOT NULL,
        run_folder TEXT NOT NULL,
        engine TEXT NOT NULL,
        taken_at INTEGER NOT NULL
    ) STRICT",
    "CREATE INDEX IF NOT EXISTS permits_by_key ON permits (key)",
    "CREATE TABLE IF NOT EXISTS waiters (
        key TEXT NOT NULL,
        run_id TEXT NOT NULL,
        endpoint TEXT NOT NULL,
        turn INTEGER NOT NULL,
        woken INTEGER NOT NULL,
        woken_at INTEGER NOT NULL,
        PRIMARY KEY (key, run_id)
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS returns (key TEXT NOT NULL PRIMARY KEY, generation INTEGER NOT NULL) STRICT",
    // Each key an engine serves from memory (ADR 0142's Delegation): the
    // Run it names, under its run epoch and folder, whose writer lock tells
    // whether it is live, and the engine's wake endpoint.
    "CREATE TABLE IF NOT EXISTS delegations (
        key TEXT NOT NULL PRIMARY KEY,
        run_id TEXT NOT NULL,
        epoch INTEGER NOT NULL,
        run_folder TEXT NOT NULL,
        engine TEXT NOT NULL,
        endpoint TEXT NOT NULL
    ) STRICT",
];

/// The turn after the last of the waiters of a key, `?1`.
macro_rules! back_of_turns {
    () => {
        "(SELECT coalesce(max(turn), 0) + 1 FROM waiters WHERE key = ?1)"
    };
}

// The engine's own statements, each run on the file's connection.
const STOP_WAITING: &str = "DELETE FROM waiters WHERE run_id = ?1 AND endpoint = ?2";
const GONE_WAITERS: &str = "DELETE FROM waiters WHERE endpoint = ?1";
const IN_FLIGHT: &str = "SELECT count(*) FROM permits WHERE key = ?1";
const GENERATION: &str = "SELECT generation FROM returns WHERE key = ?1";
const NEXT_WAITER: &str =
    "SELECT run_id, endpoint FROM waiters WHERE key = ?1 AND woken < ?2 ORDER BY turn LIMIT 1";
const WAKE_WAITER: &str =
    "UPDATE waiters SET woken = ?3, woken_at = ?4 WHERE key = ?1 AND run_id = ?2";
const KEPT_ROOM: &str = "SELECT count(*) FROM waiters
    WHERE key = ?1 AND run_id != ?2 AND woken > 0 AND woken = ?3 AND woken_at > ?4";
const OTHER_HOLDERS: &str =
    "SELECT DISTINCT run_id, epoch, run_folder FROM permits WHERE key = ?1 AND engine != ?2";
const RECLAIM: &str = "DELETE FROM permits WHERE run_id = ?1 AND epoch = ?2";
const TAKE: &str = "INSERT INTO permits (key, run_id, epoch, run_folder, engine, taken_at)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
const LEAVE_TURNS: &str = "DELETE FROM waiters WHERE key = ?1 AND run_id = ?2";
const WOKEN: &str = "SELECT woken FROM waiters WHERE key = ?1 AND run_id = ?2";
const JOIN_TURNS: &str = concat!(
    "INSERT INTO waiters (key, run_id, endpoint, turn, woken, woken_at) VALUES (?1, ?2, ?3, ",
    back_of_turns!(),
    ", ?4, 0)"
);
const REJOIN_TURNS: &str = concat!(
    "UPDATE waiters SET turn = ",
    back_of_turns!(),
    ", endpoint = ?3, woken_at = 0 WHERE key = ?1 AND run_id = ?2"
);
const GIVE_BACK: &str = "DELETE FROM permits WHERE permit_id = ?1";
const NEXT_GENERATION: &str = "INSERT INTO returns (key, generation) VALUES (?1, 1)
    ON CONFLICT (key) DO UPDATE SET generation = generation + 1
    RETURNING generation";
const DELEGATION: &str =
    "SELECT run_id, epoch, run_folder, engine, endpoint FROM delegations WHERE key = ?1";
const DELEGATE: &str =
    "INSERT OR REPLACE INTO delegations (key, run_id, epoch, run_folder, engine, endpoint)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
const UNDELEGATE: &str = "DELETE FROM delegations WHERE key = ?1";
const REHOLD: &str =
    "UPDATE delegations SET run_id = ?2, epoch = ?3, run_folder = ?4 WHERE key = ?1";
const WAITERS_OF: &str = "SELECT count(*) FROM waiters WHERE key = ?1";

/// The engine's own statements, prepared once when the file opens, so no
/// Permit prepares one (ADR 0140's `E6.opens`).
const PREPARED: &[&str] = &[
    STOP_WAITING,
    GONE_WAITERS,
    IN_FLIGHT,
    GENERATION,
    NEXT_WAITER,
    WAKE_WAITER,
    KEPT_ROOM,
    OTHER_HOLDERS,
    RECLAIM,
    TAKE,
    LEAVE_TURNS,
    WOKEN,
    JOIN_TURNS,
    REJOIN_TURNS,
    GIVE_BACK,
    NEXT_GENERATION,
    DELEGATION,
    DELEGATE,
    UNDELEGATE,
    REHOLD,
    WAITERS_OF,
    delegation::USED_ELSEWHERE,
    delegation::JOIN_AHEAD,
];

/// How many keys one transaction delegates at most; the keys asked for
/// beyond them go into the next (ADR 0142).
const DELEGATIONS_PER_TRANSACTION: usize = 1_000;

/// The tables one contribution adds to the Politeness file: `CREATE TABLE
/// IF NOT EXISTS` and `CREATE INDEX IF NOT EXISTS` statements, run in order
/// when it opens.
#[derive(Clone, Copy, Debug)]
pub struct PolitenessTables {
    /// Who adds them.
    pub name: &'static str,
    /// Their statements.
    pub statements: &'static [&'static str],
    /// The statements its rule runs on the file, prepared once when the
    /// file opens, so no Permit prepares one (ADR 0140's `E6.opens`).
    pub prepared: &'static [&'static str],
}

/// Current reachability and degraded-admission state of the Politeness store
/// (ADR 0053), observed by each live Run that shares the store so it can emit
/// `politeness.store_degraded` on its event stream and record a
/// `politeness_store_degraded` warning in its report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoreDegradedStatus {
    /// Whether the Politeness store is currently unreachable (degraded).
    pub degraded: bool,
    /// Whether `politeness.degraded_max` has elapsed and admission to shared
    /// keys is stopped until the store reconnects.
    pub admission_stopped: bool,
    /// Configured `politeness.degraded_max` window.
    pub degraded_max: std::time::Duration,
    /// Why the Politeness store became unreachable, when `degraded` is `true`.
    pub reason: Option<String>,
}

/// How the Politeness file or store opens.
#[derive(Clone, Debug)]
pub struct PolitenessOptions {
    /// The name of the SQLite VFS it opens through: none in production, the
    /// crash VFS in tests (ADR 0060).
    pub vfs: Option<String>,
    /// Where it counts its opens and transactions, and the robots.txt copy
    /// kept in it its reads and parses (ADR 0140's E6).
    pub work: CountedWork,
    /// Expiry of a Delegation held in the Politeness store (renewed by the
    /// engine's heartbeat every third of this duration).
    pub store_delegation_ttl: std::time::Duration,
    /// Lease duration of a shared Permit in the Politeness store (renewed
    /// while its request stays in flight every third of this duration).
    pub store_permit_lease: std::time::Duration,
    /// Heartbeat TTL in the Politeness store (clamped to `<= store_permit_lease`,
    /// ADR 0053: a heartbeat goes stale no later than a permit's lease expires).
    pub store_heartbeat_ttl: std::time::Duration,
    /// Maximum duration a cut-off engine admits within its last granted share
    /// before stopping admission to shared keys (`politeness.degraded_max`,
    /// 10 minutes by default, ADR 0053).
    pub store_degraded_max: std::time::Duration,
    /// Longest request timeout this engine reports in its Politeness store
    /// heartbeats (ADR 0053).
    pub store_request_timeout: std::time::Duration,
    /// Initial backoff duration before retrying a failed Politeness store
    /// reconnection (doubles up to `store_reconnect_max`, ADR 0053).
    pub store_reconnect_initial: std::time::Duration,
    /// Maximum backoff duration between failed Politeness store reconnection
    /// attempts (derived from `politeness.degraded_max`, ADR 0059).
    pub store_reconnect_max: std::time::Duration,
    /// Minimum tick period of the Politeness store actor loop (derived from
    /// `politeness.degraded_max`, ADR 0059).
    pub store_tick_min: std::time::Duration,
    /// Maximum tick period of the Politeness store actor loop (derived from
    /// `politeness.degraded_max`, ADR 0059).
    pub store_tick_max: std::time::Duration,
    /// How long a Politeness file SQLite statement waits for another
    /// connection's lock (derived from `timeout.hello`, ADR 0059).
    pub busy_timeout: std::time::Duration,
    /// How long freed room is kept for the woken waiter (derived from
    /// `politeness.degraded_max`, ADR 0059).
    pub wake_grace: std::time::Duration,
    /// Optional runtime metrics updated with `goodfetch.politeness.store_degraded`
    /// (ADRs 0050 and 0053).
    pub metrics: Option<crate::metrics::Metrics>,
}

impl Default for PolitenessOptions {
    fn default() -> Self {
        let waits = crate::waits::Waits::catalog_defaults();
        Self {
            vfs: None,
            work: CountedWork::default(),
            store_delegation_ttl: waits.politeness_delegation_ttl,
            store_permit_lease: waits.politeness_permit_lease,
            store_heartbeat_ttl: waits.politeness_heartbeat_ttl,
            store_degraded_max: waits.politeness_degraded_max,
            store_request_timeout: waits.politeness_request_timeout,
            store_reconnect_initial: waits.politeness_reconnect_initial,
            store_reconnect_max: waits.politeness_reconnect_max,
            store_tick_min: waits.politeness_store_tick_min,
            store_tick_max: waits.politeness_store_tick_max,
            busy_timeout: waits.store_busy_short,
            wake_grace: waits.politeness_wake_grace,
            metrics: None,
        }
    }
}

/// Whether a key admits one more request now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// It does.
    Go,
    /// Not before this moment, such as a delay's or a backoff's end, for
    /// the reason it gives.
    Until(SystemTime, Hold),
    /// Not before this moment, the time a site asked for, further away than
    /// the run waits: the request is not sent, and ends (ADR 0118).
    Refused(SystemTime),
    /// Not until a request in flight under it ends.
    Busy,
}

/// Why a key admits nothing before a moment (ADR 0102's wait reasons).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    /// Its last request started less than the delay between starts ago.
    Delay,
    /// It backs off, or waits for the time a site asked for.
    BackOff,
}

/// How a request that held a Permit ended, for its key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// Its key may go on.
    Done,
    /// Its response asked its key to back off, and to wait until the
    /// moment its `Retry-After` names, if any, when that is later.
    BackOff(Option<SystemTime>),
    /// Its response asked its key to wait until this moment, such as a
    /// redirect's `Retry-After`.
    Until(SystemTime),
    /// The site answered that too many requests came, a 429, with the
    /// moment its `Retry-After` names, if any.
    TooManyRequests(Option<SystemTime>),
}

/// The plain values a key keeps in the file, such as a domain key's limits
/// and pacing: what a rule reads and changes, which the storage loads
/// before and saves after, in the transaction that takes or gives back a
/// Permit, or that [`Politeness::change`] runs.
pub trait KeyState: Sized + Send + 'static {
    /// What it is kept under, such as a domain key.
    type Key: ?Sized + Send + Sync + 'static;
    /// Which of its values a change reads; the others load as if never
    /// written.
    type Reads: Copy + Send + 'static;
    /// Which of its values a change wrote, the only ones saved.
    type Writes: Send + 'static;

    /// The values `reads` names, kept under `key` in `connection`.
    ///
    /// # Errors
    ///
    /// When its tables cannot be read.
    fn load(connection: &Connection, key: &Self::Key, reads: Self::Reads)
    -> rusqlite::Result<Self>;

    /// Saves under `key` in `connection` the values `writes` names.
    ///
    /// # Errors
    ///
    /// When its tables cannot be written.
    fn save(
        &self,
        connection: &Connection,
        key: &Self::Key,
        writes: &Self::Writes,
    ) -> rusqlite::Result<()>;

    /// The values `reads` names, kept under `key` in `tables`, the tables
    /// of a Run's own Politeness: as [`load`](KeyState::load) reads them
    /// from a file.
    fn load_from(tables: &MemoryTables, key: &Self::Key, reads: Self::Reads) -> Self;

    /// Saves under `key` in `tables` the values `writes` names, as
    /// [`save`](KeyState::save) writes them to a file.
    fn save_to(&self, tables: &mut MemoryTables, key: &Self::Key, writes: &Self::Writes);

    /// The row a transaction of the file that changes it outside a
    /// Delegation counts on: `E6.transactions` by default.
    const TRANSACTIONS: Row = Row::PolitenessTransactions;

    /// Whether a key's Delegation may hold it in memory (#2172): `false`
    /// by default, so a rule whose state cannot move between the file and
    /// memory ([`delegate`](KeyState::delegate),
    /// [`write_back`](KeyState::write_back)) keeps every Permit in the file.
    const DELEGATES: bool = false;

    /// The key of the Permits whose Delegation holds it, if any: such a
    /// state is changed in memory while its engine holds that Delegation.
    fn delegated_under(_key: &Self::Key) -> Option<&str> {
        None
    }

    /// The values `reads` names, kept under `key` while a Delegation holds
    /// them in `tables`; what the Delegation does not hold is read from
    /// `connection`, outside any transaction.
    ///
    /// # Errors
    ///
    /// When the file's tables cannot be read.
    fn load_delegated(
        _connection: &Connection,
        tables: &MemoryTables,
        key: &Self::Key,
        reads: Self::Reads,
    ) -> rusqlite::Result<Self> {
        Ok(Self::load_from(tables, key, reads))
    }

    /// Whether `writes` names what a site asked for, such as a Crawl-delay:
    /// written to the file as soon as it is learned, even under a
    /// Delegation.
    fn asked(_writes: &Self::Writes) -> bool {
        false
    }

    /// Whether `writes` comes of reading what a site asks, whether the
    /// read changed it or not: no Permit's work, so a transaction of the
    /// file that makes it outside a Delegation counts on
    /// `E6.origin_transactions`, as one that writes it under a Delegation
    /// does (#1899). What [`asked`](KeyState::asked) answers by default.
    fn read_an_ask(writes: &Self::Writes) -> bool {
        Self::asked(writes)
    }

    /// Loads into `tables` everything `connection` keeps under `key`, as a
    /// Delegation of it starts, in the transaction that takes it.
    ///
    /// # Errors
    ///
    /// When its tables cannot be read.
    fn delegate(
        _connection: &Connection,
        _key: &Self::Key,
        _tables: &mut MemoryTables,
    ) -> rusqlite::Result<()> {
        Ok(())
    }

    /// Writes to `connection` everything `tables` keeps under `key`, as a
    /// Delegation of it is given back, or a site's ask is learned.
    ///
    /// # Errors
    ///
    /// When its tables cannot be written.
    fn write_back(
        _tables: &MemoryTables,
        _key: &Self::Key,
        _connection: &Connection,
    ) -> rusqlite::Result<()> {
        Ok(())
    }

    /// Drops from `tables` what they keep under `key`, once its Delegation
    /// was given back.
    fn forget(_tables: &mut MemoryTables, _key: &Self::Key) {}

    /// The field name this state keeps under `:state` in the Politeness
    /// store (Valkey/Redis), or `None` when not stored there.
    const STORE_PART: Option<&'static str> = None;

    /// The Politeness key whose `:state` hash holds this state in the
    /// Politeness store.
    fn store_key(_key: &Self::Key) -> Option<&str> {
        None
    }

    /// Serializes this value for the Politeness store's `:state` hash.
    fn encode_store(&self) -> Option<Vec<u8>> {
        None
    }

    /// Loads this state from bytes stored in the Politeness store's `:state`
    /// hash, or returns its default when absent.
    fn load_store(_bytes: Option<&[u8]>, _reads: Self::Reads) -> Option<Self> {
        None
    }

    /// Serializes what `tables` keep under `key` for the Politeness store.
    fn encode_store_from(_tables: &MemoryTables, _key: &Self::Key) -> Option<Vec<u8>> {
        None
    }

    /// Loads `bytes` from the Politeness store into `tables` under `key`.
    fn decode_store_into(_tables: &mut MemoryTables, _key: &Self::Key, _bytes: &[u8]) {}
}

/// Loads the state kept under `key` in `connection` as `reads` says, runs
/// `change` on it and saves what it wrote: the work of one
/// [`Politeness::change`], in the caller's transaction.
fn changed<S: KeyState, T>(
    connection: &Connection,
    key: &S::Key,
    reads: S::Reads,
    change: impl FnOnce(&mut S) -> (T, S::Writes),
) -> rusqlite::Result<T> {
    let mut state = S::load(connection, key, reads)?;
    let (answer, writes) = change(&mut state);
    state.save(connection, key, &writes)?;
    Ok(answer)
}

/// The step of a Permit's life a rule reads its key's state for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Its take: the admission, again after a reclaim, and the start.
    Take,
    /// Its give back, after its request ended.
    GiveBack,
}

/// What a key admits, which a Product's composition passes in: a pure
/// function of its key's state, which the storage loads before and saves
/// after, in the transaction that takes or gives back a Permit.
pub trait PermitRule: Send + Sync + 'static {
    /// The values it keeps under each key.
    type State: KeyState<Key = str>;

    /// Which of its key's values `step` reads.
    fn reads(&self, step: Step) -> <Self::State as KeyState>::Reads;

    /// Whether a key whose state is `state`, with `in_flight` requests
    /// under it across every sharing run, admits one more at `now`.
    fn admit(&self, state: &Self::State, in_flight: u64, now: SystemTime) -> Verdict;

    /// A request under the key started at `now`; answers what it wrote.
    fn started(
        &self,
        state: &mut Self::State,
        now: SystemTime,
    ) -> <Self::State as KeyState>::Writes;

    /// A request under the key ended at `now` as `ending` says, `in_flight`
    /// others still in flight; answers when the key may go again, if later
    /// than `now` and the run waits for it (`None` also when its requests
    /// are refused until then, [`Verdict::Refused`]), and what it wrote.
    fn ended(
        &self,
        state: &mut Self::State,
        in_flight: u64,
        ending: Ending,
        now: SystemTime,
    ) -> (Option<SystemTime>, <Self::State as KeyState>::Writes);

    /// The moment a crawl request granted at `now` is to be sent, on a
    /// Politeness held in memory (#2171): its send's own waits are kept
    /// and taken in `state` as if it went then, and what that wrote is
    /// answered beside it. Its page's task waits until that moment, sends,
    /// and settles the true instant without waiting again; the Politeness
    /// keeps the later of the two. `None` by default: the rule reserves
    /// nothing, and the send asks the Politeness as it does the file.
    fn reserved(
        &self,
        _state: &mut Self::State,
        _now: SystemTime,
    ) -> Option<(SystemTime, <Self::State as KeyState>::Writes)> {
        None
    }

    /// Whether it may hold a request back on its own settings: `false`
    /// for a rule that neither caps, spaces nor rates its keys, under
    /// which a Run consults no Politeness store and never opens one for
    /// its admission, its gate backing its keys off itself (ADR 0138).
    fn paces(&self) -> bool {
        true
    }

    /// The most requests under a key it admits at once, whatever the
    /// key's state: [`PermitRule::admit`] grants nothing for any state once
    /// `in_flight` reaches it, so a run whose own requests in flight reach
    /// it knows without a take that a take would grant nothing (#1899).
    /// What such a take would answer instead, a back-off or a refusal
    /// before [`Verdict::Busy`], the run learns at its next take, once one
    /// of those requests ends. `None` by default: no such bound.
    fn concurrency(&self) -> Option<u64> {
        None
    }

    /// Effective concurrency cap for `state` (the smaller of the run's own
    /// cap and any learned ceiling). Defaults to [`PermitRule::concurrency`].
    fn effective_cap(&self, _state: &Self::State) -> Option<u64> {
        self.concurrency()
    }

    /// Optional GCRA `(interval, burst)` rate pacing enforced in the
    /// Politeness store on the server's clock.
    fn store_pace(&self) -> Option<(std::time::Duration, u32)> {
        None
    }

    /// Optional minimum spacing (`delay`, `Crawl-delay`, or adaptive delay)
    /// enforced in the Politeness store on the server's clock for `state`.
    fn store_delay(&self, _state: &Self::State) -> Option<std::time::Duration> {
        None
    }

    /// Admission check for a shared Politeness store take, where rate and
    /// delay pacing are enforced on the store server's `TIME` clock rather
    /// than this engine's wall clock (ADRs 0053 and 0059).
    fn store_admit(&self, state: &Self::State, in_flight: u64, now: SystemTime) -> Verdict {
        self.admit(state, in_flight, now)
    }
}

/// A [`PermitRule`] any task may clone and hand to a take or a give back,
/// whatever its state.
#[derive(Clone)]
pub struct SharedRule(Arc<dyn Erased>);

impl SharedRule {
    /// Shares `rule`.
    pub fn new(rule: impl PermitRule) -> Self {
        Self(Arc::new(rule))
    }

    /// [`PermitRule::paces`].
    pub fn paces(&self) -> bool {
        self.0.paces()
    }

    /// [`PermitRule::concurrency`].
    pub fn concurrency(&self) -> Option<u64> {
        self.0.concurrency()
    }
}

impl fmt::Debug for SharedRule {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SharedRule")
            .field("paces", &self.paces())
            .finish_non_exhaustive()
    }
}

/// A [`PermitRule`] with its state's type erased, run in the transaction
/// that takes or gives back a Permit.
trait Erased: Send + Sync {
    fn paces(&self) -> bool;

    fn concurrency(&self) -> Option<u64>;

    /// `take`, whose rule this is, in the file.
    fn taken(
        &self,
        transaction: &Connection,
        context: &Context,
        take: &Take<'_>,
    ) -> rusqlite::Result<(Taken, Option<Turn>)>;

    fn given_back(
        &self,
        transaction: &Connection,
        permit: &Permit,
        ending: Ending,
        now: SystemTime,
    ) -> rusqlite::Result<(Option<SystemTime>, Option<Turn>)>;

    fn recorded_ending(
        &self,
        transaction: &Connection,
        key: &str,
        ending: Ending,
        now: SystemTime,
    ) -> rusqlite::Result<Option<SystemTime>>;

    /// `take`, whose rule this is, in memory.
    fn taken_in_memory(
        &self,
        store: &mut memory::Store,
        tables: &mut MemoryTables,
        take: &Take<'_>,
    ) -> (Taken, Option<Turn>);

    fn given_back_in_memory(
        &self,
        store: &mut memory::Store,
        tables: &mut MemoryTables,
        permit: &Permit,
        ending: Ending,
        now: SystemTime,
    ) -> (Option<SystemTime>, Option<Turn>);

    fn recorded_ending_in_memory(
        &self,
        store: &memory::Store,
        tables: &mut MemoryTables,
        key: &str,
        ending: Ending,
        now: SystemTime,
    ) -> Option<SystemTime>;

    /// [`KeyState::DELEGATES`] of its state.
    fn delegates(&self) -> bool;

    /// [`KeyState::delegate`] of its state.
    fn delegate(
        &self,
        connection: &Connection,
        key: &str,
        tables: &mut MemoryTables,
    ) -> rusqlite::Result<()>;

    /// [`KeyState::write_back`] of its state.
    fn write_back(
        &self,
        tables: &MemoryTables,
        key: &str,
        connection: &Connection,
    ) -> rusqlite::Result<()>;

    /// [`KeyState::forget`] of its state.
    fn forget(&self, tables: &mut MemoryTables, key: &str);

    /// Starts a request under `key` at `now` in the file, with no Permit:
    /// a reclaimed Delegation's holder may have sent one then, so the
    /// next counts its delay from it.
    fn restarted(
        &self,
        transaction: &Connection,
        key: &str,
        now: SystemTime,
    ) -> rusqlite::Result<()>;

    fn store_part(&self) -> Option<&'static str>;

    fn encode_store_from(&self, tables: &MemoryTables, key: &str) -> Option<Vec<u8>>;

    fn decode_store_into(&self, tables: &mut MemoryTables, key: &str, bytes: &[u8]);

    fn store_pace(&self) -> Option<(std::time::Duration, u32)>;

    fn prepare_store_take(
        &self,
        tables: &MemoryTables,
        key: &str,
        stored: Option<&[u8]>,
        in_flight: u64,
        now: SystemTime,
    ) -> (Verdict, Option<u64>, Option<std::time::Duration>);

    fn record_store_granted(
        &self,
        tables: &mut MemoryTables,
        key: &str,
        stored: Option<&[u8]>,
        now: SystemTime,
    );

    fn admit_degraded_store(
        &self,
        tables: &mut MemoryTables,
        key: &str,
        in_flight: u64,
        granted_share: u64,
        max_cap: u64,
        now: SystemTime,
    ) -> Verdict;

    fn ended_store(
        &self,
        tables: &mut MemoryTables,
        key: &str,
        in_flight: u64,
        ending: Ending,
        now: SystemTime,
    ) -> (Option<SystemTime>, Option<Vec<u8>>);
}

impl<R: PermitRule> Erased for R {
    fn paces(&self) -> bool {
        PermitRule::paces(self)
    }

    fn concurrency(&self) -> Option<u64> {
        PermitRule::concurrency(self)
    }

    fn taken(
        &self,
        transaction: &Connection,
        context: &Context,
        take: &Take<'_>,
    ) -> rusqlite::Result<(Taken, Option<Turn>)> {
        taken_in(transaction, context, take, self)
    }

    fn given_back(
        &self,
        transaction: &Connection,
        permit: &Permit,
        ending: Ending,
        now: SystemTime,
    ) -> rusqlite::Result<(Option<SystemTime>, Option<Turn>)> {
        given_back_in(transaction, permit, self, ending, now)
    }

    fn recorded_ending(
        &self,
        transaction: &Connection,
        key: &str,
        ending: Ending,
        now: SystemTime,
    ) -> rusqlite::Result<Option<SystemTime>> {
        recorded_ending_in(transaction, key, self, ending, now)
    }

    fn taken_in_memory(
        &self,
        store: &mut memory::Store,
        tables: &mut MemoryTables,
        take: &Take<'_>,
    ) -> (Taken, Option<Turn>) {
        store.taken(
            tables,
            &take.key,
            &take.holder.run_id,
            take.now,
            take.in_turn,
            self,
        )
    }

    fn given_back_in_memory(
        &self,
        store: &mut memory::Store,
        tables: &mut MemoryTables,
        permit: &Permit,
        ending: Ending,
        now: SystemTime,
    ) -> (Option<SystemTime>, Option<Turn>) {
        store.given_back(tables, permit, self, ending, now)
    }

    fn recorded_ending_in_memory(
        &self,
        store: &memory::Store,
        tables: &mut MemoryTables,
        key: &str,
        ending: Ending,
        now: SystemTime,
    ) -> Option<SystemTime> {
        store.record_ending(tables, key, self, ending, now)
    }

    fn delegates(&self) -> bool {
        R::State::DELEGATES
    }

    fn delegate(
        &self,
        connection: &Connection,
        key: &str,
        tables: &mut MemoryTables,
    ) -> rusqlite::Result<()> {
        R::State::delegate(connection, key, tables)
    }

    fn write_back(
        &self,
        tables: &MemoryTables,
        key: &str,
        connection: &Connection,
    ) -> rusqlite::Result<()> {
        R::State::write_back(tables, key, connection)
    }

    fn forget(&self, tables: &mut MemoryTables, key: &str) {
        R::State::forget(tables, key);
    }

    fn restarted(
        &self,
        transaction: &Connection,
        key: &str,
        now: SystemTime,
    ) -> rusqlite::Result<()> {
        let mut state = R::State::load(transaction, key, self.reads(Step::Take))?;
        let writes = self.started(&mut state, now);
        state.save(transaction, key, &writes)
    }

    fn store_part(&self) -> Option<&'static str> {
        R::State::STORE_PART
    }

    fn encode_store_from(&self, tables: &MemoryTables, key: &str) -> Option<Vec<u8>> {
        R::State::encode_store_from(tables, key)
    }

    fn decode_store_into(&self, tables: &mut MemoryTables, key: &str, bytes: &[u8]) {
        R::State::decode_store_into(tables, key, bytes);
    }

    fn store_pace(&self) -> Option<(std::time::Duration, u32)> {
        PermitRule::store_pace(self)
    }

    fn prepare_store_take(
        &self,
        tables: &MemoryTables,
        key: &str,
        stored: Option<&[u8]>,
        in_flight: u64,
        now: SystemTime,
    ) -> (Verdict, Option<u64>, Option<std::time::Duration>) {
        let reads = self.reads(Step::Take);
        let state = R::State::load_store(stored, reads)
            .unwrap_or_else(|| R::State::load_from(tables, key, reads));
        let cap = self.effective_cap(&state);
        let delay = self.store_delay(&state);
        let verdict = self.store_admit(&state, in_flight, now);
        (verdict, cap, delay)
    }

    fn record_store_granted(
        &self,
        tables: &mut MemoryTables,
        key: &str,
        stored: Option<&[u8]>,
        now: SystemTime,
    ) {
        let reads = self.reads(Step::Take);
        let mut state = R::State::load_store(stored, reads)
            .unwrap_or_else(|| R::State::load_from(tables, key, reads));
        let writes = self.started(&mut state, now);
        state.save_to(tables, key, &writes);
    }

    fn admit_degraded_store(
        &self,
        tables: &mut MemoryTables,
        key: &str,
        in_flight: u64,
        granted_share: u64,
        max_cap: u64,
        now: SystemTime,
    ) -> Verdict {
        let reads = self.reads(Step::Take);
        let mut state = R::State::load_from(tables, key, reads);
        let cap = self.effective_cap(&state);
        if max_cap > 0 {
            let run_cap = cap.unwrap_or(max_cap).min(max_cap);
            let scaled = if run_cap == 0 || granted_share == 0 {
                0
            } else {
                ((granted_share.saturating_mul(run_cap)) / max_cap)
                    .max(1)
                    .min(granted_share)
                    .min(run_cap)
            };
            if in_flight >= scaled {
                return Verdict::Busy;
            }
        }
        let verdict = self.admit(&state, in_flight, now);
        if verdict == Verdict::Go {
            let writes = self.started(&mut state, now);
            state.save_to(tables, key, &writes);
        }
        verdict
    }

    fn ended_store(
        &self,
        tables: &mut MemoryTables,
        key: &str,
        in_flight: u64,
        ending: Ending,
        now: SystemTime,
    ) -> (Option<SystemTime>, Option<Vec<u8>>) {
        let reads = self.reads(Step::GiveBack);
        let mut state = R::State::load_from(tables, key, reads);
        let (ready_at, writes) = self.ended(&mut state, in_flight, ending, now);
        state.save_to(tables, key, &writes);
        let encoded = R::State::encode_store_from(tables, key).or_else(|| state.encode_store());
        (ready_at, encoded)
    }
}

/// The Run that holds a Permit, under its run epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    /// Its Run ID.
    pub run_id: String,
    /// The run epoch it writes under.
    pub epoch: u64,
    /// Its folder, whose writer lock tells whether it is live.
    pub run_folder: PathBuf,
    /// Whether its keys are served from memory through Delegations, its
    /// `politeness.delegation` (ADR 0142); otherwise each of its Permits is
    /// a transaction of the file, unless its engine already holds the key's
    /// Delegation for another Run.
    pub delegates: bool,
}

/// A request's Permit, held while it is in flight.
#[derive(Debug, PartialEq, Eq)]
pub struct Permit {
    id: i64,
    key: String,
    /// The moment its request is to be sent, which its grant reserved
    /// ([`PermitRule::reserved`]).
    send_at: Option<SystemTime>,
    /// Whether its engine's Delegation of its key granted it from memory.
    delegated: bool,
}

impl Permit {
    /// The key it counts under.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The moment its request is to be sent, when its grant reserved one,
    /// on a Politeness held in memory ([`PermitRule::reserved`]).
    pub fn send_at(&self) -> Option<SystemTime> {
        self.send_at
    }
}

/// What a take answered.
#[derive(Debug, PartialEq, Eq)]
pub enum Taken {
    /// The request may go, holding this Permit.
    Granted(Permit),
    /// Not now: try again at this moment, for the reason given, or, when
    /// `None`, once woken, since requests under the key are in flight.
    Wait(Option<(SystemTime, Hold)>),
    /// Not before this moment, further away than the run waits: the request
    /// is not sent (see [`Verdict::Refused`]).
    Refused(SystemTime),
}

/// A wake a waiter of this engine received: its Run may try `key` again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wake {
    /// The waiting Run's ID.
    pub run_id: String,
    /// The key it waits under.
    pub key: String,
}

/// Whether the Run in `folder` that took Permits under `epoch` is gone: its
/// writer lock free, or held at a later epoch. It blocks.
pub type HolderGone = fn(&Path, u64) -> bool;

/// Why the Politeness file did not open, or a take or a give back failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PolitenessError {
    /// SQLite failed; the transaction changed nothing.
    #[error("the Politeness file at `{path}`: {message}")]
    Sqlite {
        /// The file.
        path: PathBuf,
        /// SQLite's message.
        message: String,
    },
    /// The file is of a format version this engine cannot read (ADR 0066).
    #[error("the Politeness file is politeness-file {found}, which this engine cannot read")]
    Format {
        /// The file's version.
        found: String,
        /// What this engine makes of it.
        compatibility: Compatibility,
    },
    /// The OS refused the wake endpoint or its folder.
    #[error("the Politeness file's wake endpoint: {0}")]
    WakeEndpoint(String),
    /// The disk was full or failed an I/O at a transaction (ADR 0122): it
    /// was rolled back, and nothing of it is acknowledged.
    #[error("the Politeness file at `{path}` could not be written to its storage: {message}")]
    Storage {
        /// The file.
        path: PathBuf,
        /// SQLite's message.
        message: String,
    },
    /// The task that holds the Politeness, the file's actor or a Run's
    /// admission, has stopped.
    #[error("the task that holds the Politeness has stopped")]
    Closed,
    /// The Politeness store (Valkey or Redis) failed or refused the engine.
    #[error("the Politeness store: {0}")]
    Store(String),
}

/// What a job sees beside the file.
struct Context {
    path: PathBuf,
    engine: String,
    endpoint: Option<String>,
    holder_gone: HolderGone,
    /// How long freed room is reserved for the woken waiter.
    wake_grace: std::time::Duration,
    /// Where a Run's own Politeness wakes its waiters, all within the
    /// engine; none for the file, whose waiters [`Politeness::wake_turn`]
    /// wakes at their endpoints.
    wakes: Option<broadcast::Sender<Wake>>,
}

impl Context {
    /// Wakes the waiter whose turn it is, of a Run's own Politeness.
    fn wake(&self, turn: Option<Turn>) {
        if let (Some(turn), Some(wakes)) = (turn, &self.wakes) {
            let _ = wakes.send(turn.wake);
        }
    }

    /// `turn` of a waiter of this engine's own, such as one a Delegation's
    /// store in memory answers, to wake at this engine's endpoint.
    fn local(&self, turn: Turn) -> Turn {
        Turn {
            endpoint: self.endpoint.clone().unwrap_or_default(),
            ..turn
        }
    }
}

/// What a Politeness keeps its Permits, waiters and contributions' values
/// in: the per-user file, or a Run's own store in memory.
#[expect(
    clippy::large_enum_variant,
    reason = "one per Politeness actor, built once and moved once into its task"
)]
enum Backend {
    File(FileBackend),
    Memory(memory::Store, MemoryTables),
}

type Job = Box<dyn FnOnce(&mut Backend, &Context) + Send>;

/// What a take does with its holder's place among a key's waiters (ADR
/// 0053's turns).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InTurn {
    /// A take beside a request its holder already sent: a refusal
    /// registers no waiter, and a grant leaves the holder's place as it
    /// was.
    Beside,
    /// A refusal makes its holder a waiter; a grant ends its turn.
    Leaves,
    /// As [`InTurn::Leaves`], but a grant puts its holder at the back of
    /// the turns, for its next request that the grant leaves no room for.
    Keeps,
}

impl InTurn {
    /// Whether the take is its holder's own request, in turn.
    fn waits(self) -> bool {
        self != Self::Beside
    }
}

/// One take of a Permit as it travels from the take family to where it
/// runs, in the file, under a Delegation or in memory: its key, its
/// holder, its rule, its moment and how it waits in turn. A take answered
/// where it is asked borrows them; one a job carries to the task that
/// holds the Politeness owns them, as a take waiting for its group's
/// Delegations does.
struct Take<'a> {
    key: Cow<'a, str>,
    holder: Cow<'a, Holder>,
    rule: Cow<'a, SharedRule>,
    now: SystemTime,
    in_turn: InTurn,
}

impl<'a> Take<'a> {
    /// A take the take family was asked for, `rule` given to it.
    fn asked(
        key: &'a str,
        holder: &'a Holder,
        rule: SharedRule,
        now: SystemTime,
        in_turn: InTurn,
    ) -> Self {
        Self {
            key: Cow::Borrowed(key),
            holder: Cow::Borrowed(holder),
            rule: Cow::Owned(rule),
            now,
            in_turn,
        }
    }

    /// The same take, owning its key, holder and rule.
    fn into_owned(self) -> Take<'static> {
        Take {
            key: Cow::Owned(self.key.into_owned()),
            holder: Cow::Owned(self.holder.into_owned()),
            rule: Cow::Owned(self.rule.into_owned()),
            now: self.now,
            in_turn: self.in_turn,
        }
    }

    /// The take in one transaction of the file, `transaction`.
    fn in_file(
        &self,
        transaction: &Connection,
        context: &Context,
    ) -> rusqlite::Result<(Taken, Option<Turn>)> {
        self.rule.0.taken(transaction, context, self)
    }

    /// The take in memory, in `store` and `tables`.
    fn in_memory(
        &self,
        store: &mut memory::Store,
        tables: &mut MemoryTables,
    ) -> (Taken, Option<Turn>) {
        self.rule.0.taken_in_memory(store, tables, self)
    }
}

/// A waiter whose turn it is, to wake; or, when `recall`, the engine
/// that holds the Delegation of the wake's key, to recall it.
#[derive(Debug)]
struct Turn {
    endpoint: String,
    wake: Wake,
    generation: i64,
    now: SystemTime,
    recall: bool,
}

impl Turn {
    /// The recall of `key`'s Delegation from the engine at `endpoint`,
    /// which another engine's Run waits for (ADR 0142).
    fn recall(endpoint: String, key: &str, run_id: &str, now: SystemTime) -> Self {
        Self {
            endpoint,
            wake: Wake {
                run_id: run_id.to_owned(),
                key: key.to_owned(),
            },
            generation: 0,
            now,
            recall: true,
        }
    }
}

/// What an engine sends the engine that holds a key's Delegation when one
/// of its Runs needs the key (ADR 0142): the holder writes the key's state
/// and its Permits in flight to the file, gives the Delegation back and
/// wakes the key's waiter whose turn it is. It never reads as a [`Wake`],
/// which names a Run.
#[derive(Debug, Serialize, Deserialize)]
struct Recall {
    /// The key whose Delegation is recalled.
    recall: String,
    /// The moment it was asked, in milliseconds since the Unix epoch.
    at: i64,
}

/// The engine's handle on a Politeness, a file or a Run's own held in
/// memory: a handle to the task that holds it, which any task may clone.
#[derive(Clone)]
pub struct Politeness(Arc<Inner>);

enum PolitenessKind {
    Local {
        mailbox: mpsc::Sender<Job>,
        endpoint: Option<String>,
        _wake_folder: Option<tempfile::TempDir>,
        in_memory: bool,
    },
    Store(store_backend::StoreBackend),
}

struct Inner {
    kind: PolitenessKind,
    wakes: broadcast::Sender<Wake>,
    /// The first transaction that met a full disk or an I/O error, as
    /// SQLite named it, once one did (ADR 0122).
    failures: watch::Sender<Option<String>>,
    /// The Politeness store's reachability and degraded-admission state
    /// (ADR 0053).
    degraded: watch::Sender<StoreDegradedStatus>,
    work: CountedWork,
}

impl fmt::Debug for Politeness {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = formatter.debug_struct("Politeness");
        match &self.0.kind {
            PolitenessKind::Local { endpoint, .. } => {
                s.field("endpoint", endpoint);
            }
            PolitenessKind::Store(_) => {
                s.field("backend", &"store");
            }
        }
        s.finish_non_exhaustive()
    }
}

impl Politeness {
    /// Opens the per-user Politeness file at `path`, creating it and the
    /// tables of `tables` when it does not exist, as the engine `engine`
    /// (an ID no other engine of the user holds), with a wake endpoint of
    /// its own; its actor and the endpoint's listener are `owner`'s, and
    /// stop once every handle is dropped and `owner` is cancelled.
    /// `holder_gone` tells a Run whose Permits may be reclaimed.
    ///
    /// # Errors
    ///
    /// `Sqlite` when the file cannot be opened, its tables created or its
    /// statements prepared,
    /// `Format` when it is of a format this engine cannot read,
    /// `WakeEndpoint` when the OS refuses the endpoint.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the file opened closes it again.
    pub async fn open(
        path: PathBuf,
        options: &PolitenessOptions,
        tables: Vec<PolitenessTables>,
        holder_gone: HolderGone,
        engine: String,
        owner: &TaskOwner,
    ) -> Result<Self, PolitenessError> {
        let vfs = options.vfs.clone();
        let opened = path.clone();
        let work = options.work.clone();
        let busy_timeout = options.busy_timeout;
        let wake_grace = options.wake_grace;
        let (connection, folder, (mut listener, endpoint)) = owner
            .blocking(move || -> Result<_, PolitenessError> {
                let connection = open_file(
                    &opened,
                    vfs.as_deref(),
                    busy_timeout,
                    wake_grace,
                    &work,
                    &tables,
                )?;
                let endpoint =
                    |error: std::io::Error| PolitenessError::WakeEndpoint(error.to_string());
                let folder =
                    transport::socket_folder("goodfetch-wake-", WAKE_SOCKET).map_err(endpoint)?;
                let listening =
                    transport::listen_wakes(&folder.path().join(WAKE_SOCKET)).map_err(endpoint)?;
                Ok((connection, folder, listening))
            })
            .await?;
        let (wakes, _) = broadcast::channel(WAKES);
        let woken = wakes.clone();
        let context = Context {
            path,
            engine,
            endpoint: Some(endpoint.clone()),
            holder_gone,
            wake_grace: options.wake_grace,
            wakes: None,
        };
        let (mailbox, jobs) = mpsc::channel::<Job>(MAILBOX);
        serve_on(owner, Backend::File(connection), context, jobs)?;
        let politeness = Self::handle(
            mailbox,
            wakes,
            (Some(endpoint), Some(folder)),
            options.work.clone(),
            false,
        );
        // The listener holds the handle weakly: it answers recalls while a
        // handle lives, and never keeps the actor alive.
        let handle = Arc::downgrade(&politeness.0);
        let cancelled = owner.token().clone();
        owner.spawn(async move {
            loop {
                tokio::select! {
                    () = cancelled.cancelled() => break,
                    message = listener.accept() => match message {
                        Ok(message) => {
                            if let Ok(wake) = serde_json::from_slice::<Wake>(&message) {
                                let _ = woken.send(wake);
                            } else if let Ok(recall) = serde_json::from_slice::<Recall>(&message)
                                && let Some(inner) = handle.upgrade()
                            {
                                Self(inner).recalled(recall.recall, moment(recall.at)).await;
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, "the Politeness file's wake endpoint stopped; waiters fall back on their deadlines");
                            break;
                        }
                    },
                }
            }
        });
        Ok(politeness)
    }

    /// A Politeness of one Run's own, in memory, for a Run with
    /// `politeness.sharing = run`: the same rules, shared with no other
    /// Run, kept as plain values without SQLite, so it opens nothing and
    /// runs no transaction; `options`' VFS is not used. It is held by the
    /// one task that serves it, [`OwnPoliteness`], with no actor of its
    /// own: the handle any task may clone sends that task its jobs (#2171).
    pub fn own(options: &PolitenessOptions) -> (Self, OwnPoliteness) {
        let (wakes, _) = broadcast::channel(WAKES);
        let context = Context {
            path: PathBuf::from(":memory:"),
            engine: String::new(),
            endpoint: Some(IN_MEMORY_ENDPOINT.to_owned()),
            holder_gone: |_, _| false,
            wake_grace: options.wake_grace,
            wakes: Some(wakes.clone()),
        };
        let (mailbox, jobs) = mpsc::channel::<Job>(MAILBOX);
        let handle = Self::handle(
            mailbox,
            wakes,
            (Some(IN_MEMORY_ENDPOINT.to_owned()), None),
            options.work.clone(),
            true,
        );
        let held = OwnPoliteness {
            backend: Backend::Memory(
                memory::Store::with_wake_grace(options.wake_grace),
                MemoryTables::default(),
            ),
            context,
            jobs,
        };
        (handle, held)
    }

    /// A Politeness of one Run's own, in memory, as [`Politeness::own`]
    /// makes it, served by an actor of `owner`'s, for a Run whose driver
    /// holds no admission that would serve it.
    ///
    /// # Errors
    ///
    /// `Sqlite` when `owner` no longer starts tasks.
    pub fn in_memory(
        options: &PolitenessOptions,
        owner: &TaskOwner,
    ) -> Result<Self, PolitenessError> {
        let (politeness, held) = Self::own(options);
        held.serve_on(owner)?;
        Ok(politeness)
    }

    /// Opens a Politeness backed by `store` (Valkey or Redis, ADRs 0053
    /// and 0142), as `engine` (an ID unique to this engine): keys only this
    /// engine uses are served from memory under a Delegation (0 store round
    /// trips) renewed by heartbeat, recalled through pub/sub when another
    /// engine needs the key.
    ///
    /// # Errors
    ///
    /// `Store` when the pub/sub wakes connection cannot be opened.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it resolves cancels opening the pub/sub wake
    /// bus and spawns no actor task.
    pub async fn open_store(
        store: store::PolitenessStore,
        options: &PolitenessOptions,
        engine: String,
        clock: crate::clock::Clock,
        owner: &TaskOwner,
    ) -> Result<Self, PolitenessError> {
        let (wakes, _) = broadcast::channel(WAKES);
        let degraded = watch::Sender::new(StoreDegradedStatus {
            degraded: false,
            admission_stopped: false,
            degraded_max: options.store_degraded_max,
            reason: None,
        });
        let backend = store_backend::StoreBackend::start(
            store,
            options,
            engine,
            clock,
            wakes.clone(),
            degraded.clone(),
            owner,
        )
        .await?;
        Ok(Self(Arc::new(Inner {
            kind: PolitenessKind::Store(backend),
            wakes,
            failures: watch::Sender::new(None),
            degraded,
            work: options.work.clone(),
        })))
    }

    fn handle(
        mailbox: mpsc::Sender<Job>,
        wakes: broadcast::Sender<Wake>,
        (endpoint, wake_folder): (Option<String>, Option<tempfile::TempDir>),
        work: CountedWork,
        in_memory: bool,
    ) -> Self {
        Self(Arc::new(Inner {
            kind: PolitenessKind::Local {
                mailbox,
                endpoint,
                _wake_folder: wake_folder,
                in_memory,
            },
            wakes,
            failures: watch::Sender::new(None),
            degraded: watch::Sender::new(StoreDegradedStatus::default()),
            work,
        }))
    }

    /// Whether it is a Run's own, held in memory, whose
    /// [`notes`](Self::note) its callers do not wait for (#2171); on the
    /// file a note is a transaction its caller waits for.
    pub fn held_in_memory(&self) -> bool {
        matches!(
            self.0.kind,
            PolitenessKind::Local {
                in_memory: true,
                ..
            }
        )
    }

    /// Where the file counts its work, and what keeps its tables counts
    /// theirs (ADR 0140's E6).
    pub fn work(&self) -> &CountedWork {
        &self.0.work
    }

    /// The first transaction of the file that met a full disk or an I/O
    /// error, once one did (ADR 0122): the Runs that take its Permits stop
    /// on it.
    pub fn storage_failures(&self) -> watch::Receiver<Option<String>> {
        self.0.failures.subscribe()
    }

    /// The Politeness store's reachability and degraded-admission state
    /// (ADR 0053): watched by Runs sharing the store to emit
    /// `politeness.store_degraded` events and record `politeness_store_degraded`
    /// warnings.
    pub fn store_degraded(&self) -> watch::Receiver<StoreDegradedStatus> {
        self.0.degraded.subscribe()
    }

    /// The wakes this engine's waiters receive, from the moment it is
    /// called.
    pub fn wakes(&self) -> broadcast::Receiver<Wake> {
        self.0.wakes.subscribe()
    }

    /// Takes a Permit under `key` for `holder` at `now`, in one
    /// transaction, if `rule` admits one more request with the count in
    /// flight under `key` across every sharing run; else answers when to
    /// try again, registering `holder` as a waiter of `key` when only a
    /// request's end can make room. A refusal for want of room first
    /// reclaims the Permits of Runs that are gone. A waiter woken but still
    /// refused passes the wake to the next waiter.
    ///
    /// # Errors
    ///
    /// `Sqlite` when the transaction failed, `Closed` when the task that
    /// holds it stopped.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future does not withdraw a take already queued: it may
    /// still take a Permit, which the holder's Run gives back when it ends,
    /// or another engine reclaims.
    pub async fn take(
        &self,
        key: &str,
        holder: &Holder,
        rule: SharedRule,
        now: SystemTime,
    ) -> Result<Taken, PolitenessError> {
        self.take_in_turn(Take::asked(key, holder, rule, now, InTurn::Leaves))
            .await
    }

    /// Takes a Permit under `key` for `holder` at `now` as [`take`] does,
    /// for a request beside one `holder` already sent, such as a hedge's
    /// second copy (ADRs 0040 and 0086): it never waits in turn, so a
    /// refusal for want of room registers no waiter, and a grant leaves
    /// `holder`'s place among the key's waiters as it was.
    ///
    /// [`take`]: Politeness::take
    ///
    /// # Errors
    ///
    /// As [`Politeness::take`].
    ///
    /// # Cancel safety
    ///
    /// As [`Politeness::take`].
    pub async fn take_beside(
        &self,
        key: &str,
        holder: &Holder,
        rule: SharedRule,
        now: SystemTime,
    ) -> Result<Taken, PolitenessError> {
        let take = Take::asked(key, holder, rule, now, InTurn::Beside);
        if let PolitenessKind::Store(store) = &self.0.kind {
            return store.take(take.into_owned()).await;
        }
        // Its round trip counts on `F3.second_copy_round_trips`, where the
        // second copy takes it.
        let (taken, _) = self.taking(take).await?;
        Ok(taken)
    }

    /// Takes a Permit under `key` for `holder` at `now` as [`take`] does,
    /// for a request whose grant leaves no room for `holder`'s next one
    /// under `key`: a grant puts `holder` at the back of the key's waiters,
    /// as the refused take of that next request would, so the next asks
    /// nothing until a give back wakes it (ADR 0053's turns, #1899).
    ///
    /// [`take`]: Politeness::take
    ///
    /// # Errors
    ///
    /// As [`Politeness::take`].
    ///
    /// # Cancel safety
    ///
    /// As [`Politeness::take`].
    pub async fn take_keeping_turn(
        &self,
        key: &str,
        holder: &Holder,
        rule: SharedRule,
        now: SystemTime,
    ) -> Result<Taken, PolitenessError> {
        self.take_in_turn(Take::asked(key, holder, rule, now, InTurn::Keeps))
            .await
    }

    /// A take of its holder's own request, which its `in_turn` says how it
    /// waits in turn for, waking the waiter whose turn it passes on.
    async fn take_in_turn(&self, take: Take<'_>) -> Result<Taken, PolitenessError> {
        if let PolitenessKind::Store(store) = &self.0.kind {
            return store.take(take.into_owned()).await;
        }
        if self.held_in_memory() {
            self.0.work.count(Row::PolitenessReadRoundTrips);
        }
        let (taken, turn) = self.taking(take).await?;
        if let Some(turn) = turn {
            self.wake_turn(turn).await;
        }
        Ok(taken)
    }

    /// Gives `permit` back at `now` after its request ended as `ending`,
    /// in one transaction with what `rule` makes of that ending, then
    /// wakes the waiter of its key whose turn it is. Answers when its key
    /// may go again, if later than `now`.
    ///
    /// # Errors
    ///
    /// `Sqlite` when the transaction failed, `Closed` when the task that
    /// holds it stopped.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future does not withdraw a give back already queued;
    /// a waiter it would have woken waits for its own deadline.
    pub async fn give_back(
        &self,
        permit: Permit,
        rule: SharedRule,
        ending: Ending,
        now: SystemTime,
    ) -> Result<Option<SystemTime>, PolitenessError> {
        if let PolitenessKind::Store(store) = &self.0.kind {
            return store.give_back(permit, rule, ending, now).await;
        }
        let (ready_at, turn) = self
            .run(move |backend, context| {
                give_back_in(backend, context, &permit, &rule, ending, now)
            })
            .await?;
        if let Some(turn) = turn {
            self.wake_turn(turn).await;
        }
        Ok(ready_at)
    }

    /// Records `ending` on `key` at `now` under `rule` without returning a
    /// Permit or decrementing `in_flight` (ADR 0053; #4851), so every sharing
    /// Run observes a redirected or rewritten answering domain's 429 or
    /// backoff. Answers when `key` may go again, if later than `now`.
    ///
    /// # Errors
    ///
    /// As [`Politeness::give_back`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future does not withdraw a queued write.
    pub async fn record_ending(
        &self,
        key: &str,
        rule: SharedRule,
        ending: Ending,
        now: SystemTime,
    ) -> Result<Option<SystemTime>, PolitenessError> {
        if let PolitenessKind::Store(store) = &self.0.kind {
            return store.record_ending(key.to_owned(), rule, ending, now).await;
        }
        let key = key.to_owned();
        self.run(move |backend, context| {
            record_ending_in(backend, context, &key, &rule, ending, now)
        })
        .await
    }

    /// Withdraws `holder` as a waiter of every key, as its Run stops at
    /// `now`, and gives back the Delegations no running Run of the engine
    /// took a Permit of, waking the waiters whose turn came.
    ///
    /// # Errors
    ///
    /// As [`Politeness::take`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future does not withdraw it once queued.
    pub async fn stop_waiting(
        &self,
        holder: &Holder,
        now: SystemTime,
    ) -> Result<(), PolitenessError> {
        let run_id = holder.run_id.clone();
        if let PolitenessKind::Store(store) = &self.0.kind {
            return store.stop_waiting(run_id, now).await;
        }
        let turns = self
            .run(move |backend, context| match backend {
                Backend::File(file) => file.stop_waiting(context, &run_id, now),
                Backend::Memory(store, _) => {
                    store.stop_waiting(&run_id);
                    Ok(Vec::new())
                }
            })
            .await?;
        for turn in turns {
            self.wake_turn(turn).await;
        }
        Ok(())
    }

    /// Changes the state `S` keeps under `key` in one transaction,
    /// committed when it succeeds and rolled back otherwise: loads what
    /// `reads` names, runs `change` on it and saves what it answers it
    /// wrote, such as a domain key's pacing or Foxhound's
    /// shared robots.txt copy (ADR 0086). Answers what `change` answered.
    ///
    /// # Errors
    ///
    /// `Sqlite` or `Storage` when the transaction failed, `Closed` when the
    /// task that holds it stopped.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future does not withdraw a transaction already queued.
    pub async fn change<S, K, T, F>(
        &self,
        key: K,
        reads: S::Reads,
        change: F,
    ) -> Result<T, PolitenessError>
    where
        S: KeyState,
        K: Borrow<S::Key> + Send + 'static,
        T: Send + 'static,
        F: FnOnce(&mut S) -> (T, S::Writes) + Send + 'static,
    {
        self.change_with(key, reads, change, true).await
    }

    /// Changes the state `S` keeps under `key` as [`Politeness::change`]
    /// does, for a read its caller counts on a row of its own, such as a
    /// robots.txt copy's on `E6.robots_reads`: on a Run's own Politeness
    /// its round trip does not count on `F3.politeness_read_round_trips`
    /// (#2171).
    ///
    /// # Errors
    ///
    /// As [`Politeness::change`].
    ///
    /// # Cancel safety
    ///
    /// As [`Politeness::change`].
    pub async fn change_counted_apart<S, K, T, F>(
        &self,
        key: K,
        reads: S::Reads,
        change: F,
    ) -> Result<T, PolitenessError>
    where
        S: KeyState,
        K: Borrow<S::Key> + Send + 'static,
        T: Send + 'static,
        F: FnOnce(&mut S) -> (T, S::Writes) + Send + 'static,
    {
        self.change_with(key, reads, change, false).await
    }

    async fn change_with<S, K, T, F>(
        &self,
        key: K,
        reads: S::Reads,
        change: F,
        count_round_trip: bool,
    ) -> Result<T, PolitenessError>
    where
        S: KeyState,
        K: Borrow<S::Key> + Send + 'static,
        T: Send + 'static,
        F: FnOnce(&mut S) -> (T, S::Writes) + Send + 'static,
    {
        if let PolitenessKind::Store(store) = &self.0.kind {
            return store.change(key, reads, change).await;
        }
        let job = change_job(key, reads, change);
        if count_round_trip {
            self.run(job).await
        } else {
            self.answered(job).await
        }
    }

    /// Changes the state `S` keeps under `key` as [`Politeness::change`]
    /// does, for a write whose caller needs no answer: on a Run's own
    /// Politeness it is a one-way message, queued ahead of any take or
    /// change queued after it and run by the task that holds it, where it
    /// cannot fail once queued, so the caller never waits on that task
    /// (#2171); on the file it is [`Politeness::change`], awaited.
    ///
    /// # Errors
    ///
    /// `Closed` when the task that holds it stopped, so the change was not
    /// queued; on the file, as
    /// [`Politeness::change`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before the change is queued drops the change.
    pub async fn note<S, K, F>(
        &self,
        key: K,
        reads: S::Reads,
        change: F,
    ) -> Result<(), PolitenessError>
    where
        S: KeyState,
        K: Borrow<S::Key> + Send + 'static,
        F: FnOnce(&mut S) -> S::Writes + Send + 'static,
    {
        let change = move |state: &mut S| ((), change(state));
        if !self.held_in_memory() {
            return self.change(key, reads, change).await;
        }
        self.send(Box::new(move |backend, _| {
            change_in_memory(memory_of(backend).1, key.borrow(), reads, change);
        }))
        .await
    }

    /// Gives `permit` back at `now` as [`Politeness::give_back`] does, for
    /// a caller that needs no answer, such as a second copy's: on a Run's
    /// own Politeness a one-way message that wakes the waiter whose turn it
    /// is where it runs, on the file [`Politeness::give_back`], awaited.
    ///
    /// # Errors
    ///
    /// As [`Politeness::note`].
    ///
    /// # Cancel safety
    ///
    /// As [`Politeness::note`].
    pub async fn note_given_back(
        &self,
        permit: Permit,
        rule: SharedRule,
        ending: Ending,
        now: SystemTime,
    ) -> Result<(), PolitenessError> {
        if !self.held_in_memory() {
            return self.give_back(permit, rule, ending, now).await.map(drop);
        }
        self.send(Box::new(move |backend, context| {
            let (store, tables) = memory_of(backend);
            let (_, turn) = rule
                .0
                .given_back_in_memory(store, tables, &permit, ending, now);
            context.wake(turn);
        }))
        .await
    }

    /// Queues `job`, answering nothing.
    async fn send(&self, job: Job) -> Result<(), PolitenessError> {
        let PolitenessKind::Local { mailbox, .. } = &self.0.kind else {
            return Err(PolitenessError::Closed);
        };
        mailbox.send(job).await.map_err(|_| PolitenessError::Closed)
    }

    /// Runs `work` on the task that holds the Politeness and answers what
    /// it returned: on a Run's own, a round trip that counts on
    /// `F3.politeness_read_round_trips` (#2171).
    async fn run<T, F>(&self, work: F) -> Result<T, PolitenessError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Backend, &Context) -> Result<T, PolitenessError> + Send + 'static,
    {
        if self.held_in_memory() {
            self.0.work.count(Row::PolitenessReadRoundTrips);
        }
        self.answered(work).await
    }

    /// Runs `work` on the task that holds the Politeness and answers what
    /// it returned, its round trip counted by its caller.
    async fn answered<T, F>(&self, work: F) -> Result<T, PolitenessError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Backend, &Context) -> Result<T, PolitenessError> + Send + 'static,
    {
        let (answer, answered) = oneshot::channel();
        let job: Job = Box::new(move |backend, context| {
            let _ = answer.send(work(backend, context));
        });
        self.send(job).await?;
        self.checked(answered).await
    }

    /// Takes a Permit as `take` says, in turn or beside a request already
    /// sent, on the task that holds the Politeness: the file's answers it
    /// once the group of jobs it came in has taken its Delegations, its
    /// round trip counted by its caller.
    async fn taking(&self, take: Take<'_>) -> Result<(Taken, Option<Turn>), PolitenessError> {
        let take = take.into_owned();
        let (answer, answered) = oneshot::channel();
        let job: Job = Box::new(move |backend, context| match backend {
            Backend::File(file) => file.take(context, take, answer),
            Backend::Memory(store, tables) => {
                let _ = answer.send(Ok(take.in_memory(store, tables)));
            }
        });
        self.send(job).await?;
        self.checked(answered).await
    }

    /// Reports a Run's longest request timeout to a store-backed Politeness so
    /// subsequent heartbeats advertise the longest active timeout (ADR 0053).
    pub(super) async fn report_store_timeout(&self, timeout: std::time::Duration) {
        if let PolitenessKind::Store(store) = &self.0.kind {
            store.report_timeout(timeout).await;
        }
    }

    /// The answer `answered` receives; a full disk or an I/O error it
    /// carries is the Politeness's storage failure (ADR 0122).
    async fn checked<T>(
        &self,
        answered: oneshot::Receiver<Result<T, PolitenessError>>,
    ) -> Result<T, PolitenessError> {
        let answer = match &self.0.kind {
            PolitenessKind::Local { mailbox, .. } => tokio::select! {
                biased;
                res = answered => res.map_err(|_| PolitenessError::Closed)?,
                () = mailbox.closed() => return Err(PolitenessError::Closed),
            },
            PolitenessKind::Store(_) => answered.await.map_err(|_| PolitenessError::Closed)?,
        };
        if let Err(PolitenessError::Storage { message, .. }) = &answer {
            tracing::warn!(%message, "a transaction of the Politeness file met a full disk or an I/O error and was rolled back");
            self.0.failures.send_if_modified(|failure| {
                let first = failure.is_none();
                if first {
                    *failure = Some(message.clone());
                }
                first
            });
        }
        answer
    }

    /// Gives back this engine's Delegation of `key`, which another
    /// engine recalled at `now`, and wakes the waiters whose turn came.
    async fn recalled(&self, key: String, now: SystemTime) {
        let turns = self
            .answered(move |backend, context| match backend {
                Backend::File(file) => file.recall(context, &key, now),
                Backend::Memory(_, _) => Ok(Vec::new()),
            })
            .await;
        match turns {
            Ok(turns) => {
                for turn in turns {
                    self.wake_turn(turn).await;
                }
            }
            Err(error) => {
                tracing::warn!(%error, "a recalled Delegation was not given back; the other engine waits for its own deadline");
            }
        }
    }

    /// Wakes the waiter whose turn it is; one whose endpoint is gone loses
    /// its rows, and the next waiter's turn comes.
    async fn wake_turn(&self, mut turn: Turn) {
        if turn.recall {
            let recall = Recall {
                recall: turn.wake.key.clone(),
                at: milliseconds(turn.now),
            };
            let message = serde_json::to_vec(&recall).expect("invariant: a recall encodes");
            match transport::wake(&turn.endpoint, &message).await {
                Ok(()) => {}
                // A holder whose endpoint is gone and whose Run is gone has
                // its Delegation reclaimed by the recaller's next take: it
                // is woken at once rather than at its own deadline. One
                // whose Run is still live keeps its Delegation: taking it
                // would break its hold, so the waiter waits for its deadline.
                Err(error) if transport::is_gone(&error) => {
                    let key = turn.wake.key.clone();
                    let gone = self
                        .run(move |backend, context| {
                            let Backend::File(file) = backend else {
                                return Ok(false);
                            };
                            file.holder_gone(context, &key)
                        })
                        .await;
                    match gone {
                        Ok(true) => {
                            let _ = self.0.wakes.send(turn.wake);
                        }
                        Ok(false) => {
                            tracing::debug!(%error, "a Delegation's live holder was not reached; the waiter waits for its own deadline");
                        }
                        Err(error) => {
                            tracing::warn!(%error, "a recalled Delegation's holder was not read; the waiter waits for its own deadline");
                        }
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, "a Delegation's holder was not reached; the waiter waits for its own deadline");
                }
            }
            return;
        }
        loop {
            let local_endpoint = match &self.0.kind {
                PolitenessKind::Local { endpoint, .. } => endpoint.as_deref(),
                PolitenessKind::Store(_) => None,
            };
            if local_endpoint == Some(turn.endpoint.as_str()) {
                let _ = self.0.wakes.send(turn.wake);
                return;
            }
            let message = serde_json::to_vec(&turn.wake).expect("invariant: a wake encodes");
            match transport::wake(&turn.endpoint, &message).await {
                Ok(()) => return,
                Err(error) if transport::is_gone(&error) => {
                    let gone = turn.endpoint.clone();
                    let key = turn.wake.key.clone();
                    let generation = turn.generation;
                    let now = turn.now;
                    let next = self
                        .run(move |backend, context| {
                            // A Run's own store wakes its waiters within the
                            // engine: none of its endpoints is ever gone.
                            let Backend::File(file) = backend else {
                                return Ok(None);
                            };
                            file.gone_waiters(context, &gone, &key, generation, now)
                        })
                        .await;
                    match next {
                        Ok(Some(next)) => turn = next,
                        Ok(None) => return,
                        Err(error) => {
                            tracing::warn!(%error, "a gone waiter's rows were not removed");
                            return;
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "a waiter of the Politeness file was not woken; it waits for its own deadline");
                    return;
                }
            }
        }
    }
}

/// Loads what `reads` names from `tables`, runs `change`, and saves what it wrote.
fn change_in_memory<S: KeyState, T>(
    tables: &mut MemoryTables,
    key: &S::Key,
    reads: S::Reads,
    change: impl FnOnce(&mut S) -> (T, S::Writes),
) -> T {
    let mut state = S::load_from(tables, key, reads);
    let (answer, writes) = change(&mut state);
    state.save_to(tables, key, &writes);
    answer
}

/// The job that changes the state `S` keeps under `key`, in one
/// transaction on the file ([`Politeness::change`]).
fn change_job<S, K, T, F>(
    key: K,
    reads: S::Reads,
    change: F,
) -> impl FnOnce(&mut Backend, &Context) -> Result<T, PolitenessError> + Send + 'static
where
    S: KeyState,
    K: Borrow<S::Key> + Send + 'static,
    T: Send + 'static,
    F: FnOnce(&mut S) -> (T, S::Writes) + Send + 'static,
{
    move |backend, context| match backend {
        Backend::File(file) => file.change(context, key.borrow(), reads, change),
        Backend::Memory(_, tables) => Ok(change_in_memory(tables, key.borrow(), reads, change)),
    }
}

/// Milliseconds of `wall` since the Unix epoch.
pub fn milliseconds(wall: SystemTime) -> i64 {
    wall.duration_since(UNIX_EPOCH).map_or(0, |since| {
        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
    })
}

/// The moment `milliseconds` after the Unix epoch.
pub fn moment(milliseconds: i64) -> SystemTime {
    UNIX_EPOCH + std::time::Duration::from_millis(u64::try_from(milliseconds).unwrap_or_default())
}

/// The failure of a transaction of the file at `path` on `error`: a full
/// disk or an I/O error as such, after which SQLite may have rolled the
/// whole transaction back, and [`sqlite_store::immediate`] rolls back the
/// rest (ADR 0122).
fn sqlite_error(path: &Path, error: &(dyn std::error::Error + 'static)) -> PolitenessError {
    let storage = error
        .downcast_ref::<rusqlite::Error>()
        .is_some_and(sqlite_store::is_storage);
    if storage {
        PolitenessError::Storage {
            path: path.to_owned(),
            message: error.to_string(),
        }
    } else {
        PolitenessError::Sqlite {
            path: path.to_owned(),
            message: error.to_string(),
        }
    }
}

/// Opens the file, skips `fsync`, creates its tables and prepares its
/// statements; its opening's commits count on `E6.run_transactions`, and
/// each later one on the row its job names.
fn open_file(
    path: &Path,
    vfs: Option<&str>,
    busy_timeout: std::time::Duration,
    wake_grace: std::time::Duration,
    work: &CountedWork,
    tables: &[PolitenessTables],
) -> Result<FileBackend, PolitenessError> {
    let statements = statements(tables);
    File::new(path, vfs)
        .open(&Opening {
            folder: Folder::Make,
            access: Access::Create,
            wait: Wait::Busy(busy_timeout),
            durability: DURABILITY,
            counting: Some(Counting {
                work,
                opens: Some(Row::PolitenessOpens),
                transactions: Row::PolitenessRunTransactions,
                counts_switch: true,
            }),
            schema: Some(Schema {
                format: &POLITENESS_FILE,
                statements: &statements,
            }),
        })
        .map_err(|error| open_failed(path, error))
        .and_then(|connection| {
            prepare_statements(&connection, tables)
                .and_then(|()| delegation::Commits::count(&connection, work))
                .map(|commits| FileBackend::new(connection, commits, work.clone(), wake_grace))
                .map_err(|error| sqlite_error(path, &error))
        })
}

/// Prepares, in `connection`'s cache, the engine's statements and those
/// `tables` name, so no Permit prepares one (ADR 0140's `E6.opens`).
fn prepare_statements(
    connection: &Connection,
    tables: &[PolitenessTables],
) -> rusqlite::Result<()> {
    connection.set_prepared_statement_cache_capacity(STATEMENTS);
    let prepared: Vec<&str> = PREPARED
        .iter()
        .chain(tables.iter().flat_map(|table| table.prepared))
        .copied()
        .collect();
    sqlite_store::prepare_immediate(connection, &prepared)
}

/// The engine's own tables' statements, then each contribution's.
fn statements(tables: &[PolitenessTables]) -> Vec<&[&str]> {
    std::iter::once(SCHEMA)
        .chain(tables.iter().map(|table| table.statements))
        .collect()
}

/// The failure of opening the file at `path` on `error`.
fn open_failed(path: &Path, error: OpenError) -> PolitenessError {
    match error {
        OpenError::Format(refusal) => PolitenessError::Format {
            found: refusal.found,
            compatibility: refusal.compatibility,
        },
        OpenError::Unopened(error) | OpenError::Sqlite(error) => sqlite_error(path, &error),
        OpenError::Folder(error) => sqlite_error(path, &error),
    }
}

/// How many Permits are held under `key`.
fn in_flight(connection: &Connection, key: &str) -> rusqlite::Result<u64> {
    let count: i64 = connection
        .prepare_cached(IN_FLIGHT)?
        .query_row([key], |row| row.get(0))?;
    Ok(u64::try_from(count).unwrap_or_default())
}

/// How many Permits under `key` were given back so far: each give back
/// starts a new generation of wakes.
fn generation(connection: &Connection, key: &str) -> rusqlite::Result<i64> {
    Ok(connection
        .prepare_cached(GENERATION)?
        .query_row([key], |row| row.get(0))
        .optional()?
        .unwrap_or_default())
}

/// The first waiter of `key` in turn not yet woken for `generation`,
/// marked woken for it at `now`.
fn next_turn(
    connection: &Connection,
    key: &str,
    generation: i64,
    now: SystemTime,
) -> rusqlite::Result<Option<Turn>> {
    let next: Option<(String, String)> = connection
        .prepare_cached(NEXT_WAITER)?
        .query_row((key, generation), |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((run_id, endpoint)) = next else {
        return Ok(None);
    };
    connection.prepare_cached(WAKE_WAITER)?.execute((
        key,
        &run_id,
        generation,
        milliseconds(now),
    ))?;
    Ok(Some(Turn {
        endpoint,
        wake: Wake {
            run_id,
            key: key.to_owned(),
        },
        generation,
        now,
        recall: false,
    }))
}

/// How many requests `run_id` counts as in flight under `key` at `now`:
/// the Permits held, and the room kept for another run's waiter woken
/// within `wake_grace` for the latest give back.
fn taken_room(
    connection: &Connection,
    key: &str,
    run_id: &str,
    now: SystemTime,
    wake_grace: std::time::Duration,
) -> rusqlite::Result<u64> {
    let generation = generation(connection, key)?;
    let kept: i64 = connection.prepare_cached(KEPT_ROOM)?.query_row(
        (
            key,
            run_id,
            generation,
            milliseconds(now).saturating_sub(i64::try_from(wake_grace.as_millis()).unwrap_or(0)),
        ),
        |row| row.get(0),
    )?;
    Ok(in_flight(connection, key)? + u64::try_from(kept).unwrap_or_default())
}

/// Deletes the Permits of every other engine's Run that is gone, and
/// answers how many.
fn reclaim(connection: &Connection, context: &Context, key: &str) -> rusqlite::Result<usize> {
    let holders: Vec<(String, i64, String)> = connection
        .prepare_cached(OTHER_HOLDERS)?
        .query_map((key, &context.engine), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut reclaimed = 0;
    for (run_id, epoch, folder) in holders {
        if (context.holder_gone)(Path::new(&folder), u64::try_from(epoch).unwrap_or_default()) {
            tracing::debug!(%run_id, epoch, "the Permits of a gone Run are reclaimed");
            reclaimed += connection
                .prepare_cached(RECLAIM)?
                .execute((&run_id, epoch))?;
        }
    }
    Ok(reclaimed)
}

/// A Politeness of one Run's own, in memory ([`Politeness::own`]), held
/// by the one task that serves it, such as its crawl's loop through the
/// Run's admission: that task takes and gives back its Permits with no
/// message, and runs the jobs the Run's other tasks send it through their
/// handles ([`OwnPoliteness::serve`]), so the Run's Politeness has no actor
/// of its own (#2171).
pub struct OwnPoliteness {
    backend: Backend,
    context: Context,
    jobs: mpsc::Receiver<Job>,
}

impl fmt::Debug for OwnPoliteness {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OwnPoliteness")
            .finish_non_exhaustive()
    }
}

impl OwnPoliteness {
    /// Takes a Permit under `key` for `holder` at `now` as
    /// [`Politeness::take`] does, after every job sent before it, and
    /// wakes the waiter whose turn it is.
    pub fn take(
        &mut self,
        key: &str,
        holder: &Holder,
        rule: &SharedRule,
        now: SystemTime,
    ) -> Taken {
        self.drain();
        let take = Take {
            key: Cow::Borrowed(key),
            holder: Cow::Borrowed(holder),
            rule: Cow::Borrowed(rule),
            now,
            in_turn: InTurn::Leaves,
        };
        let (store, tables) = memory_of(&mut self.backend);
        let (taken, turn) = take.in_memory(store, tables);
        self.context.wake(turn);
        taken
    }

    /// Gives `permit` back at `now` as [`Politeness::give_back`] does,
    /// after every job sent before it; answers when its key may go again,
    /// if later than `now`.
    pub fn give_back(
        &mut self,
        permit: &Permit,
        rule: &SharedRule,
        ending: Ending,
        now: SystemTime,
    ) -> Option<SystemTime> {
        self.drain();
        let (store, tables) = memory_of(&mut self.backend);
        let (ready_at, turn) = rule
            .0
            .given_back_in_memory(store, tables, permit, ending, now);
        self.context.wake(turn);
        ready_at
    }

    /// Records `ending` on `key` at `now` without returning a Permit or
    /// decrementing `in_flight` (ADR 0053; #4851).
    pub fn record_ending(
        &mut self,
        key: &str,
        rule: &SharedRule,
        ending: Ending,
        now: SystemTime,
    ) -> Option<SystemTime> {
        self.drain();
        let (store, tables) = memory_of(&mut self.backend);
        rule.0
            .recorded_ending_in_memory(store, tables, key, ending, now)
    }

    /// Withdraws `holder` as a waiter of every key, as its Run stops.
    pub fn stop_waiting(&mut self, holder: &Holder) {
        self.drain();
        memory_of(&mut self.backend).0.stop_waiting(&holder.run_id);
    }

    /// Runs the next job a handle sent, and every one queued behind it;
    /// pending for ever once no handle is left.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no job.
    pub async fn serve(&mut self) {
        match self.jobs.recv().await {
            Some(job) => {
                job(&mut self.backend, &self.context);
                self.drain();
            }
            None => std::future::pending().await,
        }
    }

    /// Runs every job queued now, in the order they were sent.
    fn drain(&mut self) {
        while let Ok(job) = self.jobs.try_recv() {
            job(&mut self.backend, &self.context);
        }
    }

    /// Serves it from an actor of `owner`'s.
    ///
    /// # Errors
    ///
    /// `Sqlite` when `owner` no longer starts tasks.
    pub fn serve_on(self, owner: &TaskOwner) -> Result<(), PolitenessError> {
        serve_on(owner, self.backend, self.context, self.jobs)
    }
}

/// Serves `backend`'s jobs from an actor of `owner`'s.
fn serve_on(
    owner: &TaskOwner,
    mut backend: Backend,
    context: Context,
    jobs: mpsc::Receiver<Job>,
) -> Result<(), PolitenessError> {
    let failed = context.path.clone();
    owner
        .actor("politeness-file", jobs, move |group: Vec<Job>| {
            for job in group {
                job(&mut backend, &context);
            }
            // The takes of the group that ask for a Delegation are answered
            // together, after it: one transaction takes every Delegation
            // they ask for.
            if let Backend::File(file) = &mut backend {
                file.take_asked_delegations(&context);
            }
        })
        .map_err(|error| sqlite_error(&failed, &error))
}

/// The store and tables of a Run's own Politeness, which only such a Politeness
/// sends jobs that read them.
fn memory_of(backend: &mut Backend) -> (&mut memory::Store, &mut MemoryTables) {
    match backend {
        Backend::Memory(store, tables) => (store, tables),
        Backend::File(_) => {
            unreachable!("invariant: only a Run's own Politeness is held in memory")
        }
    }
}

/// A take's work in the file, in its transaction: the key's state is
/// loaded once, for both admissions and the start, and only what the start
/// wrote is saved. Another engine's live Run holding the key's Delegation
/// makes it wait in turn and recall the Delegation from that engine; one
/// that is gone has it reclaimed first. `rule` is `take`'s, its type known.
fn taken_in<R: PermitRule>(
    transaction: &Connection,
    context: &Context,
    take: &Take<'_>,
    rule: &R,
) -> rusqlite::Result<(Taken, Option<Turn>)> {
    let (key, holder, now, in_turn) = (&*take.key, &*take.holder, take.now, take.in_turn);
    if let Some(holding) = delegation::held_elsewhere(transaction, context, key, rule, now)? {
        let mut recall = None;
        if in_turn.waits()
            && let Some(endpoint) = &context.endpoint
        {
            // The turn a woken waiter would pass on finds the key held
            // too: the holder's give back wakes the waiter in turn.
            wait_in_turn(transaction, key, &holder.run_id, endpoint, now)?;
            recall = Some(Turn::recall(holding, key, &holder.run_id, now));
        }
        return Ok((Taken::Wait(None), recall));
    }
    let taken = |transaction: &Connection| {
        taken_room(transaction, key, &holder.run_id, now, context.wake_grace)
    };
    let in_flight = taken(transaction)?;
    let mut state = R::State::load(transaction, key, rule.reads(Step::Take))?;
    let mut verdict = rule.admit(&state, in_flight, now);
    if verdict == Verdict::Busy && reclaim(transaction, context, key)? > 0 {
        verdict = rule.admit(&state, taken(transaction)?, now);
    }
    let mut turn = None;
    let taken = match verdict {
        Verdict::Go => {
            transaction.prepare_cached(TAKE).and_then(|mut cached| {
                cached.execute((
                    key,
                    &holder.run_id,
                    i64::try_from(holder.epoch).unwrap_or(i64::MAX),
                    holder.run_folder.to_string_lossy(),
                    &context.engine,
                    milliseconds(now),
                ))
            })?;
            let id = transaction.last_insert_rowid();
            let writes = rule.started(&mut state, now);
            state.save(transaction, key, &writes)?;
            if in_turn.waits() {
                transaction
                    .prepare_cached(LEAVE_TURNS)
                    .and_then(|mut cached| cached.execute((key, &holder.run_id)))?;
            }
            if in_turn == InTurn::Keeps
                && let Some(endpoint) = &context.endpoint
            {
                // Out of the turns, it joins at their back, for the next
                // give back to wake in its turn.
                wait_in_turn(transaction, key, &holder.run_id, endpoint, now)?;
            }
            Taken::Granted(Permit {
                id,
                key: key.to_owned(),
                send_at: None,
                delegated: false,
            })
        }
        Verdict::Until(until, hold) => Taken::Wait(Some((until, hold))),
        Verdict::Refused(until) => Taken::Refused(until),
        Verdict::Busy => {
            if in_turn.waits()
                && let Some(endpoint) = &context.endpoint
            {
                turn = wait_in_turn(transaction, key, &holder.run_id, endpoint, now)?;
            }
            Taken::Wait(None)
        }
    };
    Ok((taken, turn))
}

/// Registers `run_id` as a waiter of `key` at `endpoint`. A waiter already
/// woken for the latest give back, and still refused, goes to the back of
/// the turns and passes the wake to the next waiter, whose turn it answers.
fn wait_in_turn(
    connection: &Connection,
    key: &str,
    run_id: &str,
    endpoint: &str,
    now: SystemTime,
) -> rusqlite::Result<Option<Turn>> {
    let generation = generation(connection, key)?;
    let woken: Option<i64> = connection
        .prepare_cached(WOKEN)?
        .query_row((key, run_id), |row| row.get(0))
        .optional()?;
    match woken {
        None => {
            connection
                .prepare_cached(JOIN_TURNS)?
                .execute((key, run_id, endpoint, generation))?;
            Ok(None)
        }
        Some(woken) if woken == generation && generation > 0 => {
            connection
                .prepare_cached(REJOIN_TURNS)?
                .execute((key, run_id, endpoint))?;
            next_turn(connection, key, generation, now)
        }
        Some(_) => Ok(None),
    }
}

fn give_back_in(
    backend: &mut Backend,
    context: &Context,
    permit: &Permit,
    rule: &SharedRule,
    ending: Ending,
    now: SystemTime,
) -> Result<(Option<SystemTime>, Option<Turn>), PolitenessError> {
    match backend {
        Backend::File(file) => file.give_back(context, permit, rule, ending, now),
        Backend::Memory(store, tables) => Ok(rule
            .0
            .given_back_in_memory(store, tables, permit, ending, now)),
    }
}

/// A give back's work in the file, in its transaction.
fn given_back_in<R: PermitRule>(
    transaction: &Connection,
    permit: &Permit,
    rule: &R,
    ending: Ending,
    now: SystemTime,
) -> rusqlite::Result<(Option<SystemTime>, Option<Turn>)> {
    transaction
        .prepare_cached(GIVE_BACK)
        .and_then(|mut cached| cached.execute([permit.id]))?;
    let others = in_flight(transaction, &permit.key)?;
    let mut state = R::State::load(transaction, &permit.key, rule.reads(Step::GiveBack))?;
    let (ready_at, writes) = rule.ended(&mut state, others, ending, now);
    state.save(transaction, &permit.key, &writes)?;
    let generation: i64 = transaction
        .prepare_cached(NEXT_GENERATION)
        .and_then(|mut cached| cached.query_row([&permit.key], |row| row.get(0)))?;
    let turn = next_turn(transaction, &permit.key, generation, now)?;
    Ok((ready_at, turn))
}

fn record_ending_in(
    backend: &mut Backend,
    context: &Context,
    key: &str,
    rule: &SharedRule,
    ending: Ending,
    now: SystemTime,
) -> Result<Option<SystemTime>, PolitenessError> {
    match backend {
        Backend::File(file) => file.record_ending(context, key, rule, ending, now),
        Backend::Memory(store, tables) => Ok(rule
            .0
            .recorded_ending_in_memory(store, tables, key, ending, now)),
    }
}

/// Applies `ending` to `key`'s rule state in the file without deleting a
/// Permit row or decrementing `in_flight`.
fn recorded_ending_in<R: PermitRule>(
    transaction: &Connection,
    key: &str,
    rule: &R,
    ending: Ending,
    now: SystemTime,
) -> rusqlite::Result<Option<SystemTime>> {
    let others = in_flight(transaction, key)?;
    let mut state = R::State::load(transaction, key, rule.reads(Step::GiveBack))?;
    let (ready_at, writes) = rule.ended(&mut state, others, ending, now);
    state.save(transaction, key, &writes)?;
    Ok(ready_at)
}

#[cfg(test)]
mod tests;
