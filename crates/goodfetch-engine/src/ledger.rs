//! The Usage ledger (ADRs 0041, 0045, 0060 and 0098): one per-user SQLite
//! file in Goodfetch home, outside the per-major folders, which every engine
//! of the user opens, whatever its major or Product. It holds the Limits
//! across runs as generic rows, the Slices runs take against them, the
//! Usage charged and the Limits a program gave each Run when it began. A
//! run takes a Slice in one transaction, sized by [`slice_size`]; it
//! charges what it uses against its Slices and takes another when they run
//! out; it gives back what is left of them when it ends. An engine that
//! opens the ledger reclaims each Slice whose run's writer lock is free or
//! held at a later run epoch, charging the Usage the run journaled under
//! the Slice's epoch, or the whole Slice, marked for review, when the run's
//! state cannot be read.
//!
//! The file opens through a VFS named by a value, none in production, the
//! crash VFS in tests, and is of the Usage ledger's family: its major never
//! changes, a newer minor only adds rows, tables and columns, and a row this
//! engine cannot evaluate is kept untouched. Each transition the slices and
//! reclaim model names (`test-support/models/slices/`) is a `tracing` event
//! under this module's target.
//!
//! Its calls block: callers run them under their owner's blocking policy.
//! Each call opens the file for itself, but a run's [`Charging`] keeps the
//! connection its first call opens, each statement prepared once on it, so
//! a run's reads of the Limits, the Slices it takes and its give-back open
//! the file once (#1886). A run holds its Limits in memory between the
//! ledger's own changes (ADR 0140, #1888): every [`Ledger`] of the process
//! on one path counts the changes any of them makes to its Limits, and a
//! run whose count moved reads them again at its next charge.
//!
//! Size: one concern, every statement of the one ledger file, so its
//! transactions read side by side.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_counted_work::{CountedWork, Row as CountedRow};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::formats::{Compatibility, USAGE_LEDGER};
use goodfetch_protocol::group::{
    BackupReportedUsage, BackupRunLimit, BackupSlice, BackupSliceState, BackupUsageLedger,
    GROUP_REDIRECT_SCOPE, GroupRedirectRow, JournaledUsageReport,
};
use goodfetch_protocol::run::LimitSetter;
use goodfetch_protocol::run::{LimitScope, Period, PeriodLength, ReachedLimit};
use goodfetch_protocol::usage::{Limit, LimitUsage};
use jiff::Timestamp;
use rusqlite::{Connection, Row};

pub use self::authority::{
    PeerLedgerClient, RedirectClient, Refusal, SliceAuthority, check_redirect_heartbeat,
    from_wire_holder, from_wire_limit, from_wire_sizing, from_wire_slice, is_group_redirect,
    parse_redirect, to_wire_holder, to_wire_limit, to_wire_sizing,
};
use self::changes::Changes;
pub use self::charging::{
    Allowance, Change, ChargeError, Charged, Charging, Counted, PluginUnitOutcome,
    PluginUnitReservation, PluginUnitReserve, Reservation, RunCharging, UnjournaledCharges, Unmade,
    plugin_unit_price_part, plugin_unit_qty_part,
};
pub(crate) use self::charging::{ChargingParts, CrossingsNotifier, StorageFailed};
pub use self::period::{PeriodBounds, bounds};
pub use self::run_limits::Given;
pub use self::sizing::{SliceSizing, slice_size};
pub use self::standing::{Placement, standing};
pub use self::temporary::{temporary_filesystem, temporary_in};
use crate::sqlite_store::{
    self, Access, Counting, Durability, File, Folder, OpenError, Opening, Schema, Wait, immediate,
};

/// The target of the `tracing` events that name the slices and reclaim
/// model's transitions (`test-support/models/slices/`), each with its
/// `transition` and the model's variables as fields.
pub const TARGET: &str = "goodfetch::ledger";

/// How many prepared statements a connection keeps: more than the ledger
/// has, so a kept connection prepares none twice.
const STATEMENTS: usize = 32;

/// The tables of this version. A newer minor only adds tables and columns,
/// each column with a default, so these statements keep working on its
/// files.
const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS limits (
        limit_id INTEGER PRIMARY KEY,
        scope_kind TEXT NOT NULL,
        scope_id TEXT NOT NULL,
        usage_kind TEXT NOT NULL,
        currency TEXT,
        period TEXT,
        time_zone TEXT,
        amount INTEGER NOT NULL,
        must_understand INTEGER NOT NULL,
        set_by TEXT NOT NULL,
        set_at TEXT NOT NULL,
        managed_major TEXT
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS slices (
        slice_id INTEGER PRIMARY KEY,
        limit_id INTEGER NOT NULL,
        period_start TEXT NOT NULL,
        run_id TEXT NOT NULL,
        run_epoch INTEGER NOT NULL,
        run_folder TEXT NOT NULL,
        size INTEGER NOT NULL,
        charged INTEGER,
        state TEXT NOT NULL,
        taken_at TEXT NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS run_limits (
        run_id TEXT NOT NULL,
        usage_kind TEXT NOT NULL,
        currency TEXT,
        amount INTEGER NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS limit_thresholds (
        limit_id INTEGER NOT NULL,
        period_start TEXT NOT NULL,
        threshold INTEGER NOT NULL,
        limit_amount INTEGER NOT NULL,
        slice_id INTEGER NOT NULL,
        crossed_at TEXT NOT NULL,
        sent_at TEXT,
        PRIMARY KEY (limit_id, period_start, threshold, limit_amount)
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS limit_needs_you (
        limit_id INTEGER NOT NULL,
        period_start TEXT NOT NULL,
        limit_amount INTEGER NOT NULL,
        reached_at TEXT NOT NULL,
        PRIMARY KEY (limit_id, period_start, limit_amount)
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS reported_usage (
        run_id TEXT NOT NULL,
        journal_position INTEGER NOT NULL,
        limit_id INTEGER NOT NULL,
        period_start TEXT NOT NULL,
        usage_kind TEXT NOT NULL,
        currency TEXT,
        amount INTEGER NOT NULL,
        reported_at TEXT NOT NULL,
        PRIMARY KEY (run_id, journal_position, limit_id, period_start)
    ) STRICT",
    "CREATE INDEX IF NOT EXISTS slices_by_limit ON slices (limit_id, period_start, state)",
    "CREATE INDEX IF NOT EXISTS slices_by_state ON slices (state)",
    "CREATE INDEX IF NOT EXISTS limit_thresholds_by_slice ON limit_thresholds (slice_id, sent_at)",
];

/// The Usage charged and held against one Limit in one period: a Slice's
/// transaction reads it, as a Limit's Usage does.
const COUNTED: &str = "SELECT COALESCE(SUM(CASE WHEN state = 'held' THEN 0 ELSE charged END), 0),
                    COALESCE(SUM(CASE WHEN state = 'held' THEN size ELSE 0 END), 0)
             FROM slices WHERE limit_id = ?1 AND period_start = ?2";

/// The other live runs holding Slices of one Limit in one period.
const OTHER_HOLDERS: &str = "SELECT COUNT(DISTINCT run_id) FROM slices
                     WHERE limit_id = ?1 AND period_start = ?2 AND state = 'held' AND run_id <> ?3";

/// A Slice taken.
const TAKE_SLICE: &str = "INSERT INTO slices (limit_id, period_start, run_id, run_epoch, run_folder, size, charged, state, taken_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, 'held', ?7)";

/// Records a threshold crossing in the same transaction as the Slice that
/// crossed it: only the engine whose insert affects a row sends the
/// Notification and then marks it sent (ADR 0041).
const RECORD_THRESHOLD: &str = "INSERT OR IGNORE INTO limit_thresholds (limit_id, period_start, threshold, limit_amount, slice_id, crossed_at, sent_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)";

/// Records a 100 % Limit "Needs you" item in the Usage ledger in the same
/// transaction as the Slice that reached 100 % (ADR 0041).
const RECORD_NEEDS_YOU: &str =
    "INSERT OR IGNORE INTO limit_needs_you (limit_id, period_start, limit_amount, reached_at)
                 VALUES (?1, ?2, ?3, ?4)";

/// A Limit's row in the ledger.
pub type LimitId = i64;

/// A Slice's row in the ledger.
pub type SliceId = i64;

/// Why the ledger could not be read or written.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LedgerError {
    /// SQLite failed; the transaction committed nothing.
    #[error("the Usage ledger at `{path}`: {message}")]
    Sqlite {
        /// The ledger's file.
        path: PathBuf,
        /// SQLite's message.
        message: String,
    },
    /// The disk was full or failed an I/O at a transaction (ADR 0122): it
    /// was rolled back, and nothing of it is acknowledged.
    #[error("the Usage ledger at `{path}` could not be written to its storage: {message}")]
    Storage {
        /// The ledger's file.
        path: PathBuf,
        /// SQLite's message.
        message: String,
    },
    /// The file is of another major of the format (ADR 0030).
    #[error("the Usage ledger is {found}, which this engine cannot read")]
    Format {
        /// The file's version.
        found: String,
        /// What this engine makes of it.
        compatibility: Compatibility,
    },
}

/// The run that holds a Slice: its Run ID, the run epoch it took it under
/// and the folder of its run state, which a reclaimer reads.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Holder {
    /// Its Run ID.
    pub run_id: String,
    /// Its run epoch when it took the Slice.
    pub epoch: u64,
    /// The folder of its run state.
    pub folder: PathBuf,
}

/// A Slice a run holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slice {
    /// Its row.
    pub id: SliceId,
    /// How much of its Limit it holds.
    pub size: u64,
}

/// What a reclaimer finds of a Slice's run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probed {
    /// Its writer lock is held at the Slice's run epoch: the run is live.
    Live,
    /// Its writer lock is free, or held at a later run epoch: the engine
    /// that took the Slice is gone. `used` is the Usage the run journaled
    /// under the Slice's epoch, by Slice, and `beyond` what writes a power
    /// cut may have taken could have charged of each Slice past it (ADR
    /// 0138's note of #1926): the requests in flight at `full`, the whole
    /// Slice at a lower Durability level.
    Gone {
        /// What it used of each Slice.
        used: BTreeMap<SliceId, u64>,
        /// What it may have charged of each Slice past `used`.
        beyond: u64,
    },
    /// Its run state cannot be read.
    Unreadable,
}

/// One threshold crossing recorded in the Usage ledger inside the Slice's
/// transaction and not yet marked sent (ADR 0041).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThresholdCrossing {
    /// The Limit whose threshold was crossed.
    pub limit: StoredLimit,
    /// The period's start key as stored in the ledger (empty for no period).
    pub period_start: String,
    /// When the period resets, if the Limit has a known period.
    pub resets_at: Option<Timestamp>,
    /// The percentage threshold crossed (1..=100).
    pub threshold: u64,
    /// The Limit's amount when the threshold was crossed.
    pub limit_amount: u64,
    /// The Slice whose transaction recorded this crossing.
    pub slice_id: SliceId,
    /// When the crossing was recorded.
    pub crossed_at: Timestamp,
}

/// One 100 % Limit "Needs you" item kept in the Usage ledger (ADR 0041).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerNeedsYou {
    /// The Limit that reached 100 %.
    pub limit: StoredLimit,
    /// The period's start key as stored in the ledger (empty for no period).
    pub period_start: String,
    /// When the period resets, if the Limit has a known period.
    pub resets_at: Option<Timestamp>,
    /// The Limit's amount when 100 % was reached.
    pub limit_amount: u64,
    /// When 100 % was reached.
    pub reached_at: Timestamp,
}

/// What a reclaim did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reclaimed {
    /// The Slices charged from what their runs journaled.
    pub charged: Vec<SliceId>,
    /// The Slices charged in full and marked for review.
    pub for_review: Vec<SliceId>,
    /// Threshold crossings recorded by the reclaimed dead Slices that were
    /// never marked sent (ADR 0041): the reclaiming engine sends each
    /// Notification and marks it sent.
    pub unsent_thresholds: Vec<ThresholdCrossing>,
}

/// One Limit row as the ledger holds it, read whatever version wrote it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredLimit {
    /// Its row.
    pub id: LimitId,
    /// Its scope.
    pub scope: LimitScope,
    /// The Usage kind it caps.
    pub usage_kind: String,
    /// The currency of a price Limit.
    pub currency: Option<String>,
    /// Its period's length as written, if any.
    pub period: Option<String>,
    /// Its period's time zone as written, if any.
    pub time_zone: Option<String>,
    /// How much it allows per period.
    pub amount: u64,
    /// Whether an engine that cannot evaluate it must refuse runs it
    /// cannot place outside it.
    pub must_understand: bool,
    /// Who set it, as written.
    pub set_by: String,
    /// When it was set last, as written: added, raised or rewritten by its
    /// managed Operator policy.
    pub set_at: String,
    /// The major of the managed Operator policy whose row it is.
    pub managed_major: Option<String>,
}

impl StoredLimit {
    /// Its period, when this engine knows its length.
    pub fn known_period(&self) -> Option<Period> {
        let every = match self.period.as_deref()? {
            "day" => PeriodLength::Day,
            "week" => PeriodLength::Week,
            "month" => PeriodLength::Month,
            _ => return None,
        };
        Some(Period {
            every,
            time_zone: self.time_zone.clone().unwrap_or_default(),
        })
    }

    /// The Limit as the protocol describes it; a period or a setter this
    /// engine does not know is left out or read as a Client's.
    pub fn limit(&self) -> Limit {
        Limit {
            scope: self.scope.clone(),
            usage_kind: self.usage_kind.clone(),
            currency: self.currency.clone(),
            period: self.known_period(),
            amount: self.amount,
            must_understand: self.must_understand,
            set_by: match self.set_by.as_str() {
                "person" => LimitSetter::Person,
                "managed_policy" => LimitSetter::ManagedPolicy,
                _ => LimitSetter::Client,
            },
        }
    }

    /// The Limit as `limit_reached` names it, its period's end `resets_at`.
    pub fn reached(&self, resets_at: Option<Timestamp>) -> ReachedLimit {
        ReachedLimit {
            scope: self.scope.clone(),
            usage_kind: self.usage_kind.clone(),
            currency: self.currency.clone(),
            period: self.known_period(),
            resets_at: resets_at.map(point_in_time),
        }
    }

    /// The key of the period that holds `now`: its start, or empty for a
    /// Limit without a period or one this engine cannot evaluate.
    fn period_key(&self, now: Timestamp) -> (String, Option<PeriodBounds>) {
        match self
            .known_period()
            .and_then(|period| bounds(&period, now).ok())
        {
            Some(found) => (found.start.to_string(), Some(found)),
            None => (String::new(), None),
        }
    }
}

/// A point in time of the protocol's, from a timestamp.
pub fn point_in_time(at: Timestamp) -> SystemTime {
    SystemTime::from(at)
}

/// Shared group-ledger hook slots cloned alongside a [`Ledger`].
struct GroupHooks {
    authority: crate::sync::RwLock<Option<Arc<dyn SliceAuthority>>>,
    own_redirect_member: crate::sync::RwLock<Option<String>>,
    /// Persistent SQLite connection reused by Lead Daemon peer-ledger RPCs so
    /// taking a Slice costs 0 opens and 1 SQLite transaction (ADR 0140 E3).
    direct_connection: crate::sync::Mutex<Option<Connection>>,
}

impl GroupHooks {
    fn unowned() -> Self {
        Self {
            authority: crate::sync::RwLock::new(None),
            own_redirect_member: crate::sync::RwLock::new(None),
            direct_connection: crate::sync::Mutex::new(None),
        }
    }

    fn owned(owner: crate::sync::StateOwner) -> Self {
        Self {
            authority: crate::sync::RwLock::owned(None, owner.clone()),
            own_redirect_member: crate::sync::RwLock::owned(None, owner.clone()),
            direct_connection: crate::sync::Mutex::owned(None, owner),
        }
    }
}

impl std::fmt::Debug for GroupHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GroupHooks")
            .field("has_authority", &self.authority.read().is_some())
            .field("own_redirect_member", &*self.own_redirect_member.read())
            .finish_non_exhaustive()
    }
}

/// The Usage ledger of one user: its file and the VFS it opens through.
#[derive(Clone, Debug)]
pub struct Ledger {
    path: PathBuf,
    vfs: Option<String>,
    /// Where a charge's opens, statements and transactions count (ADR 0140).
    work: CountedWork,
    /// How many times this process changed its Limits.
    changes: Arc<Changes>,
    /// Optional group-ledger authority and own redirect-row owner name.
    group: Arc<GroupHooks>,
    settings: Option<crate::settings::Settings>,
}

impl Ledger {
    /// The ledger at `path`, opened through the SQLite VFS named `vfs`:
    /// none in production, the crash VFS in tests (ADR 0060).
    pub fn at(path: PathBuf, vfs: Option<String>) -> Self {
        Self::with_hooks(path, vfs, GroupHooks::unowned())
    }

    /// As [`Ledger::at`], with its shared group-hook locks bound to `owner` so
    /// a panic interrupting a hook update or direct connection notifies the
    /// owning engine (ADR 0148).
    pub fn owned(path: PathBuf, vfs: Option<String>, owner: crate::sync::StateOwner) -> Self {
        Self::with_hooks(path, vfs, GroupHooks::owned(owner))
    }

    fn with_hooks(path: PathBuf, vfs: Option<String>, group: GroupHooks) -> Self {
        Self {
            changes: Changes::of(&path),
            path,
            vfs,
            work: CountedWork::default(),
            group: Arc::new(group),
            settings: None,
        }
    }

    /// Attaches the engine's settings so SQLite busy timeouts derive from
    /// `timeout.hello` (ADR 0059).
    #[must_use]
    pub(crate) fn with_settings(mut self, settings: crate::settings::Settings) -> Self {
        self.settings = Some(settings);
        self
    }

    fn busy_timeout(&self) -> Duration {
        self.settings.as_ref().map_or_else(
            || crate::waits::Waits::catalog_defaults().store_busy,
            |settings| settings.waits_now().store_busy,
        )
    }

    fn redirect_timeout(&self) -> Duration {
        self.settings.as_ref().map_or_else(
            || crate::waits::Waits::catalog_defaults().peer_redirect_timeout,
            |settings| settings.waits_now().peer_redirect_timeout,
        )
    }

    /// Installs or clears the group [`SliceAuthority`] used by a non-lead
    /// Group member (ADR 0055).
    pub fn set_authority(&self, authority: Option<Arc<dyn SliceAuthority>>) {
        *self.group.authority.write() = authority;
        self.changed();
    }

    /// Returns the directly installed group [`SliceAuthority`], if any.
    pub fn direct_authority(&self) -> Option<Arc<dyn SliceAuthority>> {
        self.group.authority.read().clone()
    }

    /// Records this engine's own Group member name so it ignores its own
    /// *group redirect* row when reading the per-user ledger locally.
    pub fn set_own_redirect_member(&self, member: Option<String>) {
        *self.group.own_redirect_member.write() = member;
        self.changed();
    }

    /// This engine's own Group member name, if it is currently writing a
    /// *group redirect* row into this ledger.
    pub fn own_redirect_member(&self) -> Option<String> {
        self.group.own_redirect_member.read().clone()
    }

    /// Subscribes to Limit change notifications committed through this process.
    pub fn subscribe_changes(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.changes.subscribe()
    }

    /// Notifies "Needs you" subscribers in this process that a ledger-kept item
    /// may have appeared or resolved.
    pub(crate) fn notify_needs_you(&self) {
        self.changes.notify_needs_you();
    }

    /// Subscribes to ledger-kept "Needs you" notifications in this process.
    pub(crate) fn subscribe_needs_you(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.changes.subscribe_needs_you()
    }

    /// Upserts a *group redirect* row for `row.member_name` in this per-user
    /// ledger, flagged *must understand* so older engines refuse runs with
    /// `limit_not_understood` (ADRs 0041 and 0055).
    pub fn write_group_redirect(
        &self,
        row: &GroupRedirectRow,
        now: Timestamp,
    ) -> Result<(), LedgerError> {
        let payload = serde_json::to_string(row).map_err(|error| LedgerError::Sqlite {
            path: self.path.clone(),
            message: error.to_string(),
        })?;
        let member_name = row.member_name.clone();
        self.on_created(&mut None, |connection| {
            immediate(connection, |transaction| {
                let existing = stored_limits(transaction)?;
                let mut existing_id = None;
                for stored in existing {
                    if is_group_redirect(&stored)
                        && let Ok(parsed) = serde_json::from_str::<GroupRedirectRow>(&stored.scope.id)
                        && parsed.member_name == member_name
                    {
                        existing_id = Some(stored.id);
                        break;
                    }
                }
                match existing_id {
                    Some(id) => {
                        transaction
                            .prepare_cached(
                                "UPDATE limits SET scope_id = ?1, set_at = ?2 WHERE limit_id = ?3",
                            )?
                            .execute((&payload, now.to_string(), id))?;
                    }
                    None => {
                        transaction
                            .prepare_cached(
                                "INSERT INTO limits (scope_kind, scope_id, usage_kind, currency, period, time_zone, amount, must_understand, set_by, set_at, managed_major)
                                 VALUES (?1, ?2, ?3, NULL, NULL, NULL, 0, 1, 'managed_policy', ?4, NULL)",
                            )?
                            .execute((GROUP_REDIRECT_SCOPE, &payload, GROUP_REDIRECT_SCOPE, now.to_string()))?;
                    }
                }
                Ok(())
            })
        })?;
        Ok(())
    }

    /// Removes the *group redirect* row for `member_name` (called on
    /// `group leave`). Leaves an uncreated ledger uncreated.
    pub fn remove_group_redirect(&self, member_name: &str) -> Result<(), LedgerError> {
        self.on(&mut None, false, |connection| {
            immediate(connection, |transaction| {
                let existing = stored_limits(transaction)?;
                for stored in existing {
                    if is_group_redirect(&stored)
                        && let Ok(parsed) =
                            serde_json::from_str::<GroupRedirectRow>(&stored.scope.id)
                        && parsed.member_name == member_name
                    {
                        drop_limit(transaction, stored.id)?;
                    }
                }
                Ok(())
            })
        })?;
        self.changed();
        Ok(())
    }

    /// Inspects `stored` rows read from this local ledger for a *group
    /// redirect* row belonging to another Group member (so an Attached engine
    /// on this machine routes through it), validating format version and
    /// heartbeat at `now`. Returns `Ok(None)` when no external redirect row is
    /// present.
    pub(crate) fn resolve_redirect_client(
        &self,
        stored: &[StoredLimit],
        now: Timestamp,
    ) -> Result<Option<RedirectClient>, Refusal> {
        let own = self.own_redirect_member();
        for row in stored {
            if !is_group_redirect(row) {
                continue;
            }
            let parsed = parse_redirect(row)?;
            if own.as_deref() == Some(parsed.member_name.as_str()) {
                continue;
            }
            check_redirect_heartbeat(row, &parsed, now)?;
            return Ok(Some(
                RedirectClient::new(parsed).with_timeout(self.redirect_timeout()),
            ));
        }
        Ok(None)
    }

    pub(crate) fn resolve_redirect_in(
        &self,
        stored: &[StoredLimit],
        now: Timestamp,
    ) -> Result<Option<Arc<dyn SliceAuthority>>, Refusal> {
        Ok(self
            .resolve_redirect_client(stored, now)?
            .map(|client| Arc::new(client) as Arc<dyn SliceAuthority>))
    }

    /// Returns the active [`SliceAuthority`] for this engine at `now`: the
    /// directly installed group authority (non-lead Group member), a
    /// [`RedirectClient`] resolved from a *group redirect* row in the local
    /// ledger (Attached engine beside a Group member), or `None` when using
    /// the local SQLite ledger directly.
    pub fn active_authority(
        &self,
        now: Timestamp,
    ) -> Result<Option<Arc<dyn SliceAuthority>>, Refusal> {
        if let Some(authority) = self.direct_authority() {
            return Ok(Some(authority));
        }
        let stored = self.limits_on(&mut None)?;
        self.resolve_redirect_in(&stored, now)
    }

    /// Finds any external *group redirect* row in this ledger (ignoring this
    /// engine's own row when it is the Group member), without checking its
    /// heartbeat, so an Attached engine can read cached configuration.
    pub fn external_group_redirect(&self) -> Result<Option<GroupRedirectRow>, Refusal> {
        let own = self.own_redirect_member();
        let stored = self.limits_on(&mut None)?;
        for row in &stored {
            if !is_group_redirect(row) {
                continue;
            }
            let parsed = parse_redirect(row)?;
            if own.as_deref() == Some(parsed.member_name.as_str()) {
                continue;
            }
            return Ok(Some(parsed));
        }
        Ok(None)
    }

    /// All non-redirect Limit rows in this local SQLite ledger, reusing the
    /// Lead Daemon's kept connection.
    pub fn non_redirect_limits(&self) -> Result<Vec<StoredLimit>, LedgerError> {
        let mut kept = self.group.direct_connection.lock();
        Ok(self
            .limits_on(&mut kept)?
            .into_iter()
            .filter(|stored| !is_group_redirect(stored))
            .collect())
    }

    /// What is left of `stored` at `now`, reusing the Lead Daemon's kept
    /// connection.
    pub(crate) fn left_direct(
        &self,
        stored: &StoredLimit,
        now: Timestamp,
    ) -> Result<u64, LedgerError> {
        let mut kept = self.group.direct_connection.lock();
        self.left_on(&mut kept, stored, now)
    }

    /// Takes a Slice directly on this local SQLite ledger, recording any
    /// crossings of `thresholds` in the same transaction and returning them
    /// for the Lead Daemon to notify and mark sent.
    pub fn take_slice_direct_with_thresholds(
        &self,
        stored: &StoredLimit,
        holder: &Holder,
        now: Timestamp,
        sizing: SliceSizing,
        needing: u64,
        thresholds: &[u64],
    ) -> Result<(Option<Slice>, Vec<ThresholdCrossing>), LedgerError> {
        let mut kept = self.group.direct_connection.lock();
        self.take_slice_with_thresholds(&mut kept, stored, holder, now, sizing, needing, thresholds)
    }

    /// Gives back Slices directly on this local SQLite ledger, reusing the
    /// Lead Daemon's kept connection.
    pub fn give_back_direct(&self, used: &[(SliceId, u64)]) -> Result<(), LedgerError> {
        let mut kept = self.group.direct_connection.lock();
        self.give_back(&mut kept, used)
    }

    /// Records reclaimed Slice charges reported by an owning Group member.
    pub(crate) fn apply_reclaim_charges(
        &self,
        charges: &[(SliceId, u64, String)],
    ) -> Result<(), LedgerError> {
        if charges.is_empty() {
            return Ok(());
        }
        let mut kept = self.group.direct_connection.lock();
        self.on_created(&mut kept, |connection| {
            immediate(connection, |transaction| {
                let mut statement = transaction.prepare_cached(
                    "UPDATE slices SET charged = MIN(size, ?2), state = ?3 WHERE slice_id = ?1 AND state = 'held'",
                )?;
                for (slice, charged, state) in charges {
                    let valid_state = if state == "review" { "review" } else { "reclaimed" };
                    statement.execute((slice, amount(*charged), valid_state))?;
                }
                Ok(())
            })
        })
    }

    /// Takes a consistent snapshot of all non-redirect Limits, Slices,
    /// Run-level Limits and deduplicated `reported_usage` rows for a Group
    /// backup (ADR 0055).
    ///
    /// # Errors
    ///
    /// When the ledger cannot be read.
    pub fn snapshot_for_backup(&self) -> Result<BackupUsageLedger, LedgerError> {
        let mut kept = self.group.direct_connection.lock();
        let Some(snapshot) = self.on(&mut kept, false, |connection| {
            let limits = stored_limits(connection)?
                .into_iter()
                .filter(|stored| !is_group_redirect(stored))
                .map(|stored| to_wire_limit(&stored))
                .collect();
            let mut slice_stmt = connection.prepare_cached(
                "SELECT slice_id, limit_id, period_start, run_id, run_epoch, run_folder,
                        size, charged, state, taken_at
                 FROM slices ORDER BY slice_id",
            )?;
            let slices = slice_stmt
                .query_map([], |row| {
                    Ok(BackupSlice {
                        slice_id: row.get(0)?,
                        limit_id: row.get(1)?,
                        period_start: row.get(2)?,
                        run_id: row.get(3)?,
                        run_epoch: u64::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
                        run_folder: row.get(5)?,
                        size: u64::try_from(row.get::<_, i64>(6)?).unwrap_or(0),
                        charged: row
                            .get::<_, Option<i64>>(7)?
                            .map(|value| u64::try_from(value).unwrap_or(0)),
                        state: {
                            let raw: String = row.get(8)?;
                            BackupSliceState::parse(&raw).ok_or_else(|| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    8,
                                    rusqlite::types::Type::Text,
                                    Box::new(std::io::Error::new(
                                        std::io::ErrorKind::InvalidData,
                                        format!("unknown slice state `{raw}`"),
                                    )),
                                )
                            })?
                        },
                        taken_at: row.get(9)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut run_limit_stmt = connection.prepare_cached(
                "SELECT run_id, usage_kind, currency, amount
                 FROM run_limits ORDER BY run_id, usage_kind, currency",
            )?;
            let run_limits = run_limit_stmt
                .query_map([], |row| {
                    Ok(BackupRunLimit {
                        run_id: row.get(0)?,
                        usage_kind: row.get(1)?,
                        currency: row.get(2)?,
                        amount: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut reported_stmt = connection.prepare_cached(
                "SELECT run_id, journal_position, limit_id, period_start, usage_kind,
                        currency, amount, reported_at
                 FROM reported_usage ORDER BY run_id, journal_position, limit_id, period_start",
            )?;
            let reported_usage = reported_stmt
                .query_map([], |row| {
                    Ok(BackupReportedUsage {
                        run_id: row.get(0)?,
                        journal_position: u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
                        limit_id: row.get(2)?,
                        period_start: row.get(3)?,
                        usage_kind: row.get(4)?,
                        currency: row.get(5)?,
                        amount: u64::try_from(row.get::<_, i64>(6)?).unwrap_or(0),
                        reported_at: row.get(7)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(BackupUsageLedger {
                limits,
                slices,
                run_limits,
                reported_usage,
            })
        })?
        else {
            return Ok(BackupUsageLedger::default());
        };
        Ok(snapshot)
    }

    /// Restores a Group backup's Usage ledger snapshot on a promoted Lead
    /// Daemon in a single transaction, replacing all non-redirect rows while
    /// keeping any local redirect row intact until removed (ADR 0055).
    ///
    /// # Errors
    ///
    /// When the ledger cannot be written.
    pub fn restore_from_backup(&self, snapshot: &BackupUsageLedger) -> Result<(), LedgerError> {
        let mut kept = self.group.direct_connection.lock();
        self.on_created(&mut kept, |connection| {
            immediate(connection, |transaction| {
                transaction
                    .prepare_cached("DELETE FROM limits WHERE scope_kind <> ?1")?
                    .execute([GROUP_REDIRECT_SCOPE])?;
                transaction
                    .prepare_cached("DELETE FROM slices")?
                    .execute([])?;
                transaction
                    .prepare_cached("DELETE FROM run_limits")?
                    .execute([])?;
                transaction
                    .prepare_cached("DELETE FROM reported_usage")?
                    .execute([])?;
                let mut ins_limit = transaction.prepare_cached(
                    "INSERT INTO limits (
                        limit_id, scope_kind, scope_id, usage_kind, currency,
                        period, time_zone, amount, must_understand, set_by, set_at, managed_major
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                )?;
                for limit in &snapshot.limits {
                    ins_limit.execute(rusqlite::params![
                        limit.id,
                        limit.scope.kind,
                        limit.scope.id,
                        limit.usage_kind,
                        limit.currency,
                        limit.period,
                        limit.time_zone,
                        amount(limit.amount),
                        i64::from(limit.must_understand),
                        limit.set_by,
                        limit.set_at,
                        limit.managed_major,
                    ])?;
                }
                let mut ins_slice = transaction.prepare_cached(
                    "INSERT INTO slices (
                        slice_id, limit_id, period_start, run_id, run_epoch, run_folder,
                        size, charged, state, taken_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                )?;
                for slice in &snapshot.slices {
                    ins_slice.execute(rusqlite::params![
                        slice.slice_id,
                        slice.limit_id,
                        slice.period_start,
                        slice.run_id,
                        amount(slice.run_epoch),
                        slice.run_folder,
                        amount(slice.size),
                        slice.charged.map(amount),
                        slice.state.as_str(),
                        slice.taken_at,
                    ])?;
                }
                let mut ins_run_limit = transaction.prepare_cached(
                    "INSERT INTO run_limits (run_id, usage_kind, currency, amount)
                     VALUES (?1, ?2, ?3, ?4)",
                )?;
                for rl in &snapshot.run_limits {
                    ins_run_limit.execute(rusqlite::params![
                        rl.run_id,
                        rl.usage_kind,
                        rl.currency,
                        amount(rl.amount),
                    ])?;
                }
                let mut ins_reported = transaction.prepare_cached(
                    "INSERT INTO reported_usage (
                        run_id, journal_position, limit_id, period_start, usage_kind,
                        currency, amount, reported_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )?;
                for rep in &snapshot.reported_usage {
                    ins_reported.execute(rusqlite::params![
                        rep.run_id,
                        amount(rep.journal_position),
                        rep.limit_id,
                        rep.period_start,
                        rep.usage_kind,
                        rep.currency,
                        amount(rep.amount),
                        rep.reported_at,
                    ])?;
                }
                Ok(())
            })
        })?;
        self.changed();
        Ok(())
    }

    /// Re-inserts a Slice retained by a Group member after the last Group
    /// backup, idempotently by `slice_id` (ADR 0055).
    ///
    /// # Errors
    ///
    /// When the ledger cannot be written.
    pub(crate) fn apply_retained_slice(&self, slice: &BackupSlice) -> Result<bool, LedgerError> {
        let mut kept = self.group.direct_connection.lock();
        self.on_created(&mut kept, |connection| {
            immediate(connection, |transaction| {
                let inserted = transaction
                    .prepare_cached(
                        "INSERT OR IGNORE INTO slices (
                            slice_id, limit_id, period_start, run_id, run_epoch, run_folder,
                            size, charged, state, taken_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    )?
                    .execute(rusqlite::params![
                        slice.slice_id,
                        slice.limit_id,
                        slice.period_start,
                        slice.run_id,
                        amount(slice.run_epoch),
                        slice.run_folder,
                        amount(slice.size),
                        slice.charged.map(amount),
                        slice.state.as_str(),
                        slice.taken_at,
                    ])?;
                Ok(inserted > 0)
            })
        })
    }

    /// Re-applies a Slice charge retained by a Group member after the last
    /// Group backup (ADR 0055).
    ///
    /// # Errors
    ///
    /// When the ledger cannot be written.
    pub(crate) fn apply_retained_charge(
        &self,
        slice_id: SliceId,
        charged: u64,
    ) -> Result<bool, LedgerError> {
        let mut kept = self.group.direct_connection.lock();
        self.on_created(&mut kept, |connection| {
            immediate(connection, |transaction| {
                let updated = transaction
                    .prepare_cached(
                        "UPDATE slices SET charged = MIN(size, ?2), state = 'returned'
                         WHERE slice_id = ?1 AND state = 'held'",
                    )?
                    .execute(rusqlite::params![slice_id, amount(charged)])?;
                Ok(updated > 0)
            })
        })
    }

    /// Reports journaled Usage from Runs on a Group member's or former Lead
    /// Daemon's volume, deduplicated by `(run_id, journal_position)` against
    /// every matching Limit (ADR 0055). Returns how many new `(run_id,
    /// journal_position)` reports were applied.
    ///
    /// # Errors
    ///
    /// When the ledger cannot be written.
    pub fn report_journaled_usage(
        &self,
        reports: &[JournaledUsageReport],
    ) -> Result<u64, LedgerError> {
        if reports.is_empty() {
            return Ok(0);
        }
        let mut kept = self.group.direct_connection.lock();
        self.on_created(&mut kept, |connection| {
            immediate(connection, |transaction| {
                let limits: Vec<StoredLimit> = stored_limits(transaction)?
                    .into_iter()
                    .filter(|stored| !is_group_redirect(stored))
                    .collect();
                let mut existing_stmt = transaction.prepare_cached(
                    "SELECT COALESCE(SUM(CASE WHEN state = 'held' THEN size ELSE COALESCE(charged, 0) END), 0)
                     FROM slices
                     WHERE limit_id = ?1 AND period_start = ?2 AND run_id = ?3",
                )?;
                let mut ins_reported = transaction.prepare_cached(
                    "INSERT OR IGNORE INTO reported_usage (
                        run_id, journal_position, limit_id, period_start, usage_kind,
                        currency, amount, reported_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )?;
                let mut ins_charge = transaction.prepare_cached(
                    "INSERT INTO slices (
                        limit_id, period_start, run_id, run_epoch, run_folder,
                        size, charged, state, taken_at
                     ) VALUES (?1, ?2, ?3, 0, '', ?4, ?4, 'reclaimed', ?5)",
                )?;
                let mut applied_reports = 0_u64;
                for report in reports {
                    let recorded_at: Timestamp =
                        report.recorded_at.parse().unwrap_or(Timestamp::UNIX_EPOCH);
                    let mut report_applied = false;
                    for stored in &limits {
                        if stored.usage_kind != report.usage_kind
                            || stored.currency != report.currency
                        {
                            continue;
                        }
                        let scope_matches = report.scopes.iter().any(|scope| {
                            scope.kind == stored.scope.kind && scope.id == stored.scope.id
                        });
                        if !scope_matches {
                            continue;
                        }
                        let period_start = stored
                            .known_period()
                            .and_then(|period| bounds(&period, recorded_at).ok())
                            .map(|b| b.start.to_string())
                            .unwrap_or_default();
                        let existing_covered = u64::try_from(existing_stmt.query_row(
                            rusqlite::params![stored.id, period_start, report.run_id],
                            |row| row.get::<_, i64>(0),
                        )?)
                        .unwrap_or(0);
                        let delta = report.amount.saturating_sub(existing_covered);
                        let inserted = ins_reported.execute(rusqlite::params![
                            report.run_id,
                            amount(report.journal_position),
                            stored.id,
                            period_start,
                            report.usage_kind,
                            report.currency,
                            amount(delta),
                            report.recorded_at,
                        ])?;
                        if inserted > 0 {
                            if delta > 0 {
                                ins_charge.execute(rusqlite::params![
                                    stored.id,
                                    period_start,
                                    report.run_id,
                                    amount(delta),
                                    report.recorded_at,
                                ])?;
                            }
                            report_applied = true;
                        }
                    }
                    if report_applied {
                        applied_reports += 1;
                    }
                }
                Ok(applied_reports)
            })
        })
    }

    /// How many times this process changed the ledger's Limits: a run
    /// that read them at one count holds them until it moves.
    fn changes(&self) -> u64 {
        self.changes.count()
    }

    /// Counts a change of the Limits this ledger committed, so each run of
    /// this process reads them again at its next charge.
    fn changed(&self) {
        self.changes.add();
    }

    /// The same ledger, its Usage charges' work counted on `work` (ADR
    /// 0140).
    #[must_use]
    pub fn counting(mut self, work: CountedWork) -> Self {
        self.work = work;
        self
    }

    /// Its file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Answers `call` on `kept`, a connection its caller keeps from one call
    /// to the next, opening the file into it first when it holds none:
    /// creating the file when `create`, else answering none when no engine
    /// created it yet. A failed call lets the connection go, so the next
    /// one opens the file afresh.
    fn on<T>(
        &self,
        kept: &mut Option<Connection>,
        create: bool,
        call: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<Option<T>, LedgerError> {
        if kept.is_none() {
            let opened = if create {
                Some(self.open()?)
            } else {
                self.open_existing()?
            };
            *kept = opened;
        }
        let Some(connection) = kept.as_ref() else {
            return Ok(None);
        };
        call(connection).map(Some).map_err(|error| {
            *kept = None;
            self.failed(&error)
        })
    }

    /// Answers `call` on `kept` as [`Ledger::on`] does, creating the file
    /// when no engine did yet.
    fn on_created<T>(
        &self,
        kept: &mut Option<Connection>,
        call: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, LedgerError> {
        Ok(self
            .on(kept, true, call)?
            .expect("invariant: a call that creates the file answers on it"))
    }

    /// Opens the file, creating it and its tables when it does not exist,
    /// and refuses one of another major.
    fn open(&self) -> Result<Connection, LedgerError> {
        self.connect(Folder::Make, Access::Create)
            .map_err(|error| self.open_failed(error))
    }

    /// Opens the file as [`Ledger::open`] does when it exists; none when no
    /// engine created it yet, so it holds no Slice.
    fn open_existing(&self) -> Result<Option<Connection>, LedgerError> {
        // Check absence before calling `sqlite3_open_v2(SQLITE_OPEN_READWRITE)`
        // without `SQLITE_OPEN_CREATE`: if another engine or thread creates the
        // file concurrently, SQLite's Unix VFS can observe `ENOENT` on `O_RDWR`
        // and silently fall back to `O_RDONLY` (causing `SQLITE_READONLY` on
        // WAL/schema setup), or return `CannotOpen` right before `absent()`
        // observes the new file. Custom VFSs check existence through SQLite.
        if self.vfs.is_none() && matches!(self.path.try_exists(), Ok(false)) {
            return Ok(None);
        }
        match self.connect(Folder::Exists, Access::ReadWrite) {
            Ok(connection) => Ok(Some(connection)),
            Err(OpenError::Unopened(error))
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::CannotOpen)
                    && self.absent() =>
            {
                Ok(None)
            }
            Err(error) => Err(self.open_failed(error)),
        }
    }

    /// Whether the file is missing, as far as it can tell: through a VFS of
    /// a test's, SQLite's refusal to open it without creating it says so.
    fn absent(&self) -> bool {
        self.vfs.is_some() || matches!(self.path.try_exists(), Ok(false))
    }

    /// Opens the file with `access`, creating the tables it lacks and
    /// refusing a ledger of another major: one counted open once it opened,
    /// as a read of a ledger no engine created opens none (#2110), and a
    /// commit hook that counts what no wrapper sees, each transaction the
    /// connection commits, its set-up's among them (ADR 0140).
    fn connect(&self, folder: Folder, access: Access) -> Result<Connection, OpenError> {
        let connection = File::new(&self.path, self.vfs.as_deref()).open(&Opening {
            folder,
            access,
            wait: Wait::Busy(self.busy_timeout()),
            durability: Durability::SYNCED,
            counting: Some(Counting {
                work: &self.work,
                opens: Some(CountedRow::ChargeOpens),
                transactions: CountedRow::ChargeTransactions,
                counts_switch: true,
            }),
            schema: Some(Schema {
                format: &USAGE_LEDGER,
                statements: &[SCHEMA],
            }),
        })?;
        connection.set_prepared_statement_cache_capacity(STATEMENTS);
        Ok(connection)
    }

    /// The failure of opening the ledger on `error`.
    fn open_failed(&self, error: OpenError) -> LedgerError {
        match error {
            OpenError::Format(refusal) => LedgerError::Format {
                found: refusal.found,
                compatibility: refusal.compatibility,
            },
            OpenError::Unopened(error) | OpenError::Sqlite(error) => self.failed(&error),
            OpenError::Folder(error) => self.failed(&error),
        }
    }

    /// The failure of a transaction of the ledger on `error`: a full disk
    /// or an I/O error as such, after which SQLite may have rolled the whole
    /// transaction back, and [`immediate`] rolls back the rest, or the
    /// connection, let go, does (ADR 0122).
    fn failed(&self, error: &(dyn std::error::Error + 'static)) -> LedgerError {
        let storage = error
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(sqlite_store::is_storage);
        if storage {
            LedgerError::Storage {
                path: self.path.clone(),
                message: error.to_string(),
            }
        } else {
            LedgerError::Sqlite {
                path: self.path.clone(),
                message: error.to_string(),
            }
        }
    }

    /// Adds `limit`, set at `now`, beside the Limits already there: the
    /// tightest one that covers a run holds it.
    ///
    /// # Errors
    ///
    /// When the ledger cannot be written.
    pub fn add_limit(&self, limit: &Limit, now: Timestamp) -> Result<LimitId, LedgerError> {
        let id = self.on_created(&mut None, |connection| {
            insert_limit(connection, limit, None, now)
        })?;
        self.changed();
        tracing::trace!(target: TARGET, transition = "set_limit", limit = id, amount = limit.amount, "a Limit was added");
        Ok(id)
    }

    /// Sets `limit`, a person's, in place of every Limit row of its scope,
    /// Usage kind, currency and period that a managed Operator policy did
    /// not set, keeping the Usage counted against each, in one
    /// transaction; adds it when there is none (ADR 0041). Answers its row,
    /// the first when there are several.
    ///
    /// # Errors
    ///
    /// When the ledger cannot be written.
    pub fn raise(&self, limit: &Limit, now: Timestamp) -> Result<LimitId, LedgerError> {
        let period = limit.period.as_ref().map(|period| period.every.as_str());
        let time_zone = limit
            .period
            .as_ref()
            .map(|period| period.time_zone.as_str());
        let id = self.on_created(&mut None, |connection| {
            immediate(connection, |transaction| {
                transaction.prepare_cached(
                "UPDATE limits SET amount = ?1, must_understand = ?2, set_by = ?3, set_at = ?4
                 WHERE scope_kind = ?5 AND scope_id = ?6 AND usage_kind = ?7 AND currency IS ?8
                   AND period IS ?9 AND time_zone IS ?10 AND set_by <> 'managed_policy'",
            )?.execute(
                (
                    amount(limit.amount),
                    limit.must_understand,
                    limit.set_by.as_str(),
                    now.to_string(),
                    &limit.scope.kind,
                    &limit.scope.id,
                    &limit.usage_kind,
                    &limit.currency,
                    period,
                    time_zone,
                ),
            )?;
                let found: Option<LimitId> = transaction
                    .prepare_cached(
                        "SELECT MIN(limit_id) FROM limits
                 WHERE scope_kind = ?1 AND scope_id = ?2 AND usage_kind = ?3 AND currency IS ?4
                   AND period IS ?5 AND time_zone IS ?6 AND set_by <> 'managed_policy'",
                    )?
                    .query_row(
                        (
                            &limit.scope.kind,
                            &limit.scope.id,
                            &limit.usage_kind,
                            &limit.currency,
                            period,
                            time_zone,
                        ),
                        |row| row.get(0),
                    )?;
                match found {
                    Some(id) => Ok(id),
                    None => insert_limit(transaction, limit, None, now),
                }
            })
        })?;
        self.changed();
        tracing::trace!(target: TARGET, transition = "set_limit", limit = id, amount = limit.amount, "a person set a Limit");
        Ok(id)
    }

    /// Every Limit row, in the order they were added; none in a ledger no
    /// engine created yet, which a read leaves uncreated, so a run no Limit
    /// holds syncs none of it (#2110).
    ///
    /// # Errors
    ///
    /// When the ledger cannot be read.
    pub fn limits(&self) -> Result<Vec<StoredLimit>, LedgerError> {
        self.limits_on(&mut None)
    }

    /// Every Limit, as [`Ledger::limits`] reads them, on `kept` as
    /// [`Ledger::on`] reads.
    fn limits_on(&self, kept: &mut Option<Connection>) -> Result<Vec<StoredLimit>, LedgerError> {
        Ok(self.on(kept, false, stored_limits)?.unwrap_or_default())
    }

    /// Every Limit, as [`Ledger::limits`] reads them, for a charge that
    /// needs them read: one counted statement, on `kept`, the run's
    /// connection (the deep review's 599-12: a run's every charge reopened
    /// the file). A ledger no engine created yet holds no Limit, runs no
    /// statement and stays uncreated.
    fn charge_limits(
        &self,
        kept: &mut Option<Connection>,
    ) -> Result<Vec<StoredLimit>, LedgerError> {
        let read = self.on(kept, false, stored_limits)?;
        if read.is_some() {
            self.work.count(CountedRow::ChargeStatements);
        }
        Ok(read.unwrap_or_default())
    }

    /// Prepares, on `kept` as [`Ledger::on`] reads, the statements of a
    /// Slice's transaction, once for the connection: a run that a Limit
    /// holds does it as it reads its Limits, so the Slices it takes prepare
    /// none (ADR 0140's E3).
    fn prepare_slices(&self, kept: &mut Option<Connection>) -> Result<(), LedgerError> {
        self.on(kept, false, |connection| {
            sqlite_store::prepare_immediate(
                connection,
                &[
                    COUNTED,
                    OTHER_HOLDERS,
                    TAKE_SLICE,
                    RECORD_THRESHOLD,
                    RECORD_NEEDS_YOU,
                ],
            )
        })
        .map(drop)
    }

    /// Every Limit, with what `product`'s engine makes of it and the Usage
    /// counted against it in the period that holds `now`, by scope.
    ///
    /// # Errors
    ///
    /// When the ledger cannot be read.
    pub fn usage(&self, product: Product, now: Timestamp) -> Result<Vec<LimitUsage>, LedgerError> {
        self.on_created(&mut None, |connection| {
            let mut limits: Vec<StoredLimit> = stored_limits(connection)?
                .into_iter()
                .filter(|stored| !is_group_redirect(stored))
                .collect();
            limits.sort_by(|left, right| left.scope.cmp(&right.scope).then(left.id.cmp(&right.id)));
            limits
                .iter()
                .map(|stored| limit_usage(connection, stored, product, now))
                .collect()
        })
    }

    /// The Limit of row `id` as [`Ledger::usage`] gives it; none when no
    /// row has it.
    ///
    /// # Errors
    ///
    /// When the ledger cannot be read.
    pub fn usage_of(
        &self,
        id: LimitId,
        product: Product,
        now: Timestamp,
    ) -> Result<Option<LimitUsage>, LedgerError> {
        self.on_created(&mut None, |connection| {
            stored_limits(connection)?
                .iter()
                .find(|stored| stored.id == id)
                .map(|stored| limit_usage(connection, stored, product, now))
                .transpose()
        })
    }

    /// What is left of the Limit `stored` in the period that holds `now`.
    ///
    /// # Errors
    ///
    /// When the ledger cannot be read.
    pub fn left(&self, stored: &StoredLimit, now: Timestamp) -> Result<u64, LedgerError> {
        self.left_on(&mut None, stored, now)
    }

    /// What is left of `stored` as [`Ledger::left`] reads it, on `kept` as
    /// [`Ledger::on`] reads.
    fn left_on(
        &self,
        kept: &mut Option<Connection>,
        stored: &StoredLimit,
        now: Timestamp,
    ) -> Result<u64, LedgerError> {
        let (key, _) = stored.period_key(now);
        let Some((charged, held)) = self.on(kept, false, |connection| {
            counted(connection, stored.id, &key)
        })?
        else {
            return Ok(stored.amount);
        };
        Ok(stored.amount.saturating_sub(charged.saturating_add(held)))
    }

    /// Writes `limits`, the install Limits the managed Operator policy of
    /// `major` names, as that major's managed rows, in one transaction
    /// (ADR 0041): a row of the same Usage kind, currency and period takes
    /// the policy's amount and keeps the Usage counted against it, a Limit
    /// it lacks is added, and a row of that major the policy no longer
    /// names is dropped with its Slices. Rows of other majors, and rows
    /// anyone else set, are left as they are. Each engine does this when it
    /// starts; with no Limit to write, a ledger no engine created holds no
    /// row to drop, and stays uncreated.
    ///
    /// # Errors
    ///
    /// When the ledger cannot be written.
    pub fn write_managed(
        &self,
        major: &str,
        limits: &[Limit],
        now: Timestamp,
    ) -> Result<(), LedgerError> {
        let written = self.on(&mut None, !limits.is_empty(), |connection| {
            immediate(connection, |transaction| {
                let held: Vec<StoredLimit> = stored_limits(transaction)?
                    .into_iter()
                    .filter(|stored| stored.managed_major.as_deref() == Some(major))
                    .collect();
                let mut kept = Vec::new();
                for limit in limits {
                    let period = limit.period.as_ref().map(|period| period.every.as_str());
                    let time_zone = limit
                        .period
                        .as_ref()
                        .map(|period| period.time_zone.as_str());
                    let same = held.iter().find(|stored| {
                        stored.scope == limit.scope
                            && stored.usage_kind == limit.usage_kind
                            && stored.currency == limit.currency
                            && stored.period.as_deref() == period
                            && stored.time_zone.as_deref() == time_zone
                            && !kept.contains(&stored.id)
                    });
                    match same {
                        Some(stored) if stored.amount == limit.amount => kept.push(stored.id),
                        Some(stored) => {
                            transaction
                            .prepare_cached(
                                "UPDATE limits SET amount = ?1, set_at = ?2 WHERE limit_id = ?3",
                            )?
                            .execute((amount(limit.amount), now.to_string(), stored.id))?;
                            kept.push(stored.id);
                        }
                        None => kept.push(insert_limit(transaction, limit, Some(major), now)?),
                    }
                }
                for stored in held.iter().filter(|stored| !kept.contains(&stored.id)) {
                    drop_limit(transaction, stored.id)?;
                }
                Ok(())
            })
        })?;
        if written.is_none() {
            return Ok(());
        }
        self.changed();
        tracing::trace!(target: TARGET, transition = "set_limit", major, limits = limits.len(), "a managed Operator policy's Limits were written");
        Ok(())
    }

    /// What `upgrade-files` does to the managed rows when it gives `to` its
    /// copy of `from`'s files (ADR 0041): `from`'s rows become `to`'s,
    /// keeping their Usage, unless `to` has rows of its own already, and
    /// the rows of every other major `older` than `to` names, whether
    /// still supported or not, are dropped, so that an uninstalled major's
    /// cap does not linger. An older major still in use writes its rows
    /// back when it starts. Answers how many rows `to` took over and how
    /// many were dropped.
    ///
    /// # Errors
    ///
    /// When the ledger cannot be written.
    pub fn upgrade_managed(
        &self,
        from: &str,
        to: &str,
        older: impl Fn(&str) -> bool,
    ) -> Result<(usize, usize), LedgerError> {
        let counts = self.on_created(&mut None, |connection| {
            immediate(connection, |transaction| {
                let managed: Vec<(LimitId, String)> = stored_limits(transaction)?
                    .into_iter()
                    .filter_map(|stored| stored.managed_major.map(|major| (stored.id, major)))
                    .collect();
                let has_own = managed.iter().any(|(_, major)| major == to);
                let (mut taken, mut dropped) = (0, 0);
                for (id, major) in &managed {
                    if major == to || !older(major) {
                        continue;
                    }
                    if major == from && !has_own {
                        transaction
                            .prepare_cached(
                                "UPDATE limits SET managed_major = ?1 WHERE limit_id = ?2",
                            )?
                            .execute((to, id))?;
                        taken += 1;
                    } else {
                        drop_limit(transaction, *id)?;
                        dropped += 1;
                    }
                }
                Ok((taken, dropped))
            })
        })?;
        self.changed();
        tracing::trace!(target: TARGET, transition = "set_limit", from, to, taken = counts.0, dropped = counts.1, "upgrade-files replaced older majors' managed Limits");
        Ok(counts)
    }

    /// Takes a Slice of the Limit `stored` for `holder`, in the period that
    /// holds `now`, in one transaction on `kept` as [`Ledger::on`] writes:
    /// sized by `sizing` from what is left and the live runs holding Slices
    /// of it, and at least `needing`, as a reserved worst case needs; none
    /// when less than that is left, or nothing. Records any crossings of
    /// `thresholds` and any 100 % "Needs you" item inside the same
    /// transaction (ADR 0041). Only the engine whose insert writes a crossing
    /// row receives it in the returned vector to send and mark sent.
    ///
    /// # Errors
    ///
    /// When the ledger cannot be written.
    #[expect(
        clippy::too_many_arguments,
        reason = "takes the kept connection, Limit, holder, clock, sizing, needed amount and threshold settings in one ledger transaction"
    )]
    pub(crate) fn take_slice_with_thresholds(
        &self,
        kept: &mut Option<Connection>,
        stored: &StoredLimit,
        holder: &Holder,
        now: Timestamp,
        sizing: SliceSizing,
        needing: u64,
        thresholds: &[u64],
    ) -> Result<(Option<Slice>, Vec<ThresholdCrossing>), LedgerError> {
        let (key, bounds) = stored.period_key(now);
        let (taken, crossed, recorded_needs_you, exhausted) =
            self.on_created(kept, |connection| {
                immediate(connection, |transaction| {
                    let (charged, held) = counted(transaction, stored.id, &key)?;
                    let left = stored.amount.saturating_sub(charged.saturating_add(held));
                    let others: u64 = transaction
                        .prepare_cached(OTHER_HOLDERS)?
                        .query_row((stored.id, &key, &holder.run_id), |row| {
                            row.get::<_, i64>(0)
                        })
                        .map(|count| u64::try_from(count).unwrap_or_default())?;
                    let size = slice_size(sizing, stored.amount, left, others + 1).max(needing);
                    if size == 0 || size > left {
                        return Ok((None, Vec::new(), false, left == 0));
                    }
                    transaction.prepare_cached(TAKE_SLICE)?.execute((
                        stored.id,
                        &key,
                        &holder.run_id,
                        amount(holder.epoch),
                        holder.folder.to_string_lossy(),
                        amount(size),
                        now.to_string(),
                    ))?;
                    let id = transaction.last_insert_rowid();
                    let after = charged.saturating_add(held).saturating_add(size);
                    let mut crossed = Vec::new();
                    let mut recorded_needs_you = false;
                    if stored.amount > 0 {
                        let after_100 = u128::from(after) * 100;
                        let amount_128 = u128::from(stored.amount);
                        let mut matched: Vec<u64> = thresholds
                            .iter()
                            .copied()
                            .filter(|&threshold| {
                                threshold > 0
                                    && threshold <= 100
                                    && after_100 >= u128::from(threshold) * amount_128
                            })
                            .collect();
                        matched.sort_unstable();
                        matched.dedup();
                        for threshold in matched {
                            let inserted =
                                transaction.prepare_cached(RECORD_THRESHOLD)?.execute((
                                    stored.id,
                                    &key,
                                    amount(threshold),
                                    amount(stored.amount),
                                    id,
                                    now.to_string(),
                                ))?;
                            if inserted == 1 {
                                crossed.push(ThresholdCrossing {
                                    limit: stored.clone(),
                                    period_start: key.clone(),
                                    resets_at: bounds.map(|b| b.end),
                                    threshold,
                                    limit_amount: stored.amount,
                                    slice_id: id,
                                    crossed_at: now,
                                });
                            }
                        }
                        if after >= stored.amount {
                            let inserted = transaction.prepare_cached(RECORD_NEEDS_YOU)?.execute(
                                (stored.id, &key, amount(stored.amount), now.to_string()),
                            )?;
                            recorded_needs_you = inserted == 1;
                        }
                    }
                    Ok((Some(Slice { id, size }), crossed, recorded_needs_you, false))
                })
            })?;
        if recorded_needs_you || exhausted {
            self.notify_needs_you();
        }
        match taken {
            Some(slice) => {
                tracing::trace!(target: TARGET, transition = "take_slice", limit = stored.id, slice = slice.id, size = slice.size, run_id = %holder.run_id, epoch = holder.epoch, "a run took a Slice");
            }
            None => {
                tracing::trace!(target: TARGET, transition = "refuse_slice", limit = stored.id, run_id = %holder.run_id, epoch = holder.epoch, "a Limit had nothing left for a run");
            }
        }
        Ok((taken, crossed))
    }

    /// Marks `crossing` sent at `now` after its Notification has been delivered
    /// (ADR 0041).
    ///
    /// # Errors
    ///
    /// When the ledger cannot be written.
    pub fn mark_threshold_sent(
        &self,
        crossing: &ThresholdCrossing,
        now: Timestamp,
    ) -> Result<(), LedgerError> {
        self.on(&mut None, false, |connection| {
            immediate(connection, |transaction| {
                transaction
                    .prepare_cached(
                        "UPDATE limit_thresholds SET sent_at = ?1
                         WHERE limit_id = ?2 AND period_start = ?3 AND threshold = ?4
                           AND limit_amount = ?5 AND sent_at IS NULL",
                    )?
                    .execute((
                        now.to_string(),
                        crossing.limit.id,
                        &crossing.period_start,
                        amount(crossing.threshold),
                        amount(crossing.limit_amount),
                    ))?;
                Ok(())
            })
        })?;
        Ok(())
    }

    /// Lists every active 100 % Limit "Needs you" item kept in the Usage ledger
    /// at `now`: an item leaves once its Limit's period starts again or once a
    /// person raises the Limit with room left (ADR 0041). Leaves an uncreated
    /// ledger uncreated.
    ///
    /// # Errors
    ///
    /// When the ledger cannot be read.
    pub fn needs_you_items(&self, now: Timestamp) -> Result<Vec<LedgerNeedsYou>, LedgerError> {
        let Some(items) = self.on(&mut None, false, |connection| {
            let limits: BTreeMap<LimitId, StoredLimit> = stored_limits(connection)?
                .into_iter()
                .filter(|stored| !is_group_redirect(stored))
                .map(|stored| (stored.id, stored))
                .collect();
            let mut statement = connection.prepare_cached(
                "SELECT limit_id, period_start, limit_amount, reached_at
                 FROM limit_needs_you ORDER BY reached_at, limit_id",
            )?;
            let rows: Vec<(LimitId, String, u64, String)> = statement
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        counted_value(row, 2)?,
                        row.get(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let mut active = Vec::new();
            for (limit_id, period_start, limit_amount, reached_at) in rows {
                let Some(stored) = limits.get(&limit_id) else {
                    continue;
                };
                let (current_key, bounds) = stored.period_key(now);
                if period_start != current_key {
                    continue;
                }
                let (charged, held) = counted(connection, stored.id, &current_key)?;
                let left = stored.amount.saturating_sub(charged.saturating_add(held));
                if stored.amount > limit_amount && left > 0 {
                    continue;
                }
                let Ok(reached_at) = reached_at.parse::<Timestamp>() else {
                    continue;
                };
                active.push(LedgerNeedsYou {
                    limit: stored.clone(),
                    period_start,
                    resets_at: bounds.map(|b| b.end),
                    limit_amount,
                    reached_at,
                });
            }
            Ok(active)
        })?
        else {
            return Ok(Vec::new());
        };
        Ok(items)
    }

    /// Gives back what is left of each Slice of `used`, on `kept` as
    /// [`Ledger::on`] writes, charging what its run used of it; a Slice no
    /// longer held, such as one a reclaimer charged, stays as it is.
    ///
    /// # Errors
    ///
    /// When the ledger cannot be written.
    fn give_back(
        &self,
        kept: &mut Option<Connection>,
        used: &[(SliceId, u64)],
    ) -> Result<(), LedgerError> {
        if used.is_empty() {
            return Ok(());
        }
        self.on_created(kept, |connection| {
            immediate(connection, |transaction| {
                let mut statement = transaction.prepare_cached(
                    "UPDATE slices SET charged = MIN(size, ?2), state = 'returned'
                     WHERE slice_id = ?1 AND state = 'held'",
                )?;
                for (slice, used) in used {
                    statement.execute((slice, amount(*used)))?;
                }
                Ok(())
            })
        })?;
        for (slice, used) in used {
            tracing::trace!(target: TARGET, transition = "give_back", slice = slice, used = used, "a run gave back a Slice");
        }
        Ok(())
    }

    /// Reclaims every held Slice whose run `probe` finds gone: charges what
    /// the run journaled under the Slice's epoch and what it may have
    /// charged beyond it in writes a power cut took, at most the Slice, so
    /// a Limit is over-charged rather than under-charged, or the
    /// whole Slice, marked for review, when its run state cannot be read.
    /// A ledger no engine created yet holds no Slice, and stays uncreated.
    ///
    /// # Errors
    ///
    /// When the ledger cannot be read or written.
    pub fn reclaim(&self, probe: &dyn Fn(&Holder) -> Probed) -> Result<Reclaimed, LedgerError> {
        let mut kept = None;
        let Some(held) = self.on(&mut kept, false, held_slices)? else {
            return Ok(Reclaimed::default());
        };
        let mut reclaimed = Reclaimed::default();
        for (holder, slices) in held {
            let probed = probe(&holder);
            let charges: Vec<(SliceId, u64, &'static str)> = match &probed {
                Probed::Live => continue,
                Probed::Gone { used, beyond } => slices
                    .iter()
                    .map(|slice| {
                        let used = used.get(&slice.id).copied().unwrap_or(0);
                        let charged = used.saturating_add(*beyond).min(slice.size);
                        (slice.id, charged, "reclaimed")
                    })
                    .collect(),
                Probed::Unreadable => slices
                    .iter()
                    .map(|slice| (slice.id, slice.size, "review"))
                    .collect(),
            };
            let (done, unsent) = self.on_created(&mut kept, |connection| {
                immediate(connection, |transaction| {
                    let mut statement = transaction.prepare_cached(
                        "UPDATE slices SET charged = ?2, state = ?3 WHERE slice_id = ?1 AND state = 'held'",
                    )?;
                    let mut done = Vec::new();
                    for (slice, charged, state) in &charges {
                        if statement.execute((slice, amount(*charged), state))? == 1 {
                            done.push((*slice, *charged, *state));
                        }
                    }
                    let unsent = if done.is_empty() {
                        Vec::new()
                    } else {
                        unsent_thresholds_for_slices(transaction, &done)?
                    };
                    Ok((done, unsent))
                })
            })?;
            reclaimed.unsent_thresholds.extend(unsent);
            for (slice, charged, state) in done {
                if state == "review" {
                    tracing::trace!(target: TARGET, transition = "mark_for_review", slice = slice, charged = charged, run_id = %holder.run_id, epoch = holder.epoch, "a dead run's Slice was charged in full for review");
                    reclaimed.for_review.push(slice);
                } else {
                    tracing::trace!(target: TARGET, transition = "reclaim", slice = slice, charged = charged, run_id = %holder.run_id, epoch = holder.epoch, "a dead run's Slice was reclaimed");
                    reclaimed.charged.push(slice);
                }
            }
        }
        Ok(reclaimed)
    }
}

/// Loads every threshold crossing recorded under any Slice in `done` that has
/// not yet been marked sent.
fn unsent_thresholds_for_slices(
    transaction: &Connection,
    done: &[(SliceId, u64, &'static str)],
) -> rusqlite::Result<Vec<ThresholdCrossing>> {
    let limits: BTreeMap<LimitId, StoredLimit> = stored_limits(transaction)?
        .into_iter()
        .map(|stored| (stored.id, stored))
        .collect();
    let mut query = transaction.prepare_cached(
        "SELECT limit_id, period_start, threshold, limit_amount, slice_id, crossed_at
         FROM limit_thresholds
         WHERE slice_id = ?1 AND sent_at IS NULL
         ORDER BY threshold",
    )?;
    let mut unsent = Vec::new();
    for (slice, _, _) in done {
        let rows: Vec<(LimitId, String, u64, u64, SliceId, String)> = query
            .query_map([slice], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    counted_value(row, 2)?,
                    counted_value(row, 3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        for (limit_id, period_start, threshold, limit_amount, slice_id, crossed_at) in rows {
            let Some(stored) = limits.get(&limit_id) else {
                continue;
            };
            let Ok(crossed_at) = crossed_at.parse::<Timestamp>() else {
                continue;
            };
            let (_, bounds) = stored.period_key(crossed_at);
            unsent.push(ThresholdCrossing {
                limit: stored.clone(),
                period_start,
                resets_at: bounds.map(|b| b.end),
                threshold,
                limit_amount,
                slice_id,
                crossed_at,
            });
        }
    }
    Ok(unsent)
}

/// Adds the row of `limit`, set at `now`, a managed Operator policy's of
/// `managed_major` when it names one.
fn insert_limit(
    connection: &Connection,
    limit: &Limit,
    managed_major: Option<&str>,
    now: Timestamp,
) -> rusqlite::Result<LimitId> {
    connection.prepare_cached(
        "INSERT INTO limits (scope_kind, scope_id, usage_kind, currency, period, time_zone, amount, must_understand, set_by, set_at, managed_major)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )?.execute(
        (
            &limit.scope.kind,
            &limit.scope.id,
            &limit.usage_kind,
            &limit.currency,
            limit.period.as_ref().map(|period| period.every.as_str()),
            limit.period.as_ref().map(|period| period.time_zone.as_str()),
            amount(limit.amount),
            limit.must_understand,
            limit.set_by.as_str(),
            now.to_string(),
            managed_major,
        ),
    )?;
    Ok(connection.last_insert_rowid())
}

/// Drops the Limit row `id`, its Slices, its threshold crossings and its
/// "Needs you" items.
fn drop_limit(connection: &Connection, id: LimitId) -> rusqlite::Result<()> {
    connection
        .prepare_cached("DELETE FROM limit_thresholds WHERE limit_id = ?1")?
        .execute([id])?;
    connection
        .prepare_cached("DELETE FROM limit_needs_you WHERE limit_id = ?1")?
        .execute([id])?;
    connection
        .prepare_cached("DELETE FROM slices WHERE limit_id = ?1")?
        .execute([id])?;
    connection
        .prepare_cached("DELETE FROM limits WHERE limit_id = ?1")?
        .execute([id])?;
    Ok(())
}

/// A Slice held under one run's holder.
struct HeldSlice {
    id: SliceId,
    size: u64,
}

fn held_slices(connection: &Connection) -> rusqlite::Result<BTreeMap<Holder, Vec<HeldSlice>>> {
    let mut statement = connection.prepare_cached(
        "SELECT slice_id, run_id, run_epoch, run_folder, size FROM slices WHERE state = 'held' ORDER BY slice_id",
    )?;
    let mut held: BTreeMap<Holder, Vec<HeldSlice>> = BTreeMap::new();
    let rows = statement.query_map([], |row| {
        Ok((
            Holder {
                run_id: row.get(1)?,
                epoch: counted_value(row, 2)?,
                folder: PathBuf::from(row.get::<_, String>(3)?),
            },
            HeldSlice {
                id: row.get(0)?,
                size: counted_value(row, 4)?,
            },
        ))
    })?;
    for row in rows {
        let (holder, slice) = row?;
        held.entry(holder).or_default().push(slice);
    }
    Ok(held)
}

/// The Limit `stored` with what `product`'s engine makes of it and its
/// Usage in the period that holds `now`.
fn limit_usage(
    connection: &Connection,
    stored: &StoredLimit,
    product: Product,
    now: Timestamp,
) -> rusqlite::Result<LimitUsage> {
    let (key, found) = stored.period_key(now);
    let (charged, held) = counted(connection, stored.id, &key)?;
    Ok(LimitUsage {
        limit: stored.limit(),
        standing: standing(stored, product),
        charged,
        held,
        left: stored.amount.saturating_sub(charged.saturating_add(held)),
        period_started_at: found.map(|found| point_in_time(found.start)),
        resets_at: found.map(|found| point_in_time(found.end)),
        managed_major: stored.managed_major.clone(),
    })
}

/// The Usage charged and held against the Limit `limit` in the period
/// `key`.
fn counted(connection: &Connection, limit: LimitId, key: &str) -> rusqlite::Result<(u64, u64)> {
    connection
        .prepare_cached(COUNTED)?
        .query_row((limit, key), |row| {
            Ok((counted_value(row, 0)?, counted_value(row, 1)?))
        })
}

fn stored_limits(connection: &Connection) -> rusqlite::Result<Vec<StoredLimit>> {
    // Kept prepared: each admission of a page reads the Limits (ADR 0138).
    let mut statement = connection.prepare_cached(
        "SELECT limit_id, scope_kind, scope_id, usage_kind, currency, period, time_zone, amount, must_understand, set_by, managed_major, set_at
         FROM limits ORDER BY limit_id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(StoredLimit {
            id: row.get(0)?,
            scope: LimitScope {
                kind: row.get(1)?,
                id: row.get(2)?,
            },
            usage_kind: row.get(3)?,
            currency: row.get(4)?,
            period: row.get(5)?,
            time_zone: row.get(6)?,
            amount: counted_value(row, 7)?,
            must_understand: row.get(8)?,
            set_by: row.get(9)?,
            managed_major: row.get(10)?,
            set_at: row.get(11)?,
        })
    })?;
    rows.collect()
}

/// A count the ledger stores as an integer, never negative.
fn counted_value(row: &Row<'_>, index: usize) -> rusqlite::Result<u64> {
    Ok(u64::try_from(row.get::<_, i64>(index)?).unwrap_or_default())
}

/// An amount as SQLite stores it.
fn amount(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

mod authority;
mod changes;
mod charging;
mod period;
mod run_limits;
mod sizing;
mod standing;
mod temporary;

#[cfg(test)]
mod tests;
