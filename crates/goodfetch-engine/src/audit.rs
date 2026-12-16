//! The Audit log (ADRs 0016, 0055, 0066 and 0098): one per-user SQLite
//! store in Goodfetch home, outside the per-major folders, to which every
//! engine of the user appends, whatever its major or Product, through
//! [`AuditLog::record`]: every area records its security events there, by
//! a kind `goodfetch-protocol` registers. It is append-only: nothing in the
//! engine updates or deletes an entry, and the store's own triggers refuse
//! both to any connection that has not dropped them.
//!
//! Each entry is chained to the one before it, its hash being
//! `SHA-256(previous hash ‖ RFC 8785 canonical JSON of the entry)`, the
//! first one's previous hash 32 zero bytes; the store keeps each entry as
//! that canonical text beside its hash, so an engine verifies entries of a
//! newer minor whose fields it does not know. After each append, the chain's
//! head (the last sequence and its hash) is written to a head file beside
//! the store, so a truncated tail fails [`AuditLog::verify`]. A head file
//! behind the store, as one engine leaves it when another appended between
//! its commit and its head write, still verifies.
//!
//! The store opens through a VFS named by a value, none in production, and
//! is of the Usage ledger's family: its major never changes and a newer
//! minor only adds. Its writes go to one writer, an actor of the owner it is
//! given, which opens the store at its first write and keeps it open, its
//! statements prepared, and the chain's tail its last commit left, which it
//! reads back only once another engine committed (#1886). Its reads,
//! [`AuditLog::verify`] and [`AuditLog::export`], block: callers run them
//! under their owner's blocking policy.
//!
//! Size: one concern, the one store's hash chain, written by the append and
//! the prune and read by the verify and the export, so the chain's rules
//! read side by side.

use std::collections::BTreeSet;
use std::fs::{File as FsFile, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::sync::Mutex;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::audit::{
    AUDIT_LOG_ANCHOR, AUDIT_LOG_PRUNED, AUDIT_RETENTION, Actor, AuditEntry, AuditVerified,
    ExportedAuditEntry,
};
use goodfetch_protocol::catalog::{SharedType, SharedTypeValue};
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::formats::{AUDIT_LOG, Compatibility};
use goodfetch_protocol::group::PeerAuditEntry;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_protocol::settings::edit::SettingDiff;
use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, OptionalExtension as _};
use tokio::sync::broadcast;

use crate::sqlite_store::run_cached;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::clock::Clock;
use crate::durable;
use crate::home::Home;
use crate::settings::{Settings, policy_version};
use crate::sqlite_store::{
    Access, Counting, Durability, File, Folder, OpenError, Opening, Schema, Synchronous, Wait,
};
use crate::tasks::{StateActor, TaskOwner};

/// How its commits reach the disk: as a synced per-user store's, but for its
/// tables' commit, unsynced (#2117).
///
/// Safety invariant (D4, #4220): `sqlite_wal::enter` switches the new file to
/// WAL mode and syncs page 1 before `opening: Synchronous::Off` runs
/// `Schema::create` in a single `IMMEDIATE` transaction into the WAL. A power
/// cut before the first entry can only drop, tear, or reorder unsynced WAL
/// frames (or the unsynced `-wal` directory entry); SQLite's cumulative WAL
/// frame checksums reject any partial transaction and reopen cleanly to the
/// synced empty WAL database, where the next open recreates the schema
/// idempotently with zero acknowledged entries lost. Proven across seeded
/// `CrashVfs` power cuts in `audit::tests`.
const DURABILITY: Durability = Durability {
    opening: Synchronous::Off,
    ..Durability::SYNCED
};

/// The previous hash of the first entry.
const NO_PREVIOUS: [u8; 32] = [0; 32];

/// The tables and triggers of this version. A newer minor only adds tables
/// and columns, each column with a default, so these statements keep
/// working on its files.
const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS entries (
        sequence INTEGER NOT NULL PRIMARY KEY,
        entry TEXT NOT NULL,
        hash TEXT NOT NULL
    ) STRICT",
    "CREATE TRIGGER IF NOT EXISTS entries_never_updated BEFORE UPDATE ON entries
        BEGIN SELECT RAISE(ABORT, 'the Audit log is append-only'); END",
    NEVER_DELETED,
];

/// The trigger that refuses a deletion, which a pruning alone drops and
/// creates again within its transaction.
const NEVER_DELETED: &str =
    "CREATE TRIGGER IF NOT EXISTS entries_never_deleted BEFORE DELETE ON entries
        BEGIN SELECT RAISE(ABORT, 'the Audit log is append-only'); END";

/// Why the Audit log could not be read or written.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AuditError {
    /// SQLite failed; the append committed nothing.
    #[error("the Audit log at `{path}`: {message}")]
    Sqlite {
        /// The store's file.
        path: PathBuf,
        /// SQLite's message.
        message: String,
    },
    /// The head file could not be written.
    #[error("the Audit log's head file at `{path}`: {message}")]
    Head {
        /// The head file.
        path: PathBuf,
        /// The OS's message.
        message: String,
    },
    /// The store is of another major of the format (ADR 0030).
    #[error("the Audit log is {found}, which this engine cannot read")]
    Format {
        /// The store's version.
        found: String,
        /// What this engine makes of it.
        compatibility: Compatibility,
    },
    /// The log's writer is not running, as its owner stopped or the OS
    /// refused its thread; a write it was given may be in the log.
    #[error("the Audit log's writer at `{path}` is not running: {message}")]
    Writer {
        /// The store's file.
        path: PathBuf,
        /// Why.
        message: String,
    },
}

/// Where an entry's event came from: who did it, the settings layer it
/// came through and the Run it happened in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    /// Who did it.
    pub actor: Actor,
    /// The surface they did it through, if any.
    pub surface: Option<Surface>,
    /// The settings layer it came through, if one applies.
    pub layer: Option<SettingsLayer>,
    /// The Run it happened in, if any.
    pub run_id: Option<RunId>,
}

/// An entry to append with others in one commit
/// ([`AuditLog::record_together`]): its event's origin, its kind, a value of
/// the shared type `audit_kind`, and its details.
#[derive(Clone)]
pub struct NewEntry {
    /// Where its event came from.
    pub origin: Origin,
    /// Its kind.
    pub kind: &'static SharedTypeValue,
    /// What it holds.
    pub details: Value,
    /// Whether it is chained whatever its Run, as the record of a switch
    /// that unchains a Run is (ADR 0016); otherwise it is unchained when its
    /// Run is (see [`AuditLog::unchain`]).
    pub always_chained: bool,
}

/// Where the engine also sends each entry it appends, its hash with it,
/// once the store holds it: the Audit log's OpenTelemetry events, which an
/// executable whose `audit.otlp` is on installs (ADR 0016). Sending never
/// blocks the append, and an entry it fails to send stays in the store.
#[derive(Clone)]
pub struct AuditEvents(Arc<SendEntry>);

/// What sends an entry: called with the entry and its line of an export.
type SendEntry = dyn Fn(&ExportedAuditEntry, &str) + Send + Sync;

impl AuditEvents {
    /// Events that `send` sends, called with each new entry and its line of
    /// an export, a JSON object of the same fields as the line `audit
    /// export` writes, made from the text the append stored rather than
    /// encoded again (#1886), on the writer's thread.
    pub fn new(send: impl Fn(&ExportedAuditEntry, &str) + Send + Sync + 'static) -> Self {
        Self(Arc::new(send))
    }
}

impl std::fmt::Debug for AuditEvents {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AuditEvents")
    }
}

/// The head file's content: the last sequence and its hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Head {
    sequence: u64,
    hash: String,
}

/// Bounded capacity of the in-process broadcast channel carrying newly
/// appended entries to a Group member's peer-link Audit feeder (ADR 0055).
const APPEND_BROADCAST_CAPACITY: usize = 256;

/// Table created lazily on the Lead Daemon's Audit log on its first
/// peer-link append to deduplicate each Group member's entries atomically
/// with the entry write (ADR 0055, issue 671).
const MEMBER_PROGRESS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS member_progress (
    member TEXT NOT NULL PRIMARY KEY,
    last_sequence INTEGER NOT NULL
) STRICT";

const SELECT_MEMBER_PROGRESS: &str = "SELECT last_sequence FROM member_progress WHERE member = ?1";

const UPSERT_MEMBER_PROGRESS: &str = "INSERT INTO member_progress (member, last_sequence)
    VALUES (?1, ?2)
    ON CONFLICT (member) DO UPDATE SET last_sequence = excluded.last_sequence";

/// Table created lazily on the Audit log on its first idempotent settings-edit
/// recovery append to deduplicate recovered entries atomically with the entry
/// write (spec #4878, issue #4941). Generic [`AuditLog::record`] and
/// [`AuditLog::record_together`] never touch this table (E2).
const IDEMPOTENT_ENTRIES_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS idempotent_entries (
    key TEXT NOT NULL PRIMARY KEY,
    sequence INTEGER NOT NULL
) STRICT";

const SELECT_IDEMPOTENT_ENTRY: &str = "SELECT sequence FROM idempotent_entries WHERE key = ?1";

const INSERT_IDEMPOTENT_ENTRY: &str =
    "INSERT INTO idempotent_entries (key, sequence) VALUES (?1, ?2)";

const SELECT_LATEST_HEAD: &str =
    "SELECT sequence, hash FROM entries ORDER BY sequence DESC LIMIT 1";

/// Outcome of an idempotent Audit log append keyed by a durable recovery key
/// (spec #4878, issue #4941).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IdempotentAppendOutcome {
    /// Appended as a new chained entry.
    Recorded(AuditEntry),
    /// Already appended earlier; the head file was verified/repaired with no duplicate.
    AlreadyRecorded { sequence: u64 },
}

/// Outcome of appending one Group member's Audit log entry at the Lead Daemon
/// (ADR 0055, issue 671).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemberAppendOutcome {
    /// Appended as a new entry tagged with its sending Group member.
    Appended {
        /// The entry written to the Lead Daemon's Audit log.
        entry: AuditEntry,
        /// The highest member-local sequence now recorded for this member.
        highest_member_sequence: u64,
    },
    /// Already appended earlier (idempotent retry); skipped without duplicating.
    Duplicate {
        /// The highest member-local sequence already recorded for this member.
        highest_member_sequence: u64,
    },
}

/// The Audit log of one user: its store, with its writer, and the Runs
/// whose entries it writes unchained. Clones share both.
#[derive(Clone, Debug)]
pub struct AuditLog {
    store: Arc<Store>,
    writer: Arc<StateActor<Held>>,
    /// The Runs whose entries are written unchained, shared by its clones.
    unchained: Arc<Mutex<BTreeSet<RunId>>>,
    /// This engine's Group member name when in a Daemon group (ADR 0055).
    group_member: Arc<Mutex<Option<String>>>,
    /// Broadcasts newly committed local entries to the Daemon group feeder.
    appended_tx: broadcast::Sender<AuditEntry>,
}

/// The store of an Audit log: its file, its head file, the VFS it opens
/// through, the settings from whose snapshot of the machine's settings its
/// `audit.retention` is read, where its entries are sent, and where its
/// work is counted.
#[derive(Clone, Debug)]
struct Store {
    path: PathBuf,
    head: PathBuf,
    vfs: Option<String>,
    retained_under: Option<Settings>,
    events: Option<AuditEvents>,
    work: CountedWork,
}

/// The name of the log's writer: an actor of its owner, started by the
/// first write, which every clone of the log shares.
const WRITER: &str = "audit-log-writer";

/// What the writer holds between its writes: its connection, opened by its
/// first, the tail its last commit left, and whether it opened the store
/// before, so an open after a failure counts as an entry's work, not the
/// log's (ADR 0140's E2).
#[derive(Debug, Default)]
struct Held {
    connection: Option<Connection>,
    tail: Option<Tail>,
    opened: bool,
    member_progress_ready: bool,
    idempotent_entries_ready: bool,
}

/// Where the chain ends: the sequence the next entry takes, the hash a
/// chained one chains to, and the store's `data_version` when it was read,
/// which only another connection's commit changes, so a tail of the same
/// version is still the store's.
#[derive(Clone, Copy, Debug)]
struct Tail {
    next: u64,
    previous: [u8; 32],
    version: i64,
}

impl AuditLog {
    /// The Audit log of `home`, opened through the SQLite VFS named `vfs`
    /// (none in production, ADR 0060), written by an actor of `owner`.
    pub fn of(home: &Home, vfs: Option<String>, owner: Arc<TaskOwner>) -> Self {
        let state_owner = owner.state_owner();
        let unchained = Arc::new(Mutex::owned(BTreeSet::new(), state_owner.clone()));
        let group_member = Arc::new(Mutex::owned(None, state_owner));
        let (appended_tx, _) = broadcast::channel(APPEND_BROADCAST_CAPACITY);
        Self {
            store: Arc::new(Store {
                path: home.audit_log(),
                head: home.audit_log_head(),
                vfs,
                retained_under: None,
                events: None,
                work: CountedWork::default(),
            }),
            writer: Arc::new(StateActor::of(WRITER, owner)),
            unchained,
            group_member,
            appended_tx,
        }
    }

    /// Sets or clears this engine's Group member name (ADR 0055). When set,
    /// entries recorded through [`AuditLog::record`] and
    /// [`AuditLog::record_together`] are tagged with this member.
    pub fn set_group_member(&self, member: Option<String>) {
        *self.group_member.lock() = member;
    }

    /// This engine's Group member name when it belongs to a Daemon group.
    #[must_use]
    pub fn group_member(&self) -> Option<String> {
        self.group_member.lock().clone()
    }

    /// Subscribes to newly committed local entries so a Group member's peer
    /// feeder forwards them to the Lead Daemon (ADR 0055).
    #[must_use]
    pub fn subscribe_appends(&self) -> broadcast::Receiver<AuditEntry> {
        self.appended_tx.subscribe()
    }

    /// Its store, to configure: the log then writes through a writer of its
    /// own, whose connection counts and sends as the store now says.
    fn configured(&mut self) -> &mut Store {
        self.writer = Arc::new(self.writer.fresh());
        Arc::make_mut(&mut self.store)
    }

    /// The same, its Counted work counted on `work` (ADR 0140): each
    /// configuration read, store open, prune pass, transaction and head-file
    /// write of its entries.
    #[must_use]
    pub fn counting_on(mut self, work: CountedWork) -> Self {
        self.configured().work = work;
        self
    }

    /// Writes every later entry of `run_id` unchained, as a Run whose
    /// `security.audit_chain` is off has them (ADR 0016), here and in every
    /// clone of this log, but those [`AuditLog::record_together`] records
    /// as `always_chained`;
    /// answers whether the Run was chained until now.
    pub fn unchain(&self, run_id: RunId) -> bool {
        self.unchained.lock().insert(run_id)
    }

    /// Chains every later entry of `run_id` again; answers whether it was
    /// unchained.
    pub fn rechain(&self, run_id: &RunId) -> bool {
        self.unchained.lock().remove(run_id)
    }

    /// Whether the entries of `run_id` are written unchained.
    fn is_unchained(&self, run_id: Option<&RunId>) -> bool {
        run_id.is_some_and(|run_id| self.unchained.lock().contains(run_id))
    }

    /// The same, each entry it appends also sent to `events`.
    #[must_use]
    pub fn sending_to(mut self, events: Option<AuditEvents>) -> Self {
        self.configured().events = events;
        self
    }

    /// The same, its passes started by [`AuditLog::start_pruning`] pruning
    /// what the `audit.retention` of the snapshot `settings` keeps of the
    /// machine's settings prunes, as the snapshot is at each pass: no pass
    /// reads a settings file (ADR 0140); without it, nothing is ever pruned
    /// but through [`AuditLog::prune`].
    #[must_use]
    pub fn retained_under(mut self, settings: Settings) -> Self {
        self.configured().retained_under = Some(settings);
        self
    }

    /// Its store's file.
    pub fn path(&self) -> &Path {
        &self.store.path
    }

    /// Its head file.
    pub fn head_path(&self) -> &Path {
        &self.store.head
    }

    /// Appends an entry of `kind`, a value of the shared type `audit_kind`,
    /// holding `details`, from `origin`, recorded at `now`, chained to the
    /// last chained entry, or unchained when its Run is (see
    /// [`AuditLog::unchain`]), then writes the head file; answers the
    /// entry. It prunes nothing: [`AuditLog::start_pruning`] does (ADR 0140).
    ///
    /// # Errors
    ///
    /// When the store or the head file cannot be written, the store is of
    /// another major, or its writer is not running.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the entry appended.
    pub async fn record(
        &self,
        origin: &Origin,
        kind: &'static SharedTypeValue,
        details: Value,
        now: Timestamp,
    ) -> Result<AuditEntry, AuditError> {
        let chained = !self.is_unchained(origin.run_id.as_ref());
        let mut recorded = self
            .commit_entries(vec![(origin.clone(), kind, details, chained)], now)
            .await?;
        recorded
            .pop()
            .ok_or_else(|| self.store.failed(&"the append answered no entry"))
    }

    /// Appends `entries` in their order, in one transaction with one sync,
    /// each chained as [`AuditLog::record`] chains it unless it is
    /// `always_chained`, then writes the head file once after the last;
    /// answers them. A Run's switched-off controls are recorded so
    /// as it starts (#2110): together, rather than a commit, a sync and a
    /// connection's close each.
    ///
    /// # Errors
    ///
    /// As [`AuditLog::record`]: none of them is appended then.
    ///
    /// # Cancel safety
    ///
    /// As [`AuditLog::record`].
    pub async fn record_together(
        &self,
        entries: Vec<NewEntry>,
        now: Timestamp,
    ) -> Result<Vec<AuditEntry>, AuditError> {
        let entries = entries
            .into_iter()
            .map(|entry| {
                let chained =
                    entry.always_chained || !self.is_unchained(entry.origin.run_id.as_ref());
                (entry.origin, entry.kind, entry.details, chained)
            })
            .collect();
        self.commit_entries(entries, now).await
    }

    /// Appends `entries` on the writer, as [`Store::commit_entries`] does.
    async fn commit_entries(
        &self,
        entries: Vec<Appended>,
        now: Timestamp,
    ) -> Result<Vec<AuditEntry>, AuditError> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let group_member = self.group_member();
        let appended_tx = self.appended_tx.clone();
        self.write(move |store, held| {
            let recorded = store.commit_entries(held, entries, now, group_member.as_deref())?;
            if appended_tx.receiver_count() > 0 {
                for entry in &recorded {
                    if !is_local_maintenance_kind(&entry.kind) {
                        let _ = appended_tx.send(entry.clone());
                    }
                }
            }
            Ok(recorded)
        })
        .await
    }

    /// Appends one entry received from Group member `member` over the peer
    /// link on the Lead Daemon's single writer, one transaction per entry
    /// (ADRs 0055 and 0140, issue 671). Retries carrying a `member_sequence`
    /// already recorded for `member` are skipped idempotently.
    ///
    /// # Errors
    ///
    /// When the store or head file cannot be written, the store is of another
    /// major, or the writer is not running.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the entry appended.
    pub async fn record_from_member(
        &self,
        member: String,
        entry: PeerAuditEntry,
    ) -> Result<MemberAppendOutcome, AuditError> {
        self.write(move |store, held| store.commit_member_entry(held, &member, entry))
            .await
    }

    /// Appends one chained entry atomically keyed by `key` so recovery retries
    /// never duplicate an entry already committed before a head-file failure or
    /// crash (spec #4878, issue #4941). Generic [`AuditLog::record`] never
    /// touches the idempotency table (E2).
    ///
    /// # Errors
    ///
    /// When the store or head file cannot be written, the store is of another
    /// major, or the writer is not running.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the entry appended; retrying with the same
    /// `key` observes [`IdempotentAppendOutcome::AlreadyRecorded`].
    pub(crate) async fn record_idempotent(
        &self,
        key: String,
        origin: Origin,
        kind: String,
        details: Value,
        now: Timestamp,
    ) -> Result<IdempotentAppendOutcome, AuditError> {
        let group_member = self.group_member();
        let appended_tx = self.appended_tx.clone();
        self.write(move |store, held| {
            let outcome = store.commit_idempotent_entry(
                held,
                &key,
                origin,
                kind,
                details,
                now,
                group_member.as_deref(),
            )?;
            if let IdempotentAppendOutcome::Recorded(ref entry) = outcome
                && appended_tx.receiver_count() > 0
                && !is_local_maintenance_kind(&entry.kind)
            {
                let _ = appended_tx.send(entry.clone());
            }
            Ok(outcome)
        })
        .await
    }

    /// Starts its pruning, a task of `owner` until `owner` stops: a pass
    /// now, as the engine starts, then one a day on `clock`, each pruning
    /// what the `audit.retention` it is retained under sets then, at the
    /// time `clock` reads (ADR 0140). No append prunes, so an entry past the
    /// retention may stay up to a day longer. A pass that fails is logged,
    /// and the next day's tries again.
    pub fn start_pruning(&self, clock: Clock, owner: &TaskOwner) {
        let log = self.clone();
        let token = owner.token().clone();
        let recovery_owner = Arc::new(owner.child());
        owner.spawn(async move {
            tokio::select! {
                () = token.cancelled() => {}
                () = log.prune_daily(clock, recovery_owner) => {}
            }
        });
    }

    /// Recovers any pending settings-edit Audit intents left behind by an
    /// earlier crash, cancellation after replacement, or Audit storage outage
    /// (#4941), when this log is retained under machine settings.
    pub(crate) async fn recover_pending_settings_edits(&self, owner: &Arc<TaskOwner>) {
        if let Some(settings) = &self.store.retained_under {
            recover_pending_settings_journal(settings, self, owner).await;
        }
    }

    /// Prunes as `audit.retention` sets it now, then again each day, for
    /// ever.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the log pruned.
    async fn prune_daily(&self, clock: Clock, recovery_owner: Arc<TaskOwner>) {
        self.recover_pending_settings_edits(&recovery_owner).await;
        loop {
            let every = match &self.store.retained_under {
                Some(settings) => settings.waits().await.audit_prune_every,
                None => crate::waits::Waits::catalog_defaults().audit_prune_every,
            };
            if let Some((retention, layer)) = self.store.retention().await
                && let Err(error) = self.prune(retention, Some(layer), clock.timestamp()).await
            {
                tracing::warn!(
                    %error,
                    next_pass_ms = every.as_millis(),
                    "the Audit log could not be pruned; it will retry at the next eligible pass"
                );
            }
            clock.sleep(every).await;
        }
    }

    /// Prunes the entries older than `retention` at `now`, which `layer`
    /// set, from the log's beginning only: they give way to an anchor at
    /// the last pruned sequence, carrying its hash, and a pruning record
    /// naming it is chained at the tail. Answers the pruning record; none
    /// when no entry, the anchor aside, is that old.
    ///
    /// # Errors
    ///
    /// When the store or the head file cannot be written, the store is of
    /// another major, or its writer is not running.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the log pruned.
    pub async fn prune(
        &self,
        retention: Duration,
        layer: Option<SettingsLayer>,
        now: Timestamp,
    ) -> Result<Option<AuditEntry>, AuditError> {
        let group_member = self.group_member();
        self.write(move |store, held| {
            store.prune(held, retention, layer, now, group_member.as_deref())
        })
        .await
    }

    /// Runs `work` on the writer, starting it at the first write, and
    /// answers what it returned. A write that fails leaves the writer
    /// nothing: the next opens the store again and reads its tail back.
    async fn write<T, F>(&self, work: F) -> Result<T, AuditError>
    where
        T: Send + 'static,
        F: FnOnce(&Store, &mut Held) -> Result<T, AuditError> + Send + 'static,
    {
        let store = Arc::clone(&self.store);
        self.writer
            .run(move |held| {
                let written = work(&store, held);
                if written.is_err() {
                    *held = Held {
                        opened: held.opened,
                        ..Held::default()
                    };
                }
                written
            })
            .await
            .map_err(|stopped| self.store.stopped(&stopped))?
    }

    /// Verifies the chain from its first entry and the head file against
    /// its last: intact, or the first sequence that does not verify. A log
    /// never written verifies intact and empty, and is not created.
    ///
    /// # Errors
    ///
    /// When the store cannot be read, or is of another major.
    pub fn verify(&self) -> Result<AuditVerified, AuditError> {
        self.store.verify()
    }

    /// Every entry in sequence with its hash.
    ///
    /// # Errors
    ///
    /// When the store cannot be read, or is of another major.
    pub fn export(&self) -> Result<Vec<ExportedAuditEntry>, AuditError> {
        self.store.export()
    }

    /// Every entry whose sequence is strictly greater than `after`, in
    /// ascending sequence order, for a Group member's peer feeder catching up
    /// (ADR 0055).
    ///
    /// # Errors
    ///
    /// When the store cannot be read, or is of another major.
    pub fn entries_after(&self, after: u64) -> Result<Vec<AuditEntry>, AuditError> {
        self.store.entries_after(after)
    }
}

/// An entry to append: its origin, its kind, its details and whether it is
/// chained.
type Appended = (Origin, &'static SharedTypeValue, Value, bool);

impl Store {
    /// Appends each of `entries` in one transaction, on the writer's
    /// connection, chained after the tail it holds while the store's
    /// `data_version` says no other connection committed since, then writes
    /// the head file after the last and sends each to the events.
    fn commit_entries(
        &self,
        held: &mut Held,
        entries: Vec<Appended>,
        now: Timestamp,
        group_member: Option<&str>,
    ) -> Result<Vec<AuditEntry>, AuditError> {
        let failed = |error: &dyn std::fmt::Display| self.failed(error);
        let cached = held.tail;
        let connection = self.connection(&mut held.connection, &mut held.opened)?;
        let committed = self.immediate(connection, |transaction| {
            let mut tail = self.after_last(transaction, cached)?;
            let time = SystemTime::from(now);
            let mut appended = Vec::with_capacity(entries.len());
            for (origin, kind, details, chained) in entries {
                debug_assert_eq!(kind.shared_type, SharedType::AuditKind);
                let entry = AuditEntry {
                    sequence: tail.next,
                    time,
                    kind: kind.name.to_owned(),
                    actor: origin.actor,
                    surface: origin.surface,
                    layer: origin.layer,
                    run_id: origin.run_id,
                    details,
                    chained,
                    group_member: group_member.map(str::to_owned),
                };
                let (canonical, hash) = self.append(transaction, &tail.previous, &entry)?;
                if chained {
                    tail.previous =
                        decode(&hash).ok_or_else(|| failed(&"an entry's hash is no SHA-256"))?;
                }
                tail.next += 1;
                appended.push(Stored {
                    entry,
                    canonical,
                    hash,
                });
            }
            Ok(Some((appended, tail)))
        })?;
        // Nothing was appended when nothing was committed.
        let Some((appended, tail)) = committed else {
            return Ok(Vec::new());
        };
        held.tail = Some(tail);
        self.appended(appended)
    }

    /// Appends one Group member's Audit log entry on the Lead Daemon's single
    /// writer in one transaction, skipping retries whose `member_sequence` was
    /// already recorded for `member` (ADRs 0055 and 0140, issue 671).
    fn commit_member_entry(
        &self,
        held: &mut Held,
        member: &str,
        peer: PeerAuditEntry,
    ) -> Result<MemberAppendOutcome, AuditError> {
        let failed = |error: &dyn std::fmt::Display| self.failed(error);
        if is_local_maintenance_kind(&peer.kind) {
            return Err(failed(
                &"local retention audit entries cannot be appended from a Group member",
            ));
        }
        let cached = held.tail;
        let ensure_table = !held.member_progress_ready;
        let connection = self.connection(&mut held.connection, &mut held.opened)?;
        let mut duplicate_highest = None;
        let committed = self.immediate(connection, |transaction| {
            if ensure_table {
                transaction
                    .prepare_cached(MEMBER_PROGRESS_SCHEMA)
                    .and_then(|mut statement| statement.execute([]))
                    .map_err(|error| failed(&error))?;
            }
            let last_sequence: u64 = transaction
                .prepare_cached(SELECT_MEMBER_PROGRESS)
                .and_then(|mut statement| {
                    statement
                        .query_row([member], |row| row.get::<_, i64>(0))
                        .optional()
                })
                .map_err(|error| failed(&error))?
                .and_then(|value| u64::try_from(value).ok())
                .unwrap_or(0);
            if peer.member_sequence <= last_sequence {
                duplicate_highest = Some(last_sequence);
                return Ok(None);
            }
            let mut tail = self.after_last(transaction, cached)?;
            let entry = AuditEntry {
                sequence: tail.next,
                time: peer.time,
                kind: peer.kind,
                actor: peer.actor,
                surface: peer.surface,
                layer: peer.layer,
                run_id: peer.run_id,
                details: peer.details,
                chained: peer.chained,
                group_member: Some(member.to_owned()),
            };
            let (canonical, hash) = self.append(transaction, &tail.previous, &entry)?;
            if entry.chained {
                tail.previous =
                    decode(&hash).ok_or_else(|| failed(&"an entry's hash is no SHA-256"))?;
            }
            tail.next += 1;
            transaction
                .prepare_cached(UPSERT_MEMBER_PROGRESS)
                .and_then(|mut statement| statement.execute((member, stored(peer.member_sequence))))
                .map_err(|error| failed(&error))?;
            Ok(Some((
                Stored {
                    entry,
                    canonical,
                    hash,
                },
                tail,
            )))
        })?;
        held.member_progress_ready = true;
        let Some((stored_entry, tail)) = committed else {
            return Ok(MemberAppendOutcome::Duplicate {
                highest_member_sequence: duplicate_highest.unwrap_or(0),
            });
        };
        held.tail = Some(tail);
        let entry = self
            .appended(vec![stored_entry])?
            .pop()
            .ok_or_else(|| failed(&"the member append answered no entry"))?;
        Ok(MemberAppendOutcome::Appended {
            entry,
            highest_member_sequence: peer.member_sequence,
        })
    }

    /// Appends one chained entry atomically keyed by `key` in
    /// `idempotent_entries` so retries after head-file failure or crash never
    /// duplicate the entry, while repairing the head file when already present
    /// (spec #4878, issue #4941).
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors commit_member_entry on the single Audit writer"
    )]
    fn commit_idempotent_entry(
        &self,
        held: &mut Held,
        key: &str,
        origin: Origin,
        kind: String,
        details: Value,
        now: Timestamp,
        group_member: Option<&str>,
    ) -> Result<IdempotentAppendOutcome, AuditError> {
        let failed = |error: &dyn std::fmt::Display| self.failed(error);
        let cached = held.tail;
        let ensure_table = !held.idempotent_entries_ready;
        let connection = self.connection(&mut held.connection, &mut held.opened)?;
        let mut already: Option<(u64, Option<Head>)> = None;
        let committed = self.immediate(connection, |transaction| {
            if ensure_table {
                transaction
                    .prepare_cached(IDEMPOTENT_ENTRIES_SCHEMA)
                    .and_then(|mut statement| statement.execute([]))
                    .map_err(|error| failed(&error))?;
            }
            let existing: Option<u64> = transaction
                .prepare_cached(SELECT_IDEMPOTENT_ENTRY)
                .and_then(|mut statement| {
                    statement
                        .query_row([key], |row| row.get::<_, i64>(0))
                        .optional()
                })
                .map_err(|error| failed(&error))?
                .and_then(|value| u64::try_from(value).ok());
            if let Some(sequence) = existing {
                let latest_head: Option<Head> = transaction
                    .prepare_cached(SELECT_LATEST_HEAD)
                    .and_then(|mut statement| {
                        statement
                            .query_row([], |row| {
                                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                            })
                            .optional()
                    })
                    .map_err(|error| failed(&error))?
                    .and_then(|(seq, hash)| {
                        u64::try_from(seq)
                            .ok()
                            .map(|sequence| Head { sequence, hash })
                    });
                already = Some((sequence, latest_head));
                return Ok(None);
            }
            let mut tail = self.after_last(transaction, cached)?;
            let entry = AuditEntry {
                sequence: tail.next,
                time: SystemTime::from(now),
                kind,
                actor: origin.actor,
                surface: origin.surface,
                layer: origin.layer,
                run_id: origin.run_id,
                details,
                chained: true,
                group_member: group_member.map(str::to_owned),
            };
            let (canonical, hash) = self.append(transaction, &tail.previous, &entry)?;
            tail.previous =
                decode(&hash).ok_or_else(|| failed(&"an entry's hash is no SHA-256"))?;
            tail.next += 1;
            transaction
                .prepare_cached(INSERT_IDEMPOTENT_ENTRY)
                .and_then(|mut statement| statement.execute((key, stored(entry.sequence))))
                .map_err(|error| failed(&error))?;
            Ok(Some((
                Stored {
                    entry,
                    canonical,
                    hash,
                },
                tail,
            )))
        })?;
        held.idempotent_entries_ready = true;
        let Some((stored_entry, tail)) = committed else {
            let (sequence, latest_head) = already.unwrap_or((0, None));
            if let Some(head) = latest_head {
                self.write_head(&head)?;
            }
            return Ok(IdempotentAppendOutcome::AlreadyRecorded { sequence });
        };
        held.tail = Some(tail);
        let entry = self
            .appended(vec![stored_entry])?
            .pop()
            .ok_or_else(|| failed(&"the idempotent append answered no entry"))?;
        Ok(IdempotentAppendOutcome::Recorded(entry))
    }

    /// Prunes as [`AuditLog::prune`] says, on the writer's connection,
    /// leaving it the tail its pruning record makes.
    fn prune(
        &self,
        held: &mut Held,
        retention: Duration,
        layer: Option<SettingsLayer>,
        now: Timestamp,
        group_member: Option<&str>,
    ) -> Result<Option<AuditEntry>, AuditError> {
        self.work.count(Row::Prunes);
        self.work.count(Row::AuditPrunes);
        let cutoff = SignedDuration::try_from(retention)
            .ok()
            .and_then(|retention| now.checked_sub(retention).ok());
        let Some(cutoff) = cutoff else {
            return Ok(None);
        };
        let failed = |error: &dyn std::fmt::Display| self.failed(error);
        let cached = held.tail;
        let connection = if let Some(connection) = held.connection.as_mut() {
            connection
        } else {
            let Some(connection) = self.open_existing(!held.opened)? else {
                return Ok(None);
            };
            held.opened = true;
            held.connection.insert(connection)
        };
        let committed = self.immediate(connection, |transaction| {
            let Some((through, last_pruned_hash)) = self.older_than(transaction, cutoff)? else {
                return Ok(None);
            };
            let tail = self.after_last(transaction, cached)?;
            let time = SystemTime::from(now);
            let anchor = anchor_entry(through, &last_pruned_hash, time, layer);
            let anchor =
                serde_json_canonicalizer::to_string(&anchor).map_err(|error| failed(&error))?;
            let execute = |statement: &str, parameters: &[&dyn rusqlite::ToSql]| {
                transaction
                    .prepare_cached(statement)
                    .and_then(|mut prepared| prepared.execute(parameters))
                    .map_err(|error| failed(&error))
            };
            execute("DROP TRIGGER entries_never_deleted", &[])?;
            execute(
                "DELETE FROM entries WHERE sequence <= ?1",
                &[&stored(through)],
            )?;
            execute(NEVER_DELETED, &[])?;
            execute(INSERT, &[&stored(through), &anchor, &last_pruned_hash])?;
            let pruned = AuditEntry {
                sequence: tail.next,
                time,
                kind: AUDIT_LOG_PRUNED.name.to_owned(),
                actor: Actor::Engine,
                surface: None,
                layer,
                run_id: None,
                details: json!({
                    "through_sequence": through,
                    "last_pruned_hash": last_pruned_hash,
                    "retention": u64::try_from(retention.as_millis()).unwrap_or(u64::MAX),
                }),
                chained: true,
                group_member: group_member.map(str::to_owned),
            };
            let (canonical, hash) = self.append(transaction, &tail.previous, &pruned)?;
            Ok(Some((pruned, canonical, hash, tail)))
        })?;
        // Nothing older than the cutoff: its reads were rolled back.
        let Some((pruned, canonical, hash, mut tail)) = committed else {
            return Ok(None);
        };
        tail.previous = decode(&hash).ok_or_else(|| failed(&"an entry's hash is no SHA-256"))?;
        tail.next += 1;
        held.tail = Some(tail);
        Ok(self
            .appended(vec![Stored {
                entry: pruned,
                canonical,
                hash,
            }])?
            .pop())
    }

    /// Runs `work` in one IMMEDIATE transaction of `connection`: commits it
    /// when `work` answers something, rolls it back when `work` answers
    /// nothing or fails. Its `BEGIN`, `COMMIT` and `ROLLBACK` go through the
    /// connection's statement cache, as the run file's writer's do
    /// ([`run_cached`]), so a transaction prepares nothing once its
    /// connection prepared them (#1886). A rollback that fails after
    /// nothing was answered fails too, so the writer, which drops its
    /// connection on any failure, never keeps one mid-transaction; after a
    /// failure, that drop rolls back what a failed `ROLLBACK` left.
    fn immediate<T>(
        &self,
        connection: &Connection,
        work: impl FnOnce(&Connection) -> Result<Option<T>, AuditError>,
    ) -> Result<Option<T>, AuditError> {
        run_cached(connection, "BEGIN IMMEDIATE").map_err(|error| self.failed(&error))?;
        let rolled_back = || run_cached(connection, "ROLLBACK");
        match work(connection) {
            Ok(Some(answer)) => match run_cached(connection, "COMMIT") {
                Ok(()) => Ok(Some(answer)),
                Err(error) => {
                    let _ = rolled_back();
                    Err(self.failed(&error))
                }
            },
            Ok(None) => rolled_back()
                .map(|()| None)
                .map_err(|error| self.failed(&error)),
            Err(error) => {
                let _ = rolled_back();
                Err(error)
            }
        }
    }

    /// The writer's connection, the store opened now if it is not yet:
    /// once a log, or again after a failure, as `opened` says.
    fn connection<'held>(
        &self,
        held: &'held mut Option<Connection>,
        opened: &mut bool,
    ) -> Result<&'held mut Connection, AuditError> {
        let connection = match held.take() {
            Some(connection) => connection,
            None => self.open(!std::mem::replace(opened, true))?,
        };
        Ok(held.insert(connection))
    }

    /// The `audit.retention` the engine's snapshot of the machine's
    /// settings sets now, with the layer that set it; none when unset, when
    /// the log is retained under no settings, or when they cannot be read,
    /// which says nothing of the log's entries, so nothing is pruned on
    /// this pass.
    async fn retention(&self) -> Option<(Duration, SettingsLayer)> {
        let machine = self.retained_under.as_ref()?.snapshot().await;
        let resolved = machine
            .resolved()
            .inspect_err(|error| {
                tracing::warn!(%error, "`audit.retention` cannot be read, so nothing is pruned");
            })
            .ok()?;
        resolved
            .get::<Option<Duration>>(&AUDIT_RETENTION)
            .zip(resolved.effective(&AUDIT_RETENTION).map(|set| set.layer))
    }

    /// Writes the head file after the last of `appended`, sends each to the
    /// events with its line of an export, and answers them.
    fn appended(&self, appended: Vec<Stored>) -> Result<Vec<AuditEntry>, AuditError> {
        if let Some(last) = appended.last() {
            self.write_head(&Head {
                sequence: last.entry.sequence,
                hash: last.hash.clone(),
            })?;
        }
        Ok(appended
            .into_iter()
            .map(|stored| match &self.events {
                Some(events) => {
                    let line = line_of(&stored.canonical, &stored.hash);
                    let exported = ExportedAuditEntry {
                        entry: stored.entry,
                        hash: stored.hash,
                    };
                    (events.0)(&exported, &line);
                    exported.entry
                }
                None => stored.entry,
            })
            .collect())
    }

    /// Where the chain ends: `cached`, the writer's, while the store's
    /// `data_version` is still the one it was read at, or else read back
    /// from the last chained entry, past the unchained ones after it.
    fn after_last(
        &self,
        transaction: &Connection,
        cached: Option<Tail>,
    ) -> Result<Tail, AuditError> {
        let failed = |error: &dyn std::fmt::Display| self.failed(error);
        let version: i64 = transaction
            .prepare_cached("PRAGMA data_version")
            .and_then(|mut statement| statement.query_row([], |row| row.get(0)))
            .map_err(|error| failed(&error))?;
        if let Some(tail) = cached.filter(|tail| tail.version == version) {
            return Ok(tail);
        }
        let mut statement = transaction
            .prepare_cached("SELECT sequence, entry, hash FROM entries ORDER BY sequence DESC")
            .map_err(|error| failed(&error))?;
        let mut rows = statement.query([]).map_err(|error| failed(&error))?;
        let mut next = None;
        while let Some(row) = rows.next().map_err(|error| failed(&error))? {
            let (sequence, entry, hash) = stored_row(row).map_err(|error| failed(&error))?;
            let next = *next.get_or_insert(u64::try_from(sequence).unwrap_or(0) + 1);
            if !is_unchained(&entry) {
                let previous = decode(&hash)
                    .ok_or_else(|| failed(&"the last chained entry's hash is no SHA-256"))?;
                return Ok(Tail {
                    next,
                    previous,
                    version,
                });
            }
        }
        Ok(Tail {
            next: next.unwrap_or(1),
            previous: NO_PREVIOUS,
            version,
        })
    }

    /// Writes `entry`, chained to `previous`, and answers its canonical
    /// text and its hash.
    fn append(
        &self,
        transaction: &Connection,
        previous: &[u8; 32],
        entry: &AuditEntry,
    ) -> Result<(String, String), AuditError> {
        let failed = |error: &dyn std::fmt::Display| self.failed(error);
        let canonical =
            serde_json_canonicalizer::to_string(entry).map_err(|error| failed(&error))?;
        let hash = chained(
            if entry.chained {
                previous
            } else {
                &NO_PREVIOUS
            },
            &canonical,
        );
        transaction
            .prepare_cached(INSERT)
            .and_then(|mut statement| {
                statement.execute((stored(entry.sequence), &canonical, &hash))
            })
            .map_err(|error| failed(&error))?;
        Ok((canonical, hash))
    }

    /// The last sequence of the log's beginning whose entries, the anchor
    /// aside, were all recorded before `cutoff`, with its hash; none when
    /// the first is not that old.
    fn older_than(
        &self,
        transaction: &Connection,
        cutoff: Timestamp,
    ) -> Result<Option<(u64, String)>, AuditError> {
        let failed = |error: &dyn std::fmt::Display| self.failed(error);
        let mut statement = transaction
            .prepare_cached("SELECT sequence, entry, hash FROM entries ORDER BY sequence")
            .map_err(|error| failed(&error))?;
        let mut rows = statement.query([]).map_err(|error| failed(&error))?;
        let (mut through, mut first) = (None, true);
        // The hash the next chained entry chains to, which an anchor at the
        // last pruned sequence carries: an unchained entry leaves it.
        let mut chain = data_encoding::HEXLOWER.encode(&NO_PREVIOUS);
        while let Some(row) = rows.next().map_err(|error| failed(&error))? {
            let (sequence, entry, hash) = stored_row(row).map_err(|error| failed(&error))?;
            let value: Value = serde_json::from_str(&entry).unwrap_or(Value::Null);
            if value["chained"] != Value::Bool(false) {
                chain = hash;
            }
            let is_anchor = value["kind"].as_str() == Some(AUDIT_LOG_ANCHOR.name);
            if std::mem::take(&mut first) && is_anchor {
                continue;
            }
            let time = value["time"]
                .as_str()
                .and_then(|time| time.parse::<Timestamp>().ok());
            match (time, u64::try_from(sequence)) {
                (Some(time), Ok(sequence)) if time < cutoff => {
                    through = Some((sequence, chain.clone()));
                }
                _ => break,
            }
        }
        Ok(through)
    }

    /// As [`AuditLog::verify`], on a connection of its own.
    fn verify(&self) -> Result<AuditVerified, AuditError> {
        let Some(connection) = self.open_existing(false)? else {
            let first_broken = self.read_head().map(|_| 1);
            return Ok(AuditVerified {
                intact: first_broken.is_none(),
                entries: 0,
                first_broken,
            });
        };
        let failed = |error: &dyn std::fmt::Display| self.failed(error);
        #[expect(
            clippy::disallowed_methods,
            reason = "the Audit log store opens a one-off read connection for this scan (ADR 0138)"
        )]
        let mut statement = connection
            .prepare("SELECT sequence, entry, hash FROM entries ORDER BY sequence")
            .map_err(|error| failed(&error))?;
        let mut rows = statement.query([]).map_err(|error| failed(&error))?;
        let mut walk = Walk::new();
        while let Some(row) = rows.next().map_err(|error| failed(&error))? {
            let (sequence, entry, hash) = stored_row(row).map_err(|error| failed(&error))?;
            walk.step(sequence, &entry, &hash);
        }
        let first = walk.first();
        let (entries, last, first_broken) = walk.end();
        let first_broken = first_broken.or_else(|| match self.read_head() {
            Some(head) if head.sequence < first => None,
            Some(head) if head.sequence <= last => {
                let hash: Option<String> = connection
                    .prepare_cached("SELECT hash FROM entries WHERE sequence = ?1")
                    .and_then(|mut statement| {
                        statement.query_row([stored(head.sequence)], |row| row.get(0))
                    })
                    .optional()
                    .ok()
                    .flatten();
                (hash.as_deref() != Some(head.hash.as_str())).then_some(head.sequence.max(1))
            }
            Some(_) => Some(last + 1),
            None => (entries > 0).then_some(last + 1),
        });
        Ok(AuditVerified {
            intact: first_broken.is_none(),
            entries,
            first_broken,
        })
    }

    /// As [`AuditLog::export`], on a connection of its own.
    fn export(&self) -> Result<Vec<ExportedAuditEntry>, AuditError> {
        let Some(connection) = self.open_existing(false)? else {
            return Ok(Vec::new());
        };
        let failed = |error: &dyn std::fmt::Display| self.failed(error);
        #[expect(
            clippy::disallowed_methods,
            reason = "the Audit log store opens a one-off read connection for this scan (ADR 0138)"
        )]
        let mut statement = connection
            .prepare("SELECT sequence, entry, hash FROM entries ORDER BY sequence")
            .map_err(|error| failed(&error))?;
        let mut rows = statement.query([]).map_err(|error| failed(&error))?;
        let mut exported = Vec::new();
        while let Some(row) = rows.next().map_err(|error| failed(&error))? {
            let (sequence, entry, hash) = stored_row(row).map_err(|error| failed(&error))?;
            let entry = serde_json::from_str(&entry).map_err(|error| {
                failed(&format!(
                    "the entry at sequence {sequence} is unreadable: {error}"
                ))
            })?;
            exported.push(ExportedAuditEntry { entry, hash });
        }
        Ok(exported)
    }

    /// As [`AuditLog::entries_after`], on a connection of its own.
    fn entries_after(&self, after: u64) -> Result<Vec<AuditEntry>, AuditError> {
        let Some(connection) = self.open_existing(false)? else {
            return Ok(Vec::new());
        };
        let failed = |error: &dyn std::fmt::Display| self.failed(error);
        #[expect(
            clippy::disallowed_methods,
            reason = "the Audit log store opens a one-off read connection for this scan (ADR 0138)"
        )]
        let mut statement = connection
            .prepare(
                "SELECT sequence, entry, hash FROM entries WHERE sequence > ?1 ORDER BY sequence",
            )
            .map_err(|error| failed(&error))?;
        let mut rows = statement
            .query([stored(after)])
            .map_err(|error| failed(&error))?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next().map_err(|error| failed(&error))? {
            let (sequence, entry, _) = stored_row(row).map_err(|error| failed(&error))?;
            let entry: AuditEntry = serde_json::from_str(&entry).map_err(|error| {
                failed(&format!(
                    "the entry at sequence {sequence} is unreadable: {error}"
                ))
            })?;
            if !is_local_maintenance_kind(&entry.kind) {
                entries.push(entry);
            }
        }
        Ok(entries)
    }

    /// The head file's content; none when it is missing or unreadable.
    fn read_head(&self) -> Option<Head> {
        #[expect(
            clippy::disallowed_methods,
            reason = "the Audit log's reads run under their caller's blocking policy"
        )]
        let bytes = std::fs::read(&self.head).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Opens an existing store without creating one when absent. When
    /// `self.vfs` is set, checks existence strictly through the VFS rather
    /// than the real OS filesystem, without double-opening through `CountingVfs`.
    fn open_existing(&self, first: bool) -> Result<Option<Connection>, AuditError> {
        if self.vfs.is_none() && !self.path.exists() {
            return Ok(None);
        }
        match self.open_with(first, Folder::Exists, Access::ReadWrite) {
            Ok(connection) => Ok(Some(connection)),
            Err(OpenError::Unopened(error))
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::CannotOpen) =>
            {
                Ok(None)
            }
            Err(OpenError::Format(refusal)) => Err(AuditError::Format {
                found: refusal.found,
                compatibility: refusal.compatibility,
            }),
            Err(other) => Err(self.failed(&other)),
        }
    }

    /// Opens the store, creating it and its tables when it does not exist,
    /// and refuses one of another major. A new log's tables, and its WAL's
    /// header, commit unsynced: no entry is in them yet, and the commit of
    /// its first entry syncs them too (#2117). An existing log's commit
    /// there writes nothing. The writer's `first` open and its set-up's
    /// commits count once a log; any other, the writer's again after a
    /// failure or a reader's, counts on the entry's rows (ADR 0140's E2).
    fn open(&self, first: bool) -> Result<Connection, AuditError> {
        self.open_with(first, Folder::Make, Access::Create)
            .map_err(|error| match error {
                OpenError::Format(refusal) => AuditError::Format {
                    found: refusal.found,
                    compatibility: refusal.compatibility,
                },
                other => self.failed(&other),
            })
    }

    fn open_with(
        &self,
        first: bool,
        folder: Folder,
        access: Access,
    ) -> Result<Connection, OpenError> {
        let (opens, set_up) = if first {
            (Row::AuditLogOpens, Row::AuditLogTransactions)
        } else {
            (Row::AuditOpens, Row::AuditTransactions)
        };
        let busy_timeout = self.retained_under.as_ref().map_or_else(
            || crate::waits::Waits::catalog_defaults().store_busy,
            |settings| settings.waits_now().store_busy,
        );
        let connection = File::new(&self.path, self.vfs.as_deref()).open(&Opening {
            folder,
            access,
            wait: Wait::Busy(busy_timeout),
            durability: DURABILITY,
            // Beneath every caller, so the set-up's opens and commits count
            // too (ADR 0140), on the log's row or the entry's.
            counting: Some(Counting {
                work: &self.work,
                opens: Some(opens),
                transactions: set_up,
                counts_switch: true,
            }),
            schema: Some(Schema {
                format: &AUDIT_LOG,
                statements: &[SCHEMA],
            }),
        })?;
        // Every commit after the set-up is an entry's or a prune's.
        Counting {
            work: &self.work,
            opens: None,
            transactions: Row::AuditTransactions,
            counts_switch: true,
        }
        .count_commits(&connection)
        .map_err(OpenError::Sqlite)?;
        Ok(connection)
    }

    /// Replaces the head file with `head`, through a file renamed over it,
    /// so a reader never sees half of one, and an entry recorded still
    /// verifies after a power cut (ADR 0002).
    fn write_head(&self, head: &Head) -> Result<(), AuditError> {
        let failed = |error: &dyn std::fmt::Display| AuditError::Head {
            path: self.head.clone(),
            message: error.to_string(),
        };
        let text = serde_json::to_vec(head).map_err(|error| failed(&error))?;
        self.work.count(Row::AuditSyncs);
        durable::replace(&self.head, &text).map_err(|error| failed(&error))
    }

    fn failed(&self, error: &dyn std::fmt::Display) -> AuditError {
        AuditError::Sqlite {
            path: self.path.clone(),
            message: error.to_string(),
        }
    }

    fn stopped(&self, error: &dyn std::fmt::Display) -> AuditError {
        AuditError::Writer {
            path: self.path.clone(),
            message: error.to_string(),
        }
    }
}

/// An entry the store now holds: the entry, its canonical text and its
/// hash.
struct Stored {
    entry: AuditEntry,
    canonical: String,
    hash: String,
}

/// The statement that writes an entry.
const INSERT: &str = "INSERT INTO entries (sequence, entry, hash) VALUES (?1, ?2, ?3)";

/// The line of an export of the entry whose canonical text is `canonical`
/// and whose hash is `hash`: that text, the hash added as its last member.
fn line_of(canonical: &str, hash: &str) -> String {
    let members = canonical
        .strip_suffix('}')
        .expect("invariant: an entry's canonical JSON is an object");
    format!("{members},\"hash\":\"{hash}\"}}")
}

/// Verifies an exported log, the JSONL `audit export` writes, which may
/// come from anywhere: each line an entry with its hash, chained to the
/// line before it from the first, or from the anchor the first line is.
/// Answers intact, or the first sequence that does not verify: a line that
/// is no entry breaks the chain at its place. An export has no head file,
/// so its tail is the last line it holds. Blank lines are skipped.
pub fn verify_exported(jsonl: &[u8]) -> AuditVerified {
    let mut walk = Walk::new();
    for line in jsonl.split(|byte| *byte == b'\n') {
        let line = line.trim_ascii();
        if line.is_empty() {
            continue;
        }
        match exported_line(line) {
            Some((sequence, entry, hash)) => walk.step(sequence, &entry, &hash),
            None => walk.step(-1, "", ""),
        }
    }
    let (entries, _, first_broken) = walk.end();
    AuditVerified {
        intact: first_broken.is_none(),
        entries,
        first_broken,
    }
}

/// The fuzz target `audit_jsonl`'s body (ADR 0067): any bytes read as an
/// exported Audit log, which may come from anywhere. It counts each line
/// that is not blank, answers intact exactly when no sequence broke, and
/// names a broken sequence from 1; it panics only on a bug.
///
/// # Panics
///
/// When the reader breaks one of those rules.
pub fn fuzz_audit_jsonl(data: &[u8]) {
    let verified = verify_exported(data);
    let lines = data
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.trim_ascii().is_empty())
        .count();
    assert_eq!(
        usize::try_from(verified.entries).ok(),
        Some(lines),
        "an export's entries are its lines that are not blank"
    );
    assert_eq!(
        verified.intact,
        verified.first_broken.is_none(),
        "an export is intact exactly when no sequence broke"
    );
    assert!(
        verified.first_broken.is_none_or(|sequence| sequence >= 1),
        "a broken sequence counts from 1"
    );
}

/// A stored row's sequence, its entry's canonical text and its hash, as
/// `SELECT sequence, entry, hash FROM entries` reads it.
fn stored_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, String, String)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

/// An exported line's sequence, its entry's text without its hash, and its
/// hash; none when the line is no JSON object holding both.
fn exported_line(line: &[u8]) -> Option<(i64, String, String)> {
    let Value::Object(mut entry) = serde_json::from_slice(line).ok()? else {
        return None;
    };
    let Value::String(hash) = entry.remove("hash")? else {
        return None;
    };
    let sequence = entry.get("sequence")?.as_i64()?;
    Some((sequence, Value::Object(entry).to_string(), hash))
}

/// A walk along a chain's entries in the order they are held, from its
/// first, which [`AuditLog::verify`] and [`verify_exported`] share.
struct Walk {
    /// How many entries it took.
    entries: u64,
    /// The sequence the next entry must hold.
    expected: u64,
    /// The hash the next entry chains to.
    previous: [u8; 32],
    /// The first sequence that did not verify.
    first_broken: Option<u64>,
    /// The anchor the chain starts from, when its beginning was pruned.
    anchor: Option<(u64, Value)>,
    /// The last pruning record of the chain.
    pruned: Option<Value>,
}

impl Walk {
    fn new() -> Self {
        Self {
            entries: 0,
            expected: 1,
            previous: NO_PREVIOUS,
            first_broken: None,
            anchor: None,
            pruned: None,
        }
    }

    /// Takes the next entry, held at `sequence`, whose text is `entry` and
    /// whose hash is `hash`.
    fn step(&mut self, sequence: i64, entry: &str, hash: &str) {
        self.entries += 1;
        if self.first_broken.is_some() {
            return;
        }
        if self.entries == 1
            && let Some((at, value, previous)) = anchor_of(sequence, entry, hash)
        {
            self.anchor = Some((at, value));
            self.expected = at + 1;
            self.previous = previous;
            return;
        }
        if is_unchained(entry) {
            // An unchained entry holds its place and its own hash, and the
            // chain goes on past it from the entry before it.
            if !stands_alone(stored(self.expected), sequence, entry, hash) {
                self.first_broken = Some(self.expected);
            }
            self.expected += 1;
            return;
        }
        match chains(stored(self.expected), &self.previous, sequence, entry, hash) {
            Some((next, value)) => {
                if value["kind"].as_str() == Some(AUDIT_LOG_PRUNED.name) {
                    self.pruned = Some(value);
                }
                self.previous = next;
                self.expected += 1;
            }
            None => self.first_broken = Some(self.expected),
        }
    }

    /// The chain's first sequence: its anchor's, or 1.
    fn first(&self) -> u64 {
        self.anchor.as_ref().map_or(1, |(at, _)| *at)
    }

    /// How many entries it took, the last sequence that verified, and the
    /// first that did not: an anchor that the last pruning record does not
    /// name, as one rewritten or moved, is broken at its own sequence.
    fn end(self) -> (u64, u64, Option<u64>) {
        let first_broken = self.first_broken.or_else(|| {
            let (at, anchor) = self.anchor.as_ref()?;
            let named = self.pruned.as_ref().and_then(anchor_named_by);
            let canonical = |value: &Value| serde_json_canonicalizer::to_string(value).ok();
            (named.as_ref().and_then(canonical) != canonical(anchor)).then_some(*at)
        });
        (self.entries, self.expected - 1, first_broken)
    }
}

/// Whether `kind` is local retention metadata (`audit.anchor` or
/// `audit.pruned`) that belongs only to one store's retention history and must
/// never be forwarded across a Daemon group (ADR 0055).
pub(crate) fn is_local_maintenance_kind(kind: &str) -> bool {
    kind == AUDIT_LOG_ANCHOR.name || kind == AUDIT_LOG_PRUNED.name
}

/// The hash that chains an entry, whose canonical text is `canonical`, to
/// the entry before it, whose hash is `previous`, in lowercase hex.
fn chained(previous: &[u8; 32], canonical: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(previous);
    hasher.update(canonical.as_bytes());
    data_encoding::HEXLOWER.encode(&hasher.finalize())
}

/// Whether a row, stored at `sequence` with the text `entry` and the hash
/// `hash`, is the entry expected at `expected` after the one whose hash is
/// `previous`: its place, the sequence its text holds and its hash over the
/// text's canonical form all agree. Answers its hash's bytes and its text
/// read when it is.
fn chains(
    expected: i64,
    previous: &[u8; 32],
    sequence: i64,
    entry: &str,
    hash: &str,
) -> Option<([u8; 32], Value)> {
    if sequence != expected {
        return None;
    }
    let value: Value = serde_json::from_str(entry).ok()?;
    if value.get("sequence").and_then(Value::as_i64) != Some(expected) {
        return None;
    }
    let canonical = serde_json_canonicalizer::to_string(&value).ok()?;
    if chained(previous, &canonical) != hash {
        return None;
    }
    Some((decode(hash)?, value))
}

/// Whether the text of a row, `entry`, is an unchained entry's: one
/// marked `chained: false`.
fn is_unchained(entry: &str) -> bool {
    serde_json::from_str::<Value>(entry).is_ok_and(|value| value["chained"] == Value::Bool(false))
}

/// Whether an unchained row, stored at `sequence` with the text `entry`
/// and the hash `hash`, is the entry expected at `expected`: its place and
/// the sequence its text holds agree, and its hash is over its canonical
/// form alone.
fn stands_alone(expected: i64, sequence: i64, entry: &str, hash: &str) -> bool {
    chains(expected, &NO_PREVIOUS, sequence, entry, hash).is_some()
}

/// The anchor a log's first row is, stored at `sequence` with the text
/// `entry` and the hash `hash`: an entry of the anchor's kind at its own
/// sequence, carrying that hash as the last pruned one. Answers its
/// sequence, its text read and its hash's bytes, from which the rest
/// chains; none for any other row.
fn anchor_of(sequence: i64, entry: &str, hash: &str) -> Option<(u64, Value, [u8; 32])> {
    let value: Value = serde_json::from_str(entry).ok()?;
    let at = u64::try_from(sequence).ok().filter(|at| *at >= 1)?;
    let holds = value["kind"].as_str() == Some(AUDIT_LOG_ANCHOR.name)
        && value["sequence"].as_i64() == Some(sequence)
        && value["details"]["last_pruned_hash"].as_str() == Some(hash);
    if !holds {
        return None;
    }
    Some((at, value, decode(hash)?))
}

/// The anchor a pruning leaves at `through`, the last pruned sequence,
/// whose hash is `last_pruned_hash`, at the pruning's `time` and `layer`.
fn anchor_entry(
    through: u64,
    last_pruned_hash: &str,
    time: SystemTime,
    layer: Option<SettingsLayer>,
) -> AuditEntry {
    AuditEntry {
        sequence: through,
        time,
        kind: AUDIT_LOG_ANCHOR.name.to_owned(),
        actor: Actor::Engine,
        surface: None,
        layer,
        run_id: None,
        details: json!({ "last_pruned_hash": last_pruned_hash }),
        chained: true,
        group_member: None,
    }
}

/// The anchor the pruning record `pruned` names, as JSON.
fn anchor_named_by(pruned: &Value) -> Option<Value> {
    let pruned: AuditEntry = serde_json::from_value(pruned.clone()).ok()?;
    let through = pruned.details["through_sequence"].as_u64()?;
    let hash = pruned.details["last_pruned_hash"].as_str()?;
    serde_json::to_value(anchor_entry(through, hash, pruned.time, pruned.layer)).ok()
}

/// A sequence as SQLite stores it.
fn stored(sequence: u64) -> i64 {
    i64::try_from(sequence).unwrap_or(i64::MAX)
}

/// A hash's 32 bytes from its lowercase hex; none for any other text.
fn decode(hash: &str) -> Option<[u8; 32]> {
    data_encoding::HEXLOWER
        .decode(hash.as_bytes())
        .ok()?
        .try_into()
        .ok()
}

/// The lock file beside the Operator policy, held during settings edits and
/// journal updates.
pub(crate) const SETTINGS_LOCK_FILE: &str = "operator-policy.lock";

/// The durable settings-edit Audit recovery journal beside
/// [`SETTINGS_LOCK_FILE`] (spec #4878, issues #4941 and #4942).
pub(crate) const SETTINGS_JOURNAL_FILE: &str = "settings-audit-journal.json";

/// Maximum confirmed Operator policy publications retained in the journal
/// ring for stale retry verification (#4942).
const MAX_CONFIRMED_POLICIES: usize = 64;

/// Durable pre-publish recovery journal stored beside [`SETTINGS_LOCK_FILE`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AuditJournal {
    /// Unique identifier for this journal instance so idempotency keys never
    /// collide across majors or recreated folders.
    #[serde(default)]
    pub(crate) journal_id: String,
    /// Monotonic intent counter.
    #[serde(default)]
    pub(crate) next_id: u64,
    /// Settings edits awaiting Audit log confirmation.
    #[serde(default)]
    pub(crate) pending: Vec<PendingIntent>,
    /// Confirmed Operator policy publications (bounded ring, newest last).
    #[serde(default)]
    pub(crate) confirmed_policies: Vec<ConfirmedPolicyPublication>,
}

/// Lifecycle state of a pending recovery intent in [`AuditJournal`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IntentState {
    /// Persisted before `durable::replace`; reconciled against the target file
    /// on recovery to tell whether replacement actually happened before a crash.
    Prepared,
    /// Confirmed replaced on disk; must be recorded into the Audit log once
    /// without rewriting the settings file.
    Published,
}

/// One pending settings-edit Audit record preserved across crashes, restarts,
/// and Audit storage outages (#4941).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingIntent {
    pub(crate) id: u64,
    pub(crate) idempotency_key: String,
    pub(crate) layer: SettingsLayer,
    pub(crate) existed_before: bool,
    pub(crate) digest_before: String,
    pub(crate) digest_after: String,
    pub(crate) state: IntentState,
    pub(crate) person: String,
    pub(crate) surface: Surface,
    pub(crate) time: String,
    pub(crate) kind: String,
    pub(crate) details: Value,
    #[serde(default)]
    pub(crate) diff: Vec<SettingDiff>,
}

/// A confirmed Operator policy publication recorded once its Audit log entry
/// is confirmed (#4942).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ConfirmedPolicyPublication {
    pub(crate) digest_before: String,
    pub(crate) digest_after: String,
    pub(crate) person: String,
    pub(crate) surface: Surface,
}

/// Recovers any pending settings-edit Audit intents left behind by an earlier
/// crash, cancellation after replacement, or Audit storage outage (#4941).
/// Fast-paths with zero locks and zero SQLite calls when no pending intents
/// exist on disk.
pub(crate) async fn recover_pending_settings_journal(
    settings: &Settings,
    audit: &AuditLog,
    owner: &Arc<TaskOwner>,
) {
    let journal_path = settings_journal_path(settings);
    let settings_for_load = settings.clone();
    let pending: Vec<PendingIntent> = owner
        .blocking(move || {
            if !has_pending_intents_fast(&journal_path) {
                return Vec::new();
            }
            let Ok(_lock) = lock_settings_files(&settings_for_load) else {
                return Vec::new();
            };
            let Ok(mut journal) = read_settings_journal(&journal_path) else {
                return Vec::new();
            };
            if reconcile_prepared_intents(&mut journal, &settings_for_load) {
                let _ = write_settings_journal(&journal_path, &journal);
            }
            journal
                .pending
                .into_iter()
                .filter(|entry| entry.state == IntentState::Published)
                .collect()
        })
        .await;

    for intent in pending {
        let origin = Origin {
            actor: Actor::Person {
                name: intent.person.clone(),
            },
            surface: Some(intent.surface),
            layer: Some(intent.layer),
            run_id: None,
        };
        let Ok(time) = intent.time.parse::<Timestamp>() else {
            continue;
        };
        match audit
            .record_idempotent(
                intent.idempotency_key.clone(),
                origin,
                intent.kind.clone(),
                intent.details.clone(),
                time,
            )
            .await
        {
            Ok(_) => {
                clear_confirmed_settings_intent(settings, owner, intent).await;
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    intent_id = intent.id,
                    "pending settings-edit Audit recovery failed; it will retry on next restart or edit"
                );
                break;
            }
        }
    }
}

/// Removes a confirmed `intent` from the durable journal under lock and records
/// confirmed Operator policy publication evidence for `#4942`.
pub(crate) async fn clear_confirmed_settings_intent(
    settings: &Settings,
    owner: &Arc<TaskOwner>,
    intent: PendingIntent,
) {
    let settings_clone = settings.clone();
    owner
        .blocking(move || {
            let Ok(_lock) = lock_settings_files(&settings_clone) else {
                return;
            };
            let journal_path = settings_journal_path(&settings_clone);
            let Ok(mut journal) = read_settings_journal(&journal_path) else {
                return;
            };
            let before_len = journal.pending.len();
            journal.pending.retain(|entry| entry.id != intent.id);
            if intent.layer == SettingsLayer::OperatorPolicy {
                let publication = ConfirmedPolicyPublication {
                    digest_before: intent.digest_before,
                    digest_after: intent.digest_after,
                    person: intent.person,
                    surface: intent.surface,
                };
                if !journal.confirmed_policies.contains(&publication) {
                    journal.confirmed_policies.push(publication);
                    if journal.confirmed_policies.len() > MAX_CONFIRMED_POLICIES {
                        let excess = journal.confirmed_policies.len() - MAX_CONFIRMED_POLICIES;
                        journal.confirmed_policies.drain(..excess);
                    }
                }
            }
            if journal.pending.len() != before_len || intent.layer == SettingsLayer::OperatorPolicy
            {
                let _ = write_settings_journal(&journal_path, &journal);
            }
        })
        .await;
}

/// Lock-free fast-path check for whether `journal_path` exists and holds any
/// pending intents.
fn has_pending_intents_fast(journal_path: &Path) -> bool {
    match read_optional_text(journal_path) {
        Ok(Some(text)) => serde_json::from_str::<AuditJournal>(&text)
            .is_ok_and(|journal| !journal.pending.is_empty()),
        Ok(None) | Err(_) => false,
    }
}

/// Reconciles any `Prepared` intents left by a crash between intent write and
/// `Published` mark against the target settings file on disk.
pub(crate) fn reconcile_prepared_intents(journal: &mut AuditJournal, settings: &Settings) -> bool {
    let mut changed = false;
    let mut keep = Vec::with_capacity(journal.pending.len());
    for mut intent in journal.pending.drain(..) {
        if intent.state == IntentState::Prepared {
            let path = settings_target_path(settings, intent.layer);
            match read_optional_text(path) {
                Ok(on_disk) => {
                    let on_disk_digest = policy_version(on_disk.as_deref().unwrap_or_default());
                    let replaced = on_disk_digest == intent.digest_after
                        && (intent.digest_before != intent.digest_after
                            || (!intent.existed_before && on_disk.is_some()));
                    changed = true;
                    if replaced {
                        intent.state = IntentState::Published;
                        keep.push(intent);
                    }
                }
                Err(_) => {
                    keep.push(intent);
                }
            }
        } else {
            keep.push(intent);
        }
    }
    journal.pending = keep;
    changed
}

pub(crate) fn ensure_settings_journal_id(
    journal: &mut AuditJournal,
    journal_path: &Path,
    now: Timestamp,
) {
    if journal.journal_id.is_empty() {
        let mut hasher = Sha256::new();
        hasher.update(journal_path.to_string_lossy().as_bytes());
        hasher.update(now.as_nanosecond().to_le_bytes());
        hasher.update(std::process::id().to_le_bytes());
        let digest = hasher.finalize();
        journal.journal_id = data_encoding::HEXLOWER.encode(&digest[..8]);
    }
}

pub(crate) fn settings_journal_path(settings: &Settings) -> PathBuf {
    parent_folder(settings.files().operator_policy()).join(SETTINGS_JOURNAL_FILE)
}

pub(crate) fn settings_target_path(settings: &Settings, layer: SettingsLayer) -> &Path {
    match layer {
        SettingsLayer::OperatorPolicy => settings.files().operator_policy(),
        _ => settings.files().user_configuration(),
    }
}

pub(crate) fn read_settings_journal(path: &Path) -> io::Result<AuditJournal> {
    match read_optional_text(path)? {
        None => Ok(AuditJournal::default()),
        Some(text) => serde_json::from_str(&text).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("settings Audit recovery journal is invalid: {error}"),
            )
        }),
    }
}

pub(crate) fn write_settings_journal(path: &Path, journal: &AuditJournal) -> io::Result<()> {
    let bytes = serde_json::to_vec(journal)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    durable::create_folder(parent_folder(path))?;
    durable::replace(path, &bytes)
}

/// The lock beside the Operator policy, held until it drops. Blocking.
#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0140: a file opened on no counted row yet; the Shared paths audit moves it onto its counted function"
)]
pub(crate) fn lock_settings_files(settings: &Settings) -> io::Result<FsFile> {
    let folder = parent_folder(settings.files().operator_policy());
    durable::create_folder(folder)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(folder.join(SETTINGS_LOCK_FILE))?;
    file.lock()?;
    Ok(file)
}

fn parent_folder(path: &Path) -> &Path {
    path.parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn read_optional_text(path: &Path) -> io::Result<Option<String>> {
    #[expect(
        clippy::disallowed_methods,
        reason = "settings recovery journal reads run under the engine's blocking policy"
    )]
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod audit_jsonl {
    goodfetch_test_support::fuzz_replay!(crate::audit::fuzz_audit_jsonl, "fuzz/audit_jsonl");
}
