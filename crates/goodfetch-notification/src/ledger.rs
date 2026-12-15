//! The delivery ledger (ADR 0027): one row per event and channel in the
//! Run's own run file, so it moves with the Run and a resumed Run, on this
//! engine or another, finds what was sent. An attempt is claimed, in a
//! synced commit, before anything is sent; a claim of an earlier run epoch
//! that never settled was in flight when its Run stopped, and is settled
//! `uncertain`, never sent again. A delivered, failed or uncertain event
//! is never claimed again, so a status change notifies once.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use goodfetch_engine::entropy::RunEntropy;
use goodfetch_engine::run_state::{RunState, RunStateError, RunStateTables, run_row};
use goodfetch_engine::runs::{RunReader, Runs};
use goodfetch_protocol::run::RunId;
use rusqlite::{Connection, OptionalExtension as _, params};

use crate::message::EventId;
use crate::sync::AsyncMutex;

#[cfg(test)]
mod tests;

/// The ledger's table, which every run file holds.
pub const TABLES: RunStateTables = RunStateTables {
    name: "notification",
    statements: &[
        "CREATE TABLE IF NOT EXISTS notification_deliveries (
        event_id TEXT NOT NULL,
        channel TEXT NOT NULL,
        state TEXT NOT NULL,
        attempt INTEGER NOT NULL,
        run_epoch INTEGER NOT NULL,
        next_attempt_at INTEGER,
        failure TEXT,
        sink_owner BLOB,
        sink_notification_id INTEGER,
        CHECK ((sink_owner IS NULL) = (sink_notification_id IS NULL)),
        PRIMARY KEY (event_id, channel)
    ) STRICT",
        "CREATE INDEX IF NOT EXISTS pending_sink_notifications
         ON notification_deliveries (state, attempt, sink_notification_id)
         WHERE sink_notification_id IS NOT NULL AND (state = 'waiting' OR state = 'sending')",
    ],
};

/// One live activation of Sink delivery. A discarded Run's replacement
/// can reuse its ID, epoch, event and source row. A resume takes a new
/// live epoch even if two independently seeded engines draw the same nonce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SinkOwner {
    epoch: u64,
    nonce: [u8; 16],
}

impl SinkOwner {
    /// Activate once before probing any Sink. A composition without the
    /// Notification contribution has no ledger to resume.
    ///
    /// # Errors
    ///
    /// As [`RunState::read`] and [`RunState::write`].
    ///
    /// # Cancel safety
    ///
    /// A queued transfer may still commit. No send starts until it returns.
    pub async fn activate(
        state: &RunState,
        entropy: &RunEntropy,
    ) -> Result<Option<Self>, RunStateError> {
        let available: bool = state
            .read(|db| {
                db.prepare_cached(
                    "SELECT EXISTS (SELECT 1 FROM sqlite_schema
                                    WHERE type = 'table' AND name = 'notification_deliveries')",
                )?
                .query_row([], |row| row.get(0))
            })
            .await?;
        if !available {
            return Ok(None);
        }
        let mut stream = entropy.fork().await;
        let mut nonce = [0; 16];
        nonce[..8].copy_from_slice(&stream.next_u64().to_le_bytes());
        nonce[8..].copy_from_slice(&stream.next_u64().to_le_bytes());
        let owner = Self {
            epoch: state.epoch(),
            nonce,
        };
        if owner.epoch > 1 {
            state
                .write(move |db| {
                    let epoch = to_column(owner.epoch);
                    db.prepare_cached(
                        "UPDATE notification_deliveries SET state = 'uncertain'
                         WHERE sink_notification_id IS NOT NULL AND state = 'sending'
                           AND run_epoch < ?1",
                    )?
                    .execute([epoch])?;
                    db.prepare_cached(
                        "UPDATE notification_deliveries SET run_epoch = ?1, sink_owner = ?2
                         WHERE sink_notification_id IS NOT NULL AND state = 'waiting'
                           AND attempt = 0 AND run_epoch < ?1",
                    )?
                    .execute(params![epoch, owner.nonce])?;
                    Ok(())
                })
                .await?;
        }
        Ok(Some(owner))
    }

    /// Next source with a first attempt still waiting for this activation.
    ///
    /// # Errors
    ///
    /// Returns SQLite's error when the ledger cannot be read.
    pub fn next_waiting(self, db: &Connection, after: i64) -> rusqlite::Result<Option<i64>> {
        db.prepare_cached(
            "SELECT sink_notification_id FROM notification_deliveries
             WHERE state = 'waiting' AND attempt = 0 AND sink_notification_id > ?1
               AND run_epoch = ?2 AND sink_owner = ?3
             ORDER BY sink_notification_id LIMIT 1",
        )?
        .query_row(params![after, to_column(self.epoch), self.nonce], |row| {
            row.get(0)
        })
        .optional()
    }

    /// Queue the first attempt alongside the event, before waiting for a turn.
    pub(crate) fn enqueue(
        self,
        db: &Connection,
        id: i64,
        event: &EventId,
        channel: &str,
    ) -> rusqlite::Result<()> {
        if run_row::epoch(db)? != self.epoch {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        db.prepare_cached(
            "INSERT INTO notification_deliveries
                 (event_id, channel, state, attempt, run_epoch, next_attempt_at, sink_owner, sink_notification_id)
             VALUES (?1, ?2, 'waiting', 0, ?3, 0, ?4, ?5)
             ON CONFLICT (event_id, channel) DO NOTHING",
        )?.execute(params![event.as_str(), channel, to_column(self.epoch), self.nonce, id])?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SinkSource {
    owner: SinkOwner,
    id: i64,
}

/// What the ledger holds of one event on one channel. An attempt is
/// counted from 0, the first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    /// `attempt` is being sent by the engine of `run_epoch`.
    Sending {
        /// The attempt.
        attempt: u32,
        /// The run epoch of the engine that claimed it.
        run_epoch: u64,
    },
    /// `attempt` is queued for `at`, including a first attempt not yet claimed.
    Waiting {
        /// The next attempt.
        attempt: u32,
        /// When it is sent, to the millisecond.
        at: SystemTime,
    },
    /// `attempt` delivered it.
    Delivered {
        /// The attempt that delivered it.
        attempt: u32,
    },
    /// `attempt` failed for good, with the failure's name.
    Failed {
        /// The last attempt.
        attempt: u32,
        /// Its failure's name, such as `gone`.
        failure: String,
    },
    /// `attempt` was in flight when its Run stopped, so whether it arrived
    /// is unknown: it is never sent again.
    Uncertain {
        /// The attempt in flight.
        attempt: u32,
    },
}

/// What a claim of an attempt found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Claim {
    /// The attempt is this engine's to send.
    Claimed(Attempt),
    /// The ledger already held the event: delivered, failed, uncertain, or
    /// an attempt in flight on this engine.
    Held(Entry),
}

/// The claim that must still own the row when a send settles. Post-Run
/// bookkeeping takes a new writer epoch on every transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attempt {
    event: EventId,
    channel: String,
    number: u32,
    run_epoch: u64,
    sink: Option<SinkSource>,
}

/// How a claimed attempt ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Settled {
    /// It delivered the event.
    Delivered,
    /// It failed for a while: `attempt` is sent at `at`.
    RetryAt {
        /// The next attempt.
        attempt: u32,
        /// When it is sent.
        at: SystemTime,
    },
    /// It failed for good, with the failure's name.
    Failed(&'static str),
    /// It was abandoned in flight so whether it arrived is unknown: never
    /// sent again.
    Uncertain,
}

/// The delivery ledger of one Run.
#[derive(Clone, Debug)]
pub struct Ledger {
    state: RunState,
    daemon: Option<Arc<Daemon>>,
    sink: Option<SinkSource>,
}

#[derive(Debug)]
struct Daemon {
    runs: Runs,
    id: RunId,
    reader: Arc<AsyncMutex<RunReader>>,
}

impl Ledger {
    /// The ledger in `state`, the Run's run file, which holds [`TABLES`].
    pub fn new(state: RunState) -> Self {
        Self {
            state,
            daemon: None,
            sink: None,
        }
    }

    /// Enables bookkeeping after this Run ends. The reader follows the
    /// original Run and serializes edits shared by its Daemon tasks.
    #[must_use]
    pub fn with_daemon(
        mut self,
        runs: Runs,
        id: RunId,
        reader: Arc<AsyncMutex<RunReader>>,
    ) -> Self {
        self.daemon = Some(Arc::new(Daemon { runs, id, reader }));
        self
    }

    /// Limit delivery to the rows queued for this Sink Notification.
    #[must_use]
    pub fn for_sink(mut self, owner: SinkOwner, id: i64) -> Self {
        self.sink = Some(SinkSource { owner, id });
        self
    }

    /// Only a still-queued first attempt can take a turn on the Sink path.
    pub(crate) fn queued_only(&self) -> bool {
        self.sink.is_some()
    }

    // A closed mailbox may race a write. Both operations below check the
    // exact current row again. Never repeat a failed post-Run commit.
    async fn write<T, F>(&self, attempt: Attempt, work: F) -> Result<T, RunStateError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection, Attempt) -> rusqlite::Result<T> + Clone + Send + 'static,
    {
        let Some(daemon) = &self.daemon else {
            return self.state.write(move |db| work(db, attempt)).await;
        };
        let live = work.clone();
        let original = attempt.clone();
        match self.state.write(move |db| live(db, original)).await {
            Err(RunStateError::Closed) => {}
            other => return other,
        }
        let source = self.sink.ok_or(RunStateError::Closed)?;
        let mut reader = daemon.reader.lock().await;
        while reader.is_live().await {
            reader.changed().await;
        }
        // Once the original writer ends, this reader opens the file now at
        // the Run's path. Even taking a maintenance writer advances its epoch.
        // Avoid that for stale tasks, then check again inside the transaction.
        let check = attempt.clone();
        let current = reader
            .read(move |db| {
                Ok(read(db, check.event.as_str(), &check.channel)?.is_some_and(|row| {
                    row.sink == Some(source)
                        && matches!(
                            row.entry,
                            Entry::Waiting { attempt, .. } | Entry::Sending { attempt, .. }
                                if attempt == check.number
                        )
                }))
            })
            .await
            .map_err(|error| {
                tracing::warn!(%error, run_id = %daemon.id, "could not read the ended Run's Notification ledger");
                RunStateError::Closed
            })?;
        if !current {
            return Err(RunStateError::Closed);
        }
        daemon
            .runs
            .update_ended(daemon.id.clone(), move |db| work(db, attempt))
            .await
            .map_err(|error| {
                tracing::warn!(%error, run_id = %daemon.id, "could not update the ended Run's Notification ledger");
                RunStateError::Closed
            })
    }

    /// What it holds of `event` on `channel`.
    ///
    /// # Errors
    ///
    /// As [`RunState::read`].
    ///
    /// # Cancel safety
    ///
    /// Dropping the future only stops waiting.
    pub async fn entry(
        &self,
        event: &EventId,
        channel: &str,
    ) -> Result<Option<Entry>, RunStateError> {
        let key = (event.as_str().to_owned(), channel.to_owned());
        let sink = self.sink;
        self.state
            .read(move |connection| {
                Ok(read(connection, &key.0, &key.1)?
                    .filter(|row| sink.is_none() || sink == row.sink)
                    .map(|row| row.entry))
            })
            .await
    }

    /// Claims `attempt` of `event` on `channel` for this engine, in a
    /// synced commit: the first attempt of an event it holds nothing of, or
    /// the attempt it waits to send. A claim an earlier run epoch left
    /// unsettled is settled `uncertain` instead.
    ///
    /// # Errors
    ///
    /// As [`RunState::write`].
    ///
    /// # Cancel safety
    ///
    /// As [`RunState::write`]'s: a dropped claim may still commit, and its
    /// attempt then reads `sending` until a later run epoch settles it
    /// `uncertain`, so the event is never sent twice.
    pub async fn claim(
        &self,
        event: &EventId,
        channel: &str,
        attempt: u32,
    ) -> Result<Claim, RunStateError> {
        let epoch = self.state.epoch();
        let sink = self.sink;
        if sink.is_some_and(|source| source.owner.epoch != epoch) {
            return Err(RunStateError::Closed);
        }
        let claim = Attempt {
            event: event.clone(),
            channel: channel.to_owned(),
            number: attempt,
            run_epoch: epoch,
            sink,
        };
        let result = self
            .write(claim, move |connection, claim| {
                let (event, channel) = (claim.event.as_str(), claim.channel.as_str());
                // Read and transition in the same writer transaction. The post-Run
                // writer's maintenance epoch never replaces the live owner's epoch.
                match read(connection, event, channel)? {
                    None if sink.is_some() => return Err(rusqlite::Error::QueryReturnedNoRows),
                    None => {
                        connection
                            .prepare_cached(
                                "INSERT INTO notification_deliveries
                                     (event_id, channel, state, attempt, run_epoch)
                                 VALUES (?1, ?2, 'sending', ?3, ?4)",
                            )?
                            .execute(params![event, channel, attempt, to_column(epoch)])?;
                    }
                    Some(row) if row.sink != sink => return Ok(Claim::Held(row.entry)),
                    Some(Row {
                        entry: Entry::Waiting { attempt: next, .. },
                        ..
                    }) if next == attempt => {
                        connection
                            .prepare_cached(
                                "UPDATE notification_deliveries
                                 SET state = 'sending', run_epoch = ?3, next_attempt_at = NULL
                                 WHERE event_id = ?1 AND channel = ?2",
                            )?
                            .execute(params![event, channel, to_column(epoch)])?;
                    }
                    Some(Row {
                        entry: Entry::Sending { attempt, run_epoch },
                        ..
                    }) if run_epoch < epoch && sink.is_none() => {
                        connection
                            .prepare_cached(
                                "UPDATE notification_deliveries SET state = 'uncertain'
                                 WHERE event_id = ?1 AND channel = ?2",
                            )?
                            .execute(params![event, channel])?;
                        return Ok(Claim::Held(Entry::Uncertain { attempt }));
                    }
                    Some(row) => return Ok(Claim::Held(row.entry)),
                }
                Ok(Claim::Claimed(claim))
            })
            .await?;
        // A post-Run commit can finish just as the Run resumes. Check the
        // live owner again before handing a send to the channel.
        if sink.is_some() && matches!(result, Claim::Claimed(_)) {
            let current = self
                .entry(event, channel)
                .await?
                .ok_or(RunStateError::Closed)?;
            if current
                != (Entry::Sending {
                    attempt,
                    run_epoch: epoch,
                })
            {
                return Ok(Claim::Held(current));
            }
        }
        Ok(result)
    }

    /// Settles the exact attempt this engine claimed. A later attempt
    /// or a new Run generation is left as it is.
    ///
    /// # Errors
    ///
    /// As [`RunState::write`].
    ///
    /// # Cancel safety
    ///
    /// As [`RunState::write`]'s: a dropped settlement may still commit; one
    /// that does not leaves the attempt `sending`, as a claim with no
    /// settlement.
    pub async fn settle(&self, claim: Attempt, settled: Settled) -> Result<(), RunStateError> {
        if claim.run_epoch != self.state.epoch() || claim.sink != self.sink {
            return Ok(());
        }
        let epoch = to_column(claim.run_epoch);
        self.write(claim, move |connection, claim| {
            let (state, next, at, failure) = match settled {
                Settled::Delivered => ("delivered", None, None, None),
                Settled::RetryAt { attempt, at } => {
                    ("waiting", Some(attempt), Some(milliseconds(at)), None)
                }
                Settled::Failed(failure) => ("failed", None, None, Some(failure)),
                Settled::Uncertain => ("uncertain", None, None, None),
            };
            connection
                .prepare_cached(
                    "UPDATE notification_deliveries
                     SET state = ?3, attempt = coalesce(?4, attempt),
                         next_attempt_at = ?5, failure = ?6
                     WHERE event_id = ?1 AND channel = ?2
                       AND state = 'sending' AND run_epoch = ?7 AND attempt = ?8
                       AND sink_owner IS ?9 AND sink_notification_id IS ?10",
                )?
                .execute(params![
                    claim.event.as_str(),
                    claim.channel,
                    state,
                    next,
                    at,
                    failure,
                    epoch,
                    claim.number,
                    claim.sink.map(|source| source.owner.nonce),
                    claim.sink.map(|source| source.id),
                ])?;
            Ok(())
        })
        .await
    }
}

struct Row {
    entry: Entry,
    sink: Option<SinkSource>,
}

/// The row of `event` on `channel`.
fn read(connection: &Connection, event: &str, channel: &str) -> rusqlite::Result<Option<Row>> {
    connection
        .prepare_cached(
            "SELECT state, attempt, run_epoch, next_attempt_at, failure, sink_owner, sink_notification_id
             FROM notification_deliveries WHERE event_id = ?1 AND channel = ?2",
        )?
        .query_row(params![event, channel], |row| {
            let state: String = row.get(0)?;
            let attempt: u32 = row.get(1)?;
            let run_epoch = u64::try_from(row.get::<_, i64>(2)?).unwrap_or_default();
            let sink = match row.get(5)? {
                Some(nonce) => Some(SinkSource {
                    owner: SinkOwner { epoch: run_epoch, nonce },
                    id: row.get(6)?,
                }),
                None => None,
            };
            let entry = match state.as_str() {
                "sending" => Entry::Sending {
                    attempt,
                    run_epoch,
                },
                "waiting" => Entry::Waiting {
                    attempt,
                    at: UNIX_EPOCH
                        + Duration::from_millis(
                            u64::try_from(row.get::<_, i64>(3)?).unwrap_or_default(),
                        ),
                },
                "delivered" => Entry::Delivered { attempt },
                "failed" => Entry::Failed {
                    attempt,
                    failure: row.get(4)?,
                },
                _ => Entry::Uncertain { attempt },
            };
            Ok(Row { entry, sink })
        })
        .optional()
}

/// `epoch` as SQLite's signed integer.
fn to_column(epoch: u64) -> i64 {
    i64::try_from(epoch).unwrap_or(i64::MAX)
}

/// `at` in milliseconds since the Unix epoch, as the ledger keeps it.
fn milliseconds(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |since| {
        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
    })
}
