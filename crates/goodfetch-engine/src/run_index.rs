//! The Run index (ADRs 0031 and 0098): the per-user, per-major SQLite
//! catalog of every Run of either Product, which every engine writes when a
//! Run starts and when one of its axes changes, each row pointing at the
//! Run's own state, from which it can be rebuilt, naming the engine that
//! owns the Run while it is live, and saying whether its state is there.
//! Beside the Runs it keeps the items of "Needs you" a person dismissed,
//! so every engine of the major hides them (spec #592), and the domains
//! whose consent wall each Run met, which "Needs you" offers for
//! `consent.domains` (ADR 0048), and those on which a Run's refetch without
//! the site's stored data stopped, which "Needs you" lists (ADR 0052).
//! Several engines write it; WAL and a busy timeout let them take turns.
//! An engine opens it once, as a [`RunIndex`] (#1886): its writes on a
//! writer, an actor of the engine's owner that keeps its connection, and
//! its reads on that owner's blocking threads, on one connection they keep
//! beside the writer's, so a read never waits behind a write, and every
//! statement is prepared once on each. `runs reindex`, which runs without
//! an engine, opens it through an [`IndexFile`] whose calls block.
//!
//! Engines of several minors of the major open it at once, so it records
//! the lowest minor that can use it (ADR 0098), which each call reads and
//! checks in its own transaction: an engine that finds it raised past
//! itself stops using the index with the version refusal.
//!
//! Size: one concern, the SQLite Run index (`RunIndex` writer/reader handles,
//! offline `IndexFile`, and its prepared SQL queries for Runs, dismissals,
//! consent walls, and Wall allowance refetch stops) kept together so every
//! query shares the schema and minor-version gate.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_protocol::catalog::ProtocolVersion;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::formats::RUN_INDEX;
use goodfetch_protocol::run::{Completeness, Lifecycle, Presence, RunId, RunIndexRow, Verdict};
use goodfetch_protocol::settings::WALL_REFETCH_DOMAINS;
use rusqlite::{Connection, OptionalExtension as _, Row};
use tokio::sync::{broadcast, watch};

use crate::lowest_minor::{self, Opener, SqliteOpener, Transaction, TransactionError};
use crate::run_identity::RunIdentity;
use crate::run_state::RunStateError;
use crate::sqlite_store::{
    self, Access, Durability, File, Folder, KeptStore, Opening, StoreFile, Wait,
};
use crate::stored_time::StoredTime;
use crate::tasks::{ActorStopped, TaskOwner};

const SCHEMA: &[&str] = &[
    lowest_minor::FORMAT_TABLE,
    "CREATE TABLE IF NOT EXISTS runs (
        run_id TEXT NOT NULL PRIMARY KEY,
        location TEXT NOT NULL,
        kind TEXT NOT NULL,
        needs TEXT NOT NULL,
        tags TEXT NOT NULL,
        lifecycle TEXT NOT NULL,
        verdict TEXT,
        completeness TEXT,
        started_at TEXT NOT NULL,
        ended_at TEXT,
        owner TEXT,
        presence TEXT NOT NULL,
        progress_message TEXT,
        stop_reason TEXT,
        replayed INTEGER NOT NULL DEFAULT 0,
        run_instance TEXT
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS needs_you_dismissed (
        item TEXT NOT NULL PRIMARY KEY,
        dismissed_at TEXT NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS consent_walls (
        domain TEXT NOT NULL,
        run_id TEXT NOT NULL,
        seen_at TEXT NOT NULL,
        last_seen_at TEXT,
        last_seq INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (domain, run_id)
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS refetch_stops (
        domain TEXT NOT NULL,
        run_id TEXT NOT NULL,
        cause TEXT NOT NULL,
        project_file TEXT,
        stopped_at TEXT NOT NULL,
        PRIMARY KEY (domain, run_id)
    ) STRICT",
];

/// A row's columns, in the order [`row_of`] reads them.
macro_rules! columns {
    () => {
        "run_id, location, kind, needs, tags, lifecycle, verdict, completeness, started_at, ended_at, owner, presence, progress_message, stop_reason, replayed, run_instance"
    };
}

/// A Run's row, written in place of its earlier one.
const INSERT: &str = concat!(
    "INSERT INTO runs (",
    columns!(),
    ")
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
     ON CONFLICT (run_id) DO UPDATE SET
        location = excluded.location, kind = excluded.kind, needs = excluded.needs,
        tags = excluded.tags, lifecycle = excluded.lifecycle, verdict = excluded.verdict,
        completeness = excluded.completeness, started_at = excluded.started_at,
        ended_at = excluded.ended_at, owner = excluded.owner, presence = excluded.presence,
        progress_message = excluded.progress_message, stop_reason = excluded.stop_reason,
        replayed = excluded.replayed, run_instance = excluded.run_instance"
);

/// One Run's row.
const SELECT_ONE: &str = concat!("SELECT ", columns!(), " FROM runs WHERE run_id = ?1");

/// Every row, in Run ID order.
const SELECT_ALL: &str = concat!("SELECT ", columns!(), " FROM runs ORDER BY run_id");

/// The rows of the Runs a storage stop left stopped (ADR 0122) and present.
const STOPPED_BY_STORAGE: &str = concat!(
    "SELECT ",
    columns!(),
    " FROM runs
     WHERE lifecycle = ?1 AND presence = ?2
       AND json_extract(stop_reason, '$.kind') = 'resources'
       AND json_extract(stop_reason, '$.resource') = 'storage'
     ORDER BY run_id"
);

/// The rows of the Runs a Limit stopped (ADR 0041) and present.
const STOPPED_BY_LIMIT: &str = concat!(
    "SELECT ",
    columns!(),
    " FROM runs
     WHERE lifecycle = ?1 AND presence = ?2 AND json_extract(stop_reason, '$.kind') = 'limit'
     ORDER BY run_id"
);

/// The rows that name an owner, present.
const OWNED: &str = concat!(
    "SELECT ",
    columns!(),
    " FROM runs WHERE owner IS NOT NULL AND presence = ?1 ORDER BY run_id"
);

fn failed(path: &Path, error: &impl std::fmt::Display) -> RunStateError {
    RunStateError::Sqlite {
        path: path.to_owned(),
        message: error.to_string(),
    }
}

/// How many written Run index rows the live feed buffers for a subscriber
/// (such as a Group member feeding the Lead Daemon's group Run index).
const WRITE_FEED_CAPACITY: usize = 256;

/// JSON-RPC notification method carrying a consent-wall domain from a Browser
/// host back to its driving engine's Run index so "Needs you" lists it (ADR 0048).
pub const CONSENT_WALL_NOTIFICATION: &str = "$/consent_wall";

/// The Run index of one user and major, as one engine opens it: its writer
/// and the connection its reads keep, which its clones share.
#[derive(Clone, Debug)]
pub struct RunIndex {
    store: Arc<KeptStore<IndexFile>>,
    /// Live stream of rows written to this index.
    written: broadcast::Sender<RunIndexRow>,
    /// Bumped whenever consent wall observations change (recorded or erased).
    consent_walls_changed: Arc<watch::Sender<u64>>,
    /// Optional Browser-host outgoing mirror for consent walls.
    mirror: Arc<crate::sync::Mutex<Option<tokio::sync::mpsc::Sender<crate::wire::Line>>>>,
}

impl RunIndex {
    /// The index at `path`, as the engine of Product version `engine` opens
    /// it through the SQLite VFS named `vfs` (none in production, ADR
    /// 0060), its writer an actor of `owner` and its reads on `owner`'s
    /// blocking threads.
    pub fn of(
        path: PathBuf,
        engine: &ProductVersion,
        vfs: Option<String>,
        owner: Arc<TaskOwner>,
    ) -> Self {
        let file = IndexFile::new(path, opener(engine), vfs);
        let (written, _) = broadcast::channel(WRITE_FEED_CAPACITY);
        let (consent_walls_changed, _) = watch::channel(0);
        Self {
            store: Arc::new(KeptStore::of(file, "run-index-writer", owner)),
            written,
            consent_walls_changed: Arc::new(consent_walls_changed),
            mirror: Arc::new(crate::sync::Mutex::new(None)),
        }
    }

    /// Attaches the engine's settings so SQLite busy timeouts derive from
    /// `timeout.hello` (ADR 0059).
    #[must_use]
    pub(crate) fn with_settings(mut self, settings: crate::settings::Settings) -> Self {
        if let Some(store) = Arc::get_mut(&mut self.store)
            && let Some(file) = store.file_mut()
        {
            file.settings = Some(settings);
        }
        self
    }

    /// Attaches a Browser host outgoing connection so consent walls encountered
    /// on the host are mirrored back to the driving engine's Run index.
    pub(crate) fn attach_mirror(&self, outgoing: tokio::sync::mpsc::Sender<crate::wire::Line>) {
        *self.mirror.lock() = Some(outgoing);
    }

    /// Detaches the Browser host outgoing mirror when its connection ends.
    pub(crate) fn detach_mirror(&self) {
        *self.mirror.lock() = None;
    }

    /// Subscribes to rows written to this Run index after the call.
    pub(crate) fn subscribe_writes(&self) -> broadcast::Receiver<RunIndexRow> {
        self.written.subscribe()
    }

    /// Subscribes to consent wall observation changes (recordings and erasures).
    pub(crate) fn subscribe_consent_walls(&self) -> watch::Receiver<u64> {
        self.consent_walls_changed.subscribe()
    }

    /// Whether a call found the index's lowest minor raised past this
    /// engine (ADR 0098), told as it changes: it then never changes again.
    pub(crate) fn locked_out(&self) -> watch::Receiver<bool> {
        self.store.file().opener.locked_out()
    }

    /// Writes `row`, replacing the Run's earlier row.
    ///
    /// # Errors
    ///
    /// `Sqlite` when the index cannot be opened or written, or its writer
    /// stopped, `Format` when its marker refuses this engine.
    pub(crate) async fn write(&self, row: RunIndexRow) -> Result<(), RunStateError> {
        let broadcast = row.clone();
        self.store
            .write(None, move |file, connection| file.write(connection, &row))
            .await?;
        let _ = self.written.send(broadcast);
        Ok(())
    }

    /// The row of `run_id`, if the index lists the Run.
    ///
    /// # Errors
    ///
    /// As [`Self::write`], when the index cannot be opened or read.
    pub(crate) async fn read(&self, run_id: RunId) -> Result<Option<RunIndexRow>, RunStateError> {
        self.store
            .read(None, move |file, connection| file.read(connection, &run_id))
            .await
    }

    /// Every row, in Run ID order.
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub(crate) async fn rows(&self) -> Result<Vec<RunIndexRow>, RunStateError> {
        self.store.read(None, IndexFile::rows).await
    }

    /// Whether this engine may use the index, as a Run's start asks before
    /// it writes its row.
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub(crate) async fn check(&self) -> Result<(), RunStateError> {
        self.store.read(None, IndexFile::check).await
    }

    /// Marks the row of the discarded Run `run_id` *erased*, as
    /// [`IndexFile::erase`] does, and answers whether the index listed it.
    ///
    /// # Errors
    ///
    /// As [`IndexFile::erase`], and as [`Self::write`] when its writer
    /// stopped.
    pub(crate) async fn erase(&self, run_id: RunId) -> Result<bool, RunStateError> {
        let lookup = run_id.clone();
        let erased = self
            .store
            .write(None, move |file, connection| {
                file.erase(connection, &run_id)
            })
            .await?;
        if erased {
            self.consent_walls_changed
                .send_modify(|n| *n = n.wrapping_add(1));
            if let Ok(Some(row)) = self.read(lookup).await {
                let _ = self.written.send(row);
            }
        }
        Ok(erased)
    }

    /// The rows of the Runs a storage stop left stopped (ADR 0122), present,
    /// in Run ID order: "Needs you" lists them. An index not made yet lists
    /// none, and is not made.
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub(crate) async fn stopped_by_storage(&self) -> Result<Vec<RunIndexRow>, RunStateError> {
        self.store
            .read(Some(Vec::new()), |file, connection| {
                file.stopped_where(connection, STOPPED_BY_STORAGE)
            })
            .await
    }

    /// The rows of the Runs a Limit stopped (ADR 0041), present, in Run ID
    /// order: "Needs you" lists those whose Limit still has nothing left.
    /// An index not made yet lists none, and is not made.
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub(crate) async fn stopped_by_limit(&self) -> Result<Vec<RunIndexRow>, RunStateError> {
        self.store
            .read(Some(Vec::new()), |file, connection| {
                file.stopped_where(connection, STOPPED_BY_LIMIT)
            })
            .await
    }

    /// The items of "Needs you" a person dismissed, as the index keeps them,
    /// so that every engine of the major hides them. An index not made yet
    /// keeps none, and is not made.
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub(crate) async fn dismissed(&self) -> Result<BTreeSet<String>, RunStateError> {
        self.store
            .read(Some(BTreeSet::new()), |file, connection| {
                file.in_transaction(connection, Transaction::Read, |connection| {
                    connection
                        .prepare_cached("SELECT item FROM needs_you_dismissed")?
                        .query_map([], |row| row.get(0))?
                        .collect()
                })
            })
            .await
    }

    /// Records that a person dismissed the item `item` of "Needs you" at
    /// `at`.
    ///
    /// # Errors
    ///
    /// As [`Self::write`].
    pub(crate) async fn dismiss(&self, item: String, at: SystemTime) -> Result<(), RunStateError> {
        self.store
            .write(None, move |file, connection| {
                file.in_transaction(connection, Transaction::Write, |connection| {
                    connection
                        .prepare_cached(
                            "INSERT INTO needs_you_dismissed (item, dismissed_at) VALUES (?1, ?2)
                             ON CONFLICT (item) DO NOTHING",
                        )?
                        .execute((item.as_str(), StoredTime(at)))
                        .map(drop)
                })
            })
            .await
    }

    /// Forgets the dismissals of `items`, which no source lists any longer.
    ///
    /// # Errors
    ///
    /// As [`Self::write`].
    pub(crate) async fn forget_dismissed(&self, items: Vec<String>) -> Result<(), RunStateError> {
        self.store
            .write(None, move |file, connection| {
                file.in_transaction(connection, Transaction::Write, |connection| {
                    let mut forget = connection
                        .prepare_cached("DELETE FROM needs_you_dismissed WHERE item = ?1")?;
                    for item in &items {
                        forget.execute([item])?;
                    }
                    Ok(())
                })
            })
            .await
    }

    /// Records that the Run `run` met a consent wall on the registrable
    /// domain `domain` now, by its clock, preserving the earliest sighting
    /// while updating the latest sighting time and order so "Needs you" keeps
    /// accurate history across repeated Runs (ADR 0048; #4927). Ignored if
    /// `run` is already marked erased in the Run index.
    ///
    /// # Errors
    ///
    /// When the Run index cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the write began still records it.
    pub async fn record_consent_wall(
        &self,
        run: &RunIdentity,
        domain: String,
    ) -> Result<(), RunStateError> {
        let run_id = run.id().clone();
        let at = run.point_in_time();
        let mirrored_domain = domain.clone();
        let mirrored_run = run_id.clone();
        let recorded = self
            .store
            .write(None, move |file, connection| {
                file.in_transaction(connection, Transaction::Write, |connection| {
                    record_consent_wall_in(connection, &domain, &run_id, at)
                })
            })
            .await?;
        if !recorded {
            return Ok(());
        }
        self.consent_walls_changed
            .send_modify(|n| *n = n.wrapping_add(1));
        let sender = self.mirror.lock().clone();
        if let Some(sender) = sender {
            let payload = serde_json::json!({
                "run_id": mirrored_run.as_str(),
                "domain": mirrored_domain,
            });
            let bytes = crate::wire::notification_line(CONSENT_WALL_NOTIFICATION, &payload);
            let _ = sender.send(crate::wire::Line::from(bytes)).await;
        }
        Ok(())
    }

    /// Each domain whose consent wall a Run met, in domain order, with when
    /// one first met it and the last that did. An index not made yet keeps
    /// none, and is not made.
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub(crate) async fn consent_walls(&self) -> Result<Vec<ConsentWallSeen>, RunStateError> {
        self.store
            .read(Some(Vec::new()), |file, connection| {
                file.in_transaction(connection, Transaction::Read, consent_walls_in)
            })
            .await
    }

    /// Records that the refetch of the Run `run` stopped on the registrable
    /// domain `domain` now, by its clock, for `cause`, with the project
    /// configuration file its `wall.refetch_domains` came from, keeping the
    /// Run's first stop, so "Needs you" lists the domain (ADR 0052).
    ///
    /// # Errors
    ///
    /// When the Run index cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the write began still records it.
    pub async fn record_refetch_stop(
        &self,
        run: &RunIdentity,
        domain: String,
        cause: String,
    ) -> Result<(), RunStateError> {
        let at = run.point_in_time();
        let stop = RefetchStopped {
            domain,
            first_stopped: at,
            last_run: run.id().clone(),
            cause,
            project_file: run
                .settings()
                .and_then(|settings| settings.project_setting(WALL_REFETCH_DOMAINS.name))
                .map(str::to_owned),
        };
        self.store
            .write(None, move |file, connection| {
                file.in_transaction(connection, Transaction::Write, |connection| {
                    connection
                        .prepare_cached(
                            "INSERT INTO refetch_stops (domain, run_id, cause, project_file, stopped_at)
                             VALUES (?1, ?2, ?3, ?4, ?5)
                             ON CONFLICT (domain, run_id) DO NOTHING",
                        )?
                        .execute((
                            stop.domain.as_str(),
                            stop.last_run.as_str(),
                            stop.cause.as_str(),
                            stop.project_file.as_deref(),
                            StoredTime(at),
                        ))
                        .map(drop)
                })
            })
            .await
    }

    /// Each domain on which a Run's refetch stopped, in domain order, with
    /// when one first stopped there, and the last Run that did with its
    /// cause and project configuration file. An index not made yet keeps
    /// none, and is not made.
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub(crate) async fn refetch_stops(&self) -> Result<Vec<RefetchStopped>, RunStateError> {
        self.store
            .read(Some(Vec::new()), |file, connection| {
                file.in_transaction(connection, Transaction::Read, refetch_stops_in)
            })
            .await
    }

    /// Refetch stops recorded for `run_id` on `domain` (ADR 0052 and 0054),
    /// for moving per-domain Wall allowance state on Partition handoff.
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: performs a read-only query.
    pub async fn refetch_stops_for_run_domain(
        &self,
        run_id: &RunId,
        domain: &str,
    ) -> Result<Vec<RefetchStopped>, RunStateError> {
        let run_id_str = run_id.as_str().to_owned();
        let domain_str = domain.to_owned();
        self.store
            .read(Some(Vec::new()), move |file, connection| {
                file.in_transaction(connection, Transaction::Read, |connection| {
                    refetch_stops_for_run_domain_in(connection, &run_id_str, &domain_str)
                })
            })
            .await
    }

    /// Records a transferred [`RefetchStopped`] entry (from Partition handoff
    /// or `runs adopt`, ADRs 0052 and 0054).
    ///
    /// # Errors
    ///
    /// When the Run index cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting for confirmation; a queued write may
    /// still commit the row.
    pub async fn record_transferred_refetch_stop(
        &self,
        stop: RefetchStopped,
    ) -> Result<(), RunStateError> {
        self.store
            .write(None, move |file, connection| {
                file.in_transaction(connection, Transaction::Write, |connection| {
                    connection
                        .prepare_cached(
                            "INSERT INTO refetch_stops (domain, run_id, cause, project_file, stopped_at)
                             VALUES (?1, ?2, ?3, ?4, ?5)
                             ON CONFLICT (domain, run_id) DO NOTHING",
                        )?
                        .execute((
                            stop.domain.as_str(),
                            stop.last_run.as_str(),
                            stop.cause.as_str(),
                            stop.project_file.as_deref(),
                            StoredTime(stop.first_stopped),
                        ))
                        .map(drop)
                })
            })
            .await
    }

    /// Removes a transferred refetch stop row for `(run_id, domain)` from the
    /// old owner's Run index after Partition handoff (ADR 0054).
    ///
    /// # Errors
    ///
    /// When the Run index cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting for confirmation; a queued delete may
    /// still remove the row.
    pub async fn remove_refetch_stop(
        &self,
        run_id: &RunId,
        domain: &str,
    ) -> Result<(), RunStateError> {
        let run_id_str = run_id.as_str().to_owned();
        let domain_str = domain.to_owned();
        self.store
            .write(None, move |file, connection| {
                file.in_transaction(connection, Transaction::Write, |connection| {
                    connection
                        .prepare_cached(
                            "DELETE FROM refetch_stops WHERE run_id = ?1 AND domain = ?2",
                        )?
                        .execute((run_id_str.as_str(), domain_str.as_str()))
                        .map(drop)
                })
            })
            .await
    }

    /// Reads refetch stops recorded for `run_id` directly from a kept volume's
    /// `run-index.sqlite` file during offline `runs adopt` (ADRs 0052 and 0054).
    #[must_use]
    pub fn read_refetch_stops_file(index_path: &Path, run_id: &RunId) -> Vec<RefetchStopped> {
        let Ok(connection) = File::new(index_path, None).connect(Access::ReadOnly) else {
            return Vec::new();
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "the Run index store opens a one-off read-only connection during offline runs adopt (ADR 0138)"
        )]
        let Ok(mut stmt) = connection.prepare(
            "SELECT domain, stopped_at, run_id, cause, project_file
             FROM refetch_stops
             WHERE run_id = ?1
             ORDER BY domain",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([run_id.as_str()], decode_refetch_stopped) else {
            return Vec::new();
        };
        rows.flatten().collect()
    }
}

/// The Run index's file as one engine opens it: its path, the engine as an
/// opener of its format, and the VFS it opens through.
#[derive(Debug)]
pub(crate) struct IndexFile {
    path: PathBuf,
    opener: SqliteOpener,
    vfs: Option<String>,
    settings: Option<crate::settings::Settings>,
}

impl StoreFile for IndexFile {
    type Error = RunStateError;

    fn path(&self) -> &Path {
        &self.path
    }

    /// Opens the index, its tables made outside a transaction, as its
    /// lowest-minor marker is checked in each transaction instead (ADR
    /// 0098). Only a first open writes: a marker already there takes no
    /// write lock, so a read never waits behind another engine's write.
    fn open(&self) -> Result<Connection, RunStateError> {
        let failed = |error: &dyn std::fmt::Display| failed(&self.path, &error.to_string());
        let connection = File::new(&self.path, self.vfs.as_deref())
            .open(&Opening {
                folder: Folder::Make,
                access: Access::Create,
                wait: Wait::Busy(self.busy_timeout()),
                durability: Durability::SYNCED,
                counting: None,
                schema: None,
            })
            .map_err(|error| failed(&error))?;
        for statement in SCHEMA {
            sqlite_store::run_cached(&connection, statement).map_err(|error| failed(&error))?;
        }
        ensure_run_instance_column(&connection).map_err(|error| failed(&error))?;
        ensure_consent_walls_columns(&connection).map_err(|error| failed(&error))?;
        self.opener
            .initialize(&connection)
            .map_err(|error| failed(&error))?;
        Ok(connection)
    }

    /// As [`StoreFile::open`]: a read that opens a new index records its
    /// marker, and its deferred transactions take no write lock.
    fn open_read(&self) -> Result<Connection, RunStateError> {
        self.open()
    }

    fn stopped(&self, stopped: &ActorStopped) -> RunStateError {
        failed(&self.path, stopped)
    }
}

impl IndexFile {
    /// The index at `path`, as the engine of Product version `engine` opens
    /// it without an engine of its own, as `runs reindex` does.
    pub(crate) fn of(path: PathBuf, engine: &ProductVersion) -> Self {
        Self::new(path, opener(engine), None)
    }

    fn new(path: PathBuf, opener: Opener, vfs: Option<String>) -> Self {
        Self {
            path,
            opener: SqliteOpener::new(opener),
            vfs,
            settings: None,
        }
    }

    fn busy_timeout(&self) -> Duration {
        self.settings.as_ref().map_or_else(
            || crate::waits::Waits::catalog_defaults().store_busy_short,
            |settings| settings.waits_now().store_busy_short,
        )
    }

    fn in_transaction<T>(
        &self,
        connection: &Connection,
        mode: Transaction,
        work: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, RunStateError> {
        self.opener
            .transaction(connection, mode, work)
            .map_err(|error| match error {
                TransactionError::Sqlite(error) => failed(&self.path, &error),
                TransactionError::Refused(refusal) => RunStateError::refused(refusal),
            })
    }

    /// Writes `row` through `connection`, replacing the Run's earlier row.
    ///
    /// # Errors
    ///
    /// `Sqlite` when the index cannot be written, `Format` when its marker
    /// refuses this engine.
    pub(crate) fn write(
        &self,
        connection: &Connection,
        row: &RunIndexRow,
    ) -> Result<(), RunStateError> {
        self.in_transaction(connection, Transaction::Write, |connection| {
            insert(connection, row)
        })
    }

    /// The row of `run_id`, read through `connection`.
    fn read(
        &self,
        connection: &Connection,
        run_id: &RunId,
    ) -> Result<Option<RunIndexRow>, RunStateError> {
        self.in_transaction(connection, Transaction::Read, |connection| {
            connection
                .prepare_cached(SELECT_ONE)?
                .query_row([run_id.as_str()], row_of)
                .optional()
        })
    }

    /// Every row, in Run ID order, read through `connection`.
    ///
    /// # Errors
    ///
    /// As [`Self::write`], when the index cannot be read.
    pub(crate) fn rows(&self, connection: &Connection) -> Result<Vec<RunIndexRow>, RunStateError> {
        self.in_transaction(connection, Transaction::Read, |connection| {
            connection
                .prepare_cached(SELECT_ALL)?
                .query_map([], row_of)?
                .collect()
        })
    }

    fn check(&self, connection: &Connection) -> Result<(), RunStateError> {
        self.in_transaction(connection, Transaction::Read, |_| Ok(()))
    }

    /// Replaces every row with `rows`, in one transaction.
    ///
    /// # Errors
    ///
    /// As [`Self::write`]; the index is then left as it was.
    pub(crate) fn replace(
        &self,
        connection: &Connection,
        rows: &[RunIndexRow],
    ) -> Result<(), RunStateError> {
        self.in_transaction(connection, Transaction::Write, |connection| {
            connection.prepare_cached("DELETE FROM runs")?.execute([])?;
            for row in rows {
                insert(connection, row)?;
            }
            connection
                .prepare_cached(
                    "DELETE FROM consent_walls
                     WHERE run_id IN (SELECT run_id FROM runs WHERE presence = ?1)",
                )?
                .execute([Presence::Erased.as_str()])?;
            Ok(())
        })
    }

    /// Marks the row of the discarded Run `run_id` *erased*, without its
    /// owner, tags or status line, nor the domains whose consent walls it
    /// met or whose refetch stopped, then truncates the index's WAL with
    /// `wal_checkpoint(TRUNCATE)`, so that neither the index nor its `-wal`
    /// file keeps them (ADRs 0001 and 0036). Answers whether the index
    /// listed the Run.
    ///
    /// # Errors
    ///
    /// As [`Self::write`], and `Sqlite` when another engine's reader held
    /// the WAL through the busy timeout.
    fn erase(&self, connection: &Connection, run_id: &RunId) -> Result<bool, RunStateError> {
        let listed = self.in_transaction(connection, Transaction::Write, |connection| {
            connection
                .prepare_cached("DELETE FROM consent_walls WHERE run_id = ?1")?
                .execute([run_id.as_str()])?;
            connection
                .prepare_cached("DELETE FROM refetch_stops WHERE run_id = ?1")?
                .execute([run_id.as_str()])?;
            connection
                .prepare_cached(
                    "UPDATE runs SET presence = ?2, owner = NULL, tags = '[]', progress_message = NULL
                     WHERE run_id = ?1",
                )?
                .execute((run_id.as_str(), Presence::Erased.as_str()))
        })? > 0;
        let busy: i64 = connection
            .prepare_cached("PRAGMA wal_checkpoint(TRUNCATE)")
            .and_then(|mut checkpoint| checkpoint.query_row([], |row| row.get(0)))
            .map_err(|error| failed(&self.path, &error))?;
        if busy != 0 {
            return Err(failed(
                &self.path,
                &"another engine's reader held the Run index's WAL, so it was not truncated",
            ));
        }
        Ok(listed)
    }

    /// The rows of the Runs left stopped and present that `select`, one of
    /// [`STOPPED_BY_STORAGE`] and [`STOPPED_BY_LIMIT`], reads, in Run ID
    /// order.
    fn stopped_where(
        &self,
        connection: &Connection,
        select: &str,
    ) -> Result<Vec<RunIndexRow>, RunStateError> {
        self.in_transaction(connection, Transaction::Read, |connection| {
            connection
                .prepare_cached(select)?
                .query_map(
                    (Lifecycle::Stopped.as_str(), Presence::Present.as_str()),
                    row_of,
                )?
                .collect()
        })
    }

    /// The rows that name an owner and whose state is present, in Run ID
    /// order, read through `connection`: those of live Runs, and those an
    /// engine left when it ended unable to write them.
    ///
    /// # Errors
    ///
    /// As [`Self::write`], when the index cannot be read.
    pub(crate) fn owned(&self, connection: &Connection) -> Result<Vec<RunIndexRow>, RunStateError> {
        self.in_transaction(connection, Transaction::Read, |connection| {
            connection
                .prepare_cached(OWNED)?
                .query_map([Presence::Present.as_str()], row_of)?
                .collect()
        })
    }
}

/// The Run index as the engine of Product version `engine` opens it.
fn opener(engine: &ProductVersion) -> Opener {
    Opener::new(&RUN_INDEX, engine.major_minor())
}

fn text<T: serde::Serialize>(value: &T) -> String {
    match serde_json::to_value(value).expect("invariant: a row's value encodes") {
        serde_json::Value::String(text) => text,
        other => other.to_string(),
    }
}

fn parsed<T: serde::de::DeserializeOwned>(text: &str) -> rusqlite::Result<T> {
    serde_json::from_value(serde_json::Value::String(text.to_owned()))
        .or_else(|_| serde_json::from_str(text))
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn insert(connection: &Connection, row: &RunIndexRow) -> rusqlite::Result<()> {
    connection.prepare_cached(INSERT)?.execute((
        row.run_id.as_str(),
        &row.location,
        row.kind.as_str(),
        text(&row.needs),
        serde_json::to_string(&row.tags).expect("invariant: tags encode"),
        row.lifecycle.as_str(),
        row.verdict.as_ref().map(Verdict::as_str),
        row.completeness.map(Completeness::as_str),
        StoredTime(row.started_at),
        row.ended_at.map(StoredTime),
        row.owner
            .as_ref()
            .map(|owner| serde_json::to_string(owner).expect("invariant: an endpoint encodes")),
        row.presence.as_str(),
        row.progress_message.as_deref(),
        row.stop_reason
            .as_ref()
            .map(|reason| serde_json::to_string(reason).expect("invariant: a stop reason encodes")),
        row.replayed,
        row.run_instance
            .as_ref()
            .map(goodfetch_protocol::run::RunInstance::as_str),
    ))?;
    Ok(())
}

fn row_of(row: &Row<'_>) -> rusqlite::Result<RunIndexRow> {
    let owner: Option<String> = row.get(10)?;
    Ok(RunIndexRow {
        run_id: parsed(&row.get::<_, String>(0)?)?,
        location: row.get(1)?,
        kind: parsed(&row.get::<_, String>(2)?)?,
        needs: parsed(&row.get::<_, String>(3)?)?,
        tags: serde_json::from_str(&row.get::<_, String>(4)?)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?,
        lifecycle: parsed(&row.get::<_, String>(5)?)?,
        verdict: row
            .get::<_, Option<String>>(6)?
            .as_deref()
            .map(parsed)
            .transpose()?,
        completeness: row
            .get::<_, Option<String>>(7)?
            .as_deref()
            .map(parsed)
            .transpose()?,
        started_at: row.get::<_, StoredTime>(8)?.0,
        ended_at: row.get::<_, Option<StoredTime>>(9)?.map(|at| at.0),
        owner: owner
            .map(|owner| {
                serde_json::from_str(&owner)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
            })
            .transpose()?,
        presence: parsed(&row.get::<_, String>(11)?)?,
        progress_message: row.get(12)?,
        stop_reason: row
            .get::<_, Option<String>>(13)?
            .map(|reason| {
                serde_json::from_str(&reason)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
            })
            .transpose()?,
        replayed: row.get(14)?,
        run_instance: row
            .get::<_, Option<String>>(15)?
            .as_deref()
            .map(parsed)
            .transpose()?,
    })
}

/// Ensures older pre-release `run-index.sqlite` files carry the `run_instance`
/// column on `runs`.
#[expect(
    clippy::disallowed_methods,
    reason = "one-time DDL schema migration runs once when opening the run index"
)]
fn ensure_run_instance_column(connection: &Connection) -> rusqlite::Result<()> {
    let mut statement = connection.prepare("PRAGMA table_info(runs)")?;
    let columns: Vec<String> = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    if !columns.iter().any(|name| name == "run_instance") {
        connection.execute("ALTER TABLE runs ADD COLUMN run_instance TEXT", [])?;
    }
    Ok(())
}

/// Ensures older pre-release `run-index.sqlite` files carry the `last_seen_at`
/// and `last_seq` columns on `consent_walls` (#4927).
#[expect(
    clippy::disallowed_methods,
    reason = "one-time DDL schema migration runs once when opening the run index"
)]
fn ensure_consent_walls_columns(connection: &Connection) -> rusqlite::Result<()> {
    let mut statement = connection.prepare("PRAGMA table_info(consent_walls)")?;
    let columns: Vec<String> = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    if !columns.iter().any(|name| name == "last_seen_at") {
        connection.execute("ALTER TABLE consent_walls ADD COLUMN last_seen_at TEXT", [])?;
    }
    if !columns.iter().any(|name| name == "last_seq") {
        connection.execute(
            "ALTER TABLE consent_walls ADD COLUMN last_seq INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    Ok(())
}

/// Inserts or updates a consent wall sighting for `(domain, run_id)` at `at`,
/// keeping the earliest `seen_at` while advancing `last_seen_at` and monotonic
/// `last_seq`. Skips recording if `run_id` is already marked `erased` in
/// `runs` so late events cannot resurrect an erased sighting (#4927).
fn record_consent_wall_in(
    connection: &Connection,
    domain: &str,
    run_id: &RunId,
    at: SystemTime,
) -> rusqlite::Result<bool> {
    let erased = connection
        .prepare_cached("SELECT 1 FROM runs WHERE run_id = ?1 AND presence = ?2")?
        .query_row((run_id.as_str(), Presence::Erased.as_str()), |_| Ok(()))
        .optional()?
        .is_some();
    if erased {
        return Ok(false);
    }
    let existing: Option<(StoredTime, Option<StoredTime>)> = connection
        .prepare_cached(
            "SELECT seen_at, last_seen_at FROM consent_walls WHERE domain = ?1 AND run_id = ?2",
        )?
        .query_row((domain, run_id.as_str()), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    let (first_seen, last_seen) = match existing {
        Some((seen, last)) => {
            let prev_last = last.map_or(seen.0, |time| time.0);
            (seen.0.min(at), prev_last.max(at))
        }
        None => (at, at),
    };
    let next_seq: i64 = connection
        .prepare_cached("SELECT COALESCE(MAX(last_seq), 0) + 1 FROM consent_walls")?
        .query_row([], |row| row.get(0))?;
    connection
        .prepare_cached(
            "INSERT INTO consent_walls (domain, run_id, seen_at, last_seen_at, last_seq)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (domain, run_id) DO UPDATE SET
                 seen_at = excluded.seen_at,
                 last_seen_at = excluded.last_seen_at,
                 last_seq = excluded.last_seq",
        )?
        .execute((
            domain,
            run_id.as_str(),
            StoredTime(first_seen),
            StoredTime(last_seen),
            next_seq,
        ))?;
    Ok(true)
}

/// The format version and lowest minor the Run index at `path` records
/// (ADR 0098), read without opening it for writes; none when it is not
/// there or cannot be read. It blocks: run it under a blocking policy.
///
/// It opens the file for this one read rather than through a [`RunIndex`]
/// (#1886): the Daemon's pick of an executable asks it, before any engine
/// runs or while none is in the process, and it must see a marker another
/// engine raised since, which no connection kept for later could promise.
pub(crate) fn marker(path: &Path) -> Option<(ProtocolVersion, u16)> {
    if !path.is_file() {
        return None;
    }
    let connection = File::new(path, None).connect(Access::ReadOnly).ok()?;
    lowest_minor::read_sqlite(&connection, RUN_INDEX.name)
        .ok()
        .flatten()
        .map(|marker| (marker.version, marker.lowest_minor))
}

/// A domain whose consent wall the Runs met, as the Run index keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConsentWallSeen {
    /// The registrable domain.
    pub(crate) domain: String,
    /// When a Run first met it.
    pub(crate) first_seen: SystemTime,
    /// The last Run that met it.
    pub(crate) last_run: RunId,
}

/// Each domain whose consent wall a surviving Run met, grouped in domain order
/// with real `SystemTime` ordering for earliest `first_seen` and latest
/// `(last_seen_at, last_seq, run_id)` (#4927).
fn consent_walls_in(connection: &Connection) -> rusqlite::Result<Vec<ConsentWallSeen>> {
    let mut statement = connection.prepare_cached(
        "SELECT cw.domain, cw.run_id, cw.seen_at, cw.last_seen_at, cw.last_seq
         FROM consent_walls AS cw
         WHERE NOT EXISTS (
             SELECT 1 FROM runs AS r
             WHERE r.run_id = cw.run_id AND r.presence = ?1
         )
         ORDER BY cw.domain",
    )?;
    let rows = statement.query_map([Presence::Erased.as_str()], |row| {
        let domain: String = row.get(0)?;
        let run: String = row.get(1)?;
        let seen_at = row.get::<_, StoredTime>(2)?.0;
        let last_seen_at = row
            .get::<_, Option<StoredTime>>(3)?
            .map_or(seen_at, |time| time.0);
        let last_seq: i64 = row.get(4)?;
        let run_id = RunId::parse(&run).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        Ok((domain, run_id, seen_at, last_seen_at, last_seq))
    })?;
    let mut grouped: BTreeMap<String, (SystemTime, (SystemTime, i64, RunId))> = BTreeMap::new();
    for entry in rows {
        let (domain, run_id, seen_at, last_seen_at, last_seq) = entry?;
        grouped
            .entry(domain)
            .and_modify(|(first_seen, latest)| {
                if seen_at < *first_seen {
                    *first_seen = seen_at;
                }
                if (last_seen_at, last_seq, &run_id) > (latest.0, latest.1, &latest.2) {
                    *latest = (last_seen_at, last_seq, run_id.clone());
                }
            })
            .or_insert_with(|| (seen_at, (last_seen_at, last_seq, run_id)));
    }
    Ok(grouped
        .into_iter()
        .map(|(domain, (first_seen, (_, _, last_run)))| ConsentWallSeen {
            domain,
            first_seen,
            last_run,
        })
        .collect())
}

/// A domain on which the Runs' refetch without the site's stored data
/// stopped, as the Run index keeps it (ADR 0052).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefetchStopped {
    /// The registrable domain.
    pub domain: String,
    /// When a Run's refetch first stopped there.
    pub first_stopped: SystemTime,
    /// The last Run whose refetch stopped there.
    pub last_run: RunId,
    /// What stopped that Run's refetch: the Block cause, the `401` or `403`
    /// status, or the login page.
    pub cause: String,
    /// The project configuration file that Run's `wall.refetch_domains`
    /// came from, if it did.
    pub project_file: Option<String>,
}

fn decode_refetch_stopped(row: &rusqlite::Row<'_>) -> rusqlite::Result<RefetchStopped> {
    let run: String = row.get(2)?;
    Ok(RefetchStopped {
        domain: row.get(0)?,
        first_stopped: row.get::<_, StoredTime>(1)?.0,
        last_run: RunId::parse(&run).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        cause: row.get(3)?,
        project_file: row.get(4)?,
    })
}

fn refetch_stops_for_run_domain_in(
    connection: &Connection,
    run_id: &str,
    domain: &str,
) -> rusqlite::Result<Vec<RefetchStopped>> {
    connection
        .prepare_cached(
            "SELECT domain, stopped_at, run_id, cause, project_file
             FROM refetch_stops
             WHERE run_id = ?1 AND domain = ?2
             ORDER BY domain",
        )?
        .query_map((run_id, domain), decode_refetch_stopped)?
        .collect()
}

/// Each domain on which a Run's refetch stopped, read through
/// `connection`.
fn refetch_stops_in(connection: &Connection) -> rusqlite::Result<Vec<RefetchStopped>> {
    connection
        .prepare_cached(
            "SELECT stops.domain,
                    (SELECT MIN(first.stopped_at) FROM refetch_stops AS first
                     WHERE first.domain = stops.domain),
                    stops.run_id, stops.cause, stops.project_file
             FROM refetch_stops AS stops
             WHERE stops.run_id = (SELECT last.run_id FROM refetch_stops AS last
                                   WHERE last.domain = stops.domain
                                   ORDER BY last.stopped_at DESC, last.run_id DESC LIMIT 1)
             ORDER BY stops.domain",
        )?
        .query_map([], decode_refetch_stopped)?
        .collect()
}

/// A row whose presence is `presence`, and that names no owner unless its
/// state is there.
pub(crate) fn kept_as(row: RunIndexRow, presence: Presence) -> RunIndexRow {
    RunIndexRow {
        owner: row.owner.filter(|_| presence == Presence::Present),
        presence,
        ..row
    }
}

#[cfg(test)]
mod tests;
