//! SQLite spill persistence and blocking-thread facade for [`super::ForwardOutbox`]
//! (ADRs 0054, 0060, and 0142; #4478, #5141).

use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::sqlite_store;
use goodfetch_engine::tasks::BlockingThreads;
use rusqlite::{Connection, TransactionBehavior};

use super::DeleteFailure;
use crate::coordinator::forwarder::ReportDomains;
use crate::forwarding::ForwardEnvelope;
use crate::rendezvous::PartitionMap;
use crate::sync::Mutex;

pub(super) const FORWARD_OUTBOX_SCHEMA: &str = "CREATE TABLE pending_forwards (
    seq INTEGER NOT NULL PRIMARY KEY,
    link_json TEXT NOT NULL
) STRICT";

struct OutboxDb {
    path: PathBuf,
    sync_writes: bool,
    conn: Option<Connection>,
    /// Only this worker skips rows accepted before a failed delete. Its
    /// successor starts at zero and offers every durable row again.
    first_eligible_seq: u64,
    /// A failed delete with work outstanding ends the drain. Keep just that
    /// final admission, which can straddle pending rows, for settlement.
    accepted_at_stop: Vec<u64>,
}

impl OutboxDb {
    fn new(path: PathBuf, sync_writes: bool) -> Self {
        Self {
            path,
            sync_writes,
            conn: None,
            first_eligible_seq: 0,
            accepted_at_stop: Vec::new(),
        }
    }

    fn open_existing(&self) -> Result<Connection, String> {
        let sync = if self.sync_writes {
            sqlite_store::Synchronous::Full
        } else {
            sqlite_store::Synchronous::Normal
        };
        let opening = sqlite_store::Opening {
            folder: sqlite_store::Folder::Exists,
            access: sqlite_store::Access::ReadWrite,
            wait: sqlite_store::Wait::Busy(Duration::from_secs(5)),
            durability: sqlite_store::Durability {
                synchronous: sync,
                opening: sync,
                full_fsync: if self.sync_writes {
                    sqlite_store::FullFsync::Commits
                } else {
                    sqlite_store::FullFsync::Off
                },
                wal_on_close: sqlite_store::WalOnClose::Kept,
            },
            counting: None,
            schema: None,
        };
        sqlite_store::File::new(&self.path, None)
            .open(&opening)
            .map_err(|e| format!("open forward outbox: {e}"))
    }

    fn open_for_write(&self) -> Result<Connection, String> {
        // Only the first writer may initialize the schema. An existing
        // database without its table is damage, even if it is empty.
        match std::fs::File::create_new(&self.path) {
            Ok(file) => drop(file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return self.open_existing();
            }
            Err(error) => return Err(format!("create forward outbox: {error}")),
        }
        let conn = self.open_existing()?;
        conn.execute_batch(FORWARD_OUTBOX_SCHEMA)
            .map_err(|e| format!("init forward outbox schema: {e}"))?;
        Ok(conn)
    }

    fn open_existing_stats(&mut self) -> Result<Option<(usize, u64)>, String> {
        if !self
            .path
            .try_exists()
            .map_err(|error| format!("inspect forward outbox: {error}"))?
        {
            return Ok(None);
        }
        let conn = self.open_existing()?;
        // Keep the connection for the independent COUNT(*) fallback.
        let conn = self.conn.insert(conn);
        let (count, sequenced, max_seq): (i64, i64, i64) = conn
            .prepare_cached(
                "SELECT COUNT(*), COUNT(seq), COALESCE(MAX(seq), 0)
                 FROM (SELECT seq, link_json FROM pending_forwards)",
            )
            .and_then(|mut stmt| {
                stmt.query_row([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            })
            .map_err(|e| format!("query forward outbox stats: {e}"))?;
        // A NULL sequence falls outside both ranges in for_each_pending.
        if sequenced != count {
            return Err("a pending forwarded link has no sequence number".to_owned());
        }
        Ok(Some((
            usize::try_from(count.max(0)).unwrap_or(0),
            u64::try_from(max_seq.max(0)).unwrap_or(0),
        )))
    }

    fn persist_entries(&mut self, entries: &[(u64, ForwardEnvelope)]) -> Result<(), String> {
        if entries.is_empty() {
            return Ok(());
        }
        let conn = match self.conn.as_mut() {
            Some(conn) => conn,
            None => self.conn.insert(self.open_for_write()?),
        };
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("begin forward outbox write: {e}"))?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT OR REPLACE INTO pending_forwards (seq, link_json) VALUES (?1, ?2)",
                )
                .map_err(|e| format!("prepare forward outbox insert: {e}"))?;
            for (seq, link) in entries {
                let json = serde_json::to_string(link)
                    .expect("invariant: ForwardEnvelope encodes as JSON");
                stmt.execute((i64::try_from(*seq).unwrap_or(i64::MAX), json))
                    .map_err(|e| format!("insert forward outbox row: {e}"))?;
            }
        }
        tx.commit()
            .map_err(|e| format!("commit forward outbox write: {e}"))
    }

    /// Deletes every row of `seqs` or none: a failure drops the transaction,
    /// which rolls it back. A row that is already gone is not a failure, and
    /// a file this worker never opened holds none of its rows.
    fn delete_seqs(&mut self, seqs: &[u64]) -> Result<(), String> {
        if seqs.is_empty() {
            return Ok(());
        }
        let Some(conn) = self.conn.as_mut() else {
            return Ok(());
        };
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("begin forward outbox delete: {e}"))?;
        {
            let mut stmt = tx
                .prepare_cached("DELETE FROM pending_forwards WHERE seq = ?1")
                .map_err(|e| format!("prepare forward outbox delete: {e}"))?;
            for seq in seqs {
                stmt.execute([i64::try_from(*seq).unwrap_or(i64::MAX)])
                    .map_err(|e| format!("delete forward outbox row {seq}: {e}"))?;
            }
        }
        tx.commit()
            .map_err(|e| format!("commit forward outbox delete: {e}"))
    }

    fn forget_accepted(
        &mut self,
        mut seqs: Vec<u64>,
        next_if_drained: Option<u64>,
    ) -> Result<(), DeleteFailure> {
        let Err(error) = self.delete_seqs(&seqs) else {
            return Ok(());
        };
        let links = seqs.len();
        tracing::warn!(%error, links, "accepted forwarded links stay in the outbox");
        if let Some(next_seq) = next_if_drained {
            self.first_eligible_seq = next_seq;
            return Ok(());
        }
        seqs.sort_unstable();
        self.accepted_at_stop = seqs;
        let detail =
            format!("failed deleting {links} accepted forwarded link(s) from outbox: {error}");
        Err(DeleteFailure { detail })
    }

    fn read_unloaded(
        &mut self,
        loaded_seqs: &BTreeSet<u64>,
        limit: usize,
    ) -> Result<Vec<(u64, ForwardEnvelope)>, String> {
        if self.conn.is_none() {
            self.conn = Some(self.open_existing()?);
        }
        let mut out = Vec::with_capacity(limit);
        self.for_each_pending(|seq, json| {
            if loaded_seqs.contains(&seq) {
                return Ok(ControlFlow::Continue(()));
            }
            out.push((seq, decode_row(seq, json)?));
            Ok(if out.len() >= limit {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        })?;
        Ok(out)
    }

    /// Ownership refresh needs every key, independently of the diagnostic limit.
    fn domains_for_target(
        &self,
        target: u32,
        map: &PartitionMap,
    ) -> Result<BTreeSet<String>, String> {
        let mut domains = BTreeSet::new();
        self.for_each_pending(|seq, json| {
            let link = decode_row(seq, json)?;
            if map.owner_of(&link.domain_key).partition == target {
                domains.insert(link.domain_key);
            }
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(domains)
    }

    fn for_each_pending(
        &self,
        mut visit: impl FnMut(u64, &str) -> Result<ControlFlow<()>, String>,
    ) -> Result<(), String> {
        let Some(conn) = self.conn.as_ref() else {
            return Ok(());
        };
        // Two primary-key ranges expose corrupt negative keys without
        // walking the accepted prefix on every refill or domain scan.
        let mut stmt = conn
            .prepare_cached(
                "SELECT seq, link_json FROM pending_forwards WHERE seq < 0
                 UNION ALL
                 SELECT seq, link_json FROM pending_forwards WHERE seq >= ?1
                 ORDER BY seq",
            )
            .map_err(|e| format!("prepare forward outbox scan: {e}"))?;
        let first = i64::try_from(self.first_eligible_seq)
            .map_err(|_| "forward outbox sequence exceeds SQLite integer range".to_owned())?;
        let rows = stmt
            .query_map([first], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("query forward outbox scan: {e}"))?;
        for row in rows {
            let (seq, json) = row.map_err(|e| format!("read forward outbox row: {e}"))?;
            let seq =
                u64::try_from(seq).map_err(|_| format!("invalid negative outbox seq `{seq}`"))?;
            if self.accepted_at_stop.binary_search(&seq).is_err() && visit(seq, &json)?.is_break() {
                break;
            }
        }
        Ok(())
    }
}

fn decode_row(seq: u64, json: &str) -> Result<ForwardEnvelope, String> {
    serde_json::from_str(json).map_err(|e| format!("decode forward outbox row {seq}: {e}"))
}

/// Async facade running all [`OutboxDb`] SQLite and filesystem calls on the
/// owner's tracked [`BlockingThreads`] (`STYLE.md`, ADR 0060).
pub(super) struct OutboxStore {
    blocking: BlockingThreads,
    db: Arc<Mutex<OutboxDb>>,
}

impl OutboxStore {
    pub(super) fn new(path: PathBuf, sync_writes: bool, blocking: BlockingThreads) -> Self {
        Self {
            blocking,
            db: Arc::new(Mutex::new(OutboxDb::new(path, sync_writes))),
        }
    }

    pub(super) async fn open_existing_stats(
        &self,
    ) -> Result<Option<(usize, u64)>, (String, Option<usize>)> {
        let db = Arc::clone(&self.db);
        self.blocking
            .run(move || {
                let mut db = db.lock();
                db.open_existing_stats().map_err(|error| {
                    // A broken sequence column prevents delivery but need
                    // not hide how many rows remain.
                    let count = db.conn.as_ref().and_then(|conn| {
                        conn.prepare_cached("SELECT COUNT(*) FROM pending_forwards")
                            .and_then(|mut stmt| stmt.query_row([], |row| row.get::<_, i64>(0)))
                            .ok()
                            .and_then(|count| usize::try_from(count).ok())
                    });
                    (error, count)
                })
            })
            .await
    }

    pub(super) async fn persist_entries(
        &self,
        entries: Vec<(u64, ForwardEnvelope)>,
    ) -> Result<(), String> {
        if entries.is_empty() {
            return Ok(());
        }
        let db = Arc::clone(&self.db);
        self.blocking
            .run(move || db.lock().persist_entries(&entries))
            .await
    }

    pub(super) async fn forget_accepted(
        &self,
        seqs: Vec<u64>,
        next_if_drained: Option<u64>,
    ) -> Result<(), DeleteFailure> {
        let db = Arc::clone(&self.db);
        self.blocking
            .run(move || db.lock().forget_accepted(seqs, next_if_drained))
            .await
    }

    pub(super) async fn read_unloaded(
        &self,
        loaded_seqs: BTreeSet<u64>,
        limit: usize,
    ) -> Result<Vec<(u64, ForwardEnvelope)>, String> {
        let db = Arc::clone(&self.db);
        self.blocking
            .run(move || db.lock().read_unloaded(&loaded_seqs, limit))
            .await
    }

    pub(super) async fn domains_for_target(
        &self,
        target: u32,
        map: PartitionMap,
    ) -> Result<BTreeSet<String>, String> {
        let db = Arc::clone(&self.db);
        self.blocking
            .run(move || db.lock().domains_for_target(target, &map))
            .await
    }

    pub(super) async fn report_domains(&self, mut domains: ReportDomains) -> ReportDomains {
        let db = Arc::clone(&self.db);
        self.blocking
            .run(move || {
                let result = db.lock().for_each_pending(|seq, json| {
                    domains.insert(&decode_row(seq, json)?.domain_key);
                    Ok(ControlFlow::Continue(()))
                });
                if let Err(error) = result {
                    domains.truncated = true;
                    tracing::warn!(%error, "some domains of undelivered forwarded links are unknown");
                }
                domains
            })
            .await
    }
}
