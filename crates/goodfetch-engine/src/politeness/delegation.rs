//! The SQLite Politeness file adapter (ADRs 0129 and 0142, issue 2172):
//! pairs synchronous SQLite `IMMEDIATE` transaction primitives, `Commits`
//! row accounting, dead-holder reclaim, `REHOLD` holder updates, `JOIN_AHEAD`
//! waiter preservation, wake-endpoint turns, and partially delegated
//! `KeyState::load_delegated` reads with the shared internal
//! [`DelegationCoordinator`].

use std::mem;
use std::path::Path;
use std::time::{Duration, SystemTime};

use goodfetch_counted_work::{CountedWork, Row};
use rusqlite::{Connection, OptionalExtension as _};
use tokio::sync::oneshot;

use super::coordinator::{
    AskedTakeDispatch, ChangeDecision, ChunkAcquisition, DelegationCoordinator, GiveBackDecision,
    KeyAcquisition, RecallSnapshot, RecordEndingDecision, ReleaseCommit, StopWaitingPlan,
    TakeDecision,
};
use super::{
    Context, DELEGATE, DELEGATION, Ending, Erased, GONE_WAITERS, Holder, KeyState, NEXT_GENERATION,
    Permit, PolitenessError, REHOLD, STOP_WAITING, SharedRule, TAKE, Take, Taken, Turn, UNDELEGATE,
    WAITERS_OF, changed, in_flight, memory, milliseconds, next_turn, reclaim, sqlite_error,
};
use crate::sqlite_store;
use crate::sync::{Arc, Mutex};

/// Where a take's answer goes, once its group's Delegations are taken.
pub(super) type Answer = oneshot::Sender<Result<(Taken, Option<Turn>), PolitenessError>>;

/// The row each commit of the file counts on, which the job that runs a
/// transaction names before it: a Permit's, a Delegation's, or another.
#[derive(Clone)]
pub(super) struct Commits(Arc<Mutex<Row>>);

impl Commits {
    /// Has each commit of `connection` count in `work` on the row named
    /// last.
    ///
    /// # Errors
    ///
    /// SQLite's error.
    pub(super) fn count(connection: &Connection, work: &CountedWork) -> rusqlite::Result<Self> {
        let commits = Self(Arc::new(Mutex::new(Row::PolitenessRunTransactions)));
        let counted = commits.clone();
        let work = work.clone();
        connection.commit_hook(Some(move || {
            work.count(counted.row());
            false
        }))?;
        Ok(commits)
    }

    fn row(&self) -> Row {
        *self.0.lock()
    }

    fn count_on(&self, row: Row) {
        *self.0.lock() = row;
    }
}

/// A take waiting for its group's Delegations.
struct Asked {
    take: Take<'static>,
    answer: Answer,
}

/// The Politeness file's connection and shared local Delegation coordinator.
pub(super) struct FileBackend {
    connection: Connection,
    commits: Commits,
    coordinator: DelegationCoordinator<Holder, i64>,
    asked: Vec<Asked>,
}

/// Runs `work` in one `IMMEDIATE` transaction of `connection`, its commit
/// counted on `row`.
fn transaction<T>(
    connection: &Connection,
    commits: &Commits,
    row: Row,
    work: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    commits.count_on(row);
    sqlite_store::immediate(connection, work)
}

impl FileBackend {
    pub(super) fn new(
        connection: Connection,
        commits: Commits,
        work: CountedWork,
        wake_grace: Duration,
    ) -> Self {
        Self {
            connection,
            commits,
            coordinator: DelegationCoordinator::new(wake_grace, work),
            asked: Vec::new(),
        }
    }

    /// Takes a Permit as `take` says and sends the answer to `answer`,
    /// routing through the shared Delegation coordinator.
    pub(super) fn take(&mut self, context: &Context, take: Take<'static>, answer: Answer) {
        match self.coordinator.take(&take, |_| true, true) {
            TakeDecision::Delegated { taken, wake } => {
                let _ = answer.send(Ok((taken, wake.map(|turn| context.local(turn)))));
            }
            TakeDecision::AskDelegation => {
                self.asked.push(Asked { take, answer });
            }
            TakeDecision::BackingStore => {
                let _ = answer.send(self.taken_in_file(context, &take));
            }
        }
    }

    /// A take in one transaction of the file, counted on `E6.transactions`.
    fn taken_in_file(
        &self,
        context: &Context,
        take: &Take<'_>,
    ) -> Result<(Taken, Option<Turn>), PolitenessError> {
        transaction(
            &self.connection,
            &self.commits,
            Row::PolitenessTransactions,
            |transaction| take.in_file(transaction, context),
        )
        .map_err(|error| sqlite_error(&context.path, &error))
    }

    /// Takes the Delegations of the keys asked for since the last group in
    /// bounded SQLite transactions counted on `E6.delegation_transactions`,
    /// then answers each take in arrival order.
    pub(super) fn take_asked_delegations(&mut self, context: &Context) {
        if self.asked.is_empty() {
            return;
        }
        let asked = mem::take(&mut self.asked);
        let batch = self
            .coordinator
            .plan_delegation_chunks(&asked, |item| &item.take, |_| true);
        for chunk in batch.chunks() {
            self.delegate(context, &asked, chunk);
        }
        for asked in asked {
            let answer = match self.coordinator.dispatch_asked_take(&asked.take, |_| true) {
                AskedTakeDispatch::Delegated { taken, wake } => {
                    Ok((taken, wake.map(|turn| context.local(turn))))
                }
                AskedTakeDispatch::BackingStore => self.taken_in_file(context, &asked.take),
            };
            let _ = asked.answer.send(answer);
        }
    }

    /// Takes in one SQLite transaction the Delegation of each key in `chunk`
    /// that no other engine's live Run holds and that has no Permit or waiter
    /// in the file; rolls back partial table loads if the transaction fails.
    fn delegate(&mut self, context: &Context, asked: &[Asked], chunk: &[usize]) {
        let Some(endpoint) = &context.endpoint else {
            return;
        };
        let mut granted = vec![false; chunk.len()];
        let mut loaded = Vec::new();
        let taken = {
            let tables = self.coordinator.tables_mut();
            transaction(
                &self.connection,
                &self.commits,
                Row::PolitenessDelegationTransactions,
                |transaction| {
                    for (pos, &idx) in chunk.iter().enumerate() {
                        if delegated_in(transaction, context, endpoint, &asked[idx].take, tables)? {
                            granted[pos] = true;
                            loaded.push(idx);
                        }
                    }
                    Ok(())
                },
            )
        };
        let outcome = match taken {
            Ok(()) => {
                let results = chunk
                    .iter()
                    .enumerate()
                    .map(|(pos, &idx)| {
                        let key_outcome = if granted[pos] {
                            KeyAcquisition::Granted(asked[idx].take.holder.clone().into_owned())
                        } else {
                            KeyAcquisition::Contested
                        };
                        (idx, key_outcome)
                    })
                    .collect();
                ChunkAcquisition::Completed(results)
            }
            Err(error) => {
                tracing::warn!(%error, "the Politeness file's Delegations were not taken; their Permits are taken in the file");
                ChunkAcquisition::RolledBack { loaded }
            }
        };
        self.coordinator
            .commit_delegation_chunk(asked, |item| &item.take, outcome);
    }

    /// Gives `permit` back at `now` after its request ended as `ending`:
    /// in memory when its key's live Delegation granted it, a site's ask
    /// written back immediately on `E6.origin_transactions`, otherwise in
    /// one transaction of the file.
    pub(super) fn give_back(
        &mut self,
        context: &Context,
        permit: &Permit,
        rule: &SharedRule,
        ending: Ending,
        now: SystemTime,
    ) -> Result<(Option<SystemTime>, Option<Turn>), PolitenessError> {
        match self.coordinator.give_back(permit, rule, ending, now) {
            GiveBackDecision::BackingStore { promoted } => {
                let filed = promoted.map(|id| Permit {
                    id,
                    key: permit.key.clone(),
                    send_at: permit.send_at,
                    delegated: false,
                });
                let effective = filed.as_ref().unwrap_or(permit);
                let shared = self.coordinator.is_shared(&effective.key);
                let (given, alone) = transaction(
                    &self.connection,
                    &self.commits,
                    Row::PolitenessTransactions,
                    |transaction| {
                        let given = rule.0.given_back(transaction, effective, ending, now)?;
                        let alone = shared
                            && used_by_this_engine_alone(transaction, context, &effective.key)?;
                        Ok((given, alone))
                    },
                )
                .map_err(|error| sqlite_error(&context.path, &error))?;
                if alone {
                    self.coordinator.mark_unshared(&effective.key);
                }
                Ok(given)
            }
            GiveBackDecision::Delegated {
                ready_at,
                wake,
                needs_write_back,
                idle,
            } => {
                // An ending other than done is what the site asked, a back-off
                // or a wait: an origin's work, as a site's ask is (#1899).
                if needs_write_back {
                    let tables = self.coordinator.tables();
                    transaction(
                        &self.connection,
                        &self.commits,
                        Row::PolitenessOriginTransactions,
                        |transaction| rule.0.write_back(tables, &permit.key, transaction),
                    )
                    .map_err(|error| sqlite_error(&context.path, &error))?;
                }
                if let Some(turn) = wake {
                    return Ok((ready_at, Some(context.local(turn))));
                }
                if !idle {
                    return Ok((ready_at, None));
                }
                let plan = StopWaitingPlan {
                    idle: vec![permit.key.clone()],
                    rehold: Vec::new(),
                };
                let mut released = self
                    .release(now, plan)
                    .map_err(|error| sqlite_error(&context.path, &error))?;
                Ok((ready_at, released.pop()))
            }
        }
    }

    /// Applies `ending` to `key`'s rule state without returning a Permit or
    /// decrementing `in_flight` (ADR 0053; #4851): updates delegated memory
    /// and writes back non-`Done` endings so every sharing Run observes them.
    pub(super) fn record_ending(
        &mut self,
        context: &Context,
        key: &str,
        rule: &SharedRule,
        ending: Ending,
        now: SystemTime,
    ) -> Result<Option<SystemTime>, PolitenessError> {
        match self
            .coordinator
            .record_ending(key, rule, ending, now, |_| true)
        {
            RecordEndingDecision::Delegated {
                ready_at,
                needs_write_back,
            } => {
                if needs_write_back {
                    let tables = self.coordinator.tables();
                    transaction(
                        &self.connection,
                        &self.commits,
                        Row::PolitenessOriginTransactions,
                        |transaction| rule.0.write_back(tables, key, transaction),
                    )
                    .map_err(|error| sqlite_error(&context.path, &error))?;
                }
                Ok(ready_at)
            }
            RecordEndingDecision::BackingStore => transaction(
                &self.connection,
                &self.commits,
                Row::PolitenessOriginTransactions,
                |transaction| rule.0.recorded_ending(transaction, key, ending, now),
            )
            .map_err(|error| sqlite_error(&context.path, &error)),
        }
    }

    /// Changes the state `S` keeps under `key` as
    /// [`Politeness::change`](super::Politeness::change) does: in memory
    /// while the engine holds the Delegation it is kept under (loading
    /// non-delegated SQLite state via [`KeyState::load_delegated`]), a site's
    /// ask then written to the file; otherwise in one transaction of the
    /// file, counted on [`KeyState::TRANSACTIONS`], or with the
    /// Delegation's asks when it reads a site's ask
    /// ([`KeyState::read_an_ask`]).
    pub(super) fn change<S: KeyState, T>(
        &mut self,
        context: &Context,
        key: &S::Key,
        reads: S::Reads,
        change: impl FnOnce(&mut S) -> (T, S::Writes),
    ) -> Result<T, PolitenessError> {
        let failed = |error: rusqlite::Error| sqlite_error(&context.path, &error);
        let connection = &self.connection;
        match self
            .coordinator
            .change::<S, _, _, _, _>(
                key,
                reads,
                |_| true,
                |tables, key, reads| S::load_delegated(connection, tables, key, reads),
                change,
            )
            .map_err(failed)?
        {
            ChangeDecision::Delegated { answer, asked } => {
                if let Some((state, writes)) = asked {
                    transaction(
                        &self.connection,
                        &self.commits,
                        Row::PolitenessOriginTransactions,
                        |transaction| state.save(transaction, key, &writes),
                    )
                    .map_err(failed)?;
                }
                Ok(answer)
            }
            ChangeDecision::BackingStore(change) => {
                let commits = &self.commits;
                transaction(&self.connection, commits, S::TRANSACTIONS, |transaction| {
                    changed(transaction, key, reads, |state: &mut S| {
                        let (answer, writes) = change(state);
                        if S::read_an_ask(&writes) {
                            // A site's ask is no Permit's work, as under a
                            // Delegation (#1899).
                            commits.count_on(Row::PolitenessOriginTransactions);
                        }
                        (answer, writes)
                    })
                })
                .map_err(failed)
            }
        }
    }

    /// Gives back the Delegation of `key`, which another engine recalled
    /// at `now`, in one transaction: the key's state written back and a
    /// row in the file for each of its Permits in flight, which their
    /// give backs then delete. Answers the waiters to wake: the file's
    /// whose turn came, and each of this engine's Runs that waited in
    /// memory, which take the key in the file from then on.
    pub(super) fn recall(
        &mut self,
        context: &Context,
        key: &str,
        now: SystemTime,
    ) -> Result<Vec<Turn>, PolitenessError> {
        let Some(RecallSnapshot {
            meta: holder,
            rule,
            tables,
            permits,
            waiting,
        }) = self.coordinator.recall_snapshot(key)
        else {
            return Ok(Vec::new());
        };
        let endpoint = context.endpoint.as_deref().unwrap_or_default();
        let (rows, turn) = transaction(
            &self.connection,
            &self.commits,
            Row::PolitenessRunTransactions,
            |transaction| {
                rule.0.write_back(tables, key, transaction)?;
                let mut rows = Vec::with_capacity(permits.len());
                for _ in &permits {
                    transaction.prepare_cached(TAKE)?.execute((
                        key,
                        &holder.run_id,
                        i64::try_from(holder.epoch).unwrap_or(i64::MAX),
                        holder.run_folder.to_string_lossy(),
                        &context.engine,
                        milliseconds(now),
                    ))?;
                    rows.push(transaction.last_insert_rowid());
                }
                transaction.prepare_cached(UNDELEGATE)?.execute([key])?;
                let generation: i64 = transaction
                    .prepare_cached(NEXT_GENERATION)?
                    .query_row([key], |row| row.get(0))?;
                // The engine's own waiters waited before the recall: they
                // keep their turns ahead of the recaller's, and wait for the
                // next give back as they did in memory.
                for run_id in waiting.iter().rev() {
                    transaction
                        .prepare_cached(JOIN_AHEAD)?
                        .execute((key, run_id, endpoint, generation))?;
                }
                Ok((rows, next_turn(transaction, key, generation, now)?))
            },
        )
        .map_err(|error| sqlite_error(&context.path, &error))?;
        tracing::debug!(
            key,
            in_flight = rows.len(),
            "a recalled Delegation is given back"
        );
        let promoted = permits.into_iter().zip(rows).collect();
        self.coordinator
            .finish_delegation_release(key, ReleaseCommit::Recalled { promoted });
        Ok(turn.into_iter().collect())
    }

    /// Withdraws `run_id` as a waiter of every key, as its Run stops, and
    /// gives back the Delegations no running Run of the engine holds a
    /// Permit of; answers the waiters whose turn came.
    pub(super) fn stop_waiting(
        &mut self,
        context: &Context,
        run_id: &str,
        now: SystemTime,
    ) -> Result<Vec<Turn>, PolitenessError> {
        let failed = |error: rusqlite::Error| sqlite_error(&context.path, &error);
        let endpoint = context.endpoint.as_deref().unwrap_or_default();
        transaction(
            &self.connection,
            &self.commits,
            Row::PolitenessRunTransactions,
            |transaction| {
                transaction
                    .prepare_cached(STOP_WAITING)?
                    .execute((run_id, endpoint))
                    .map(drop)
            },
        )
        .map_err(failed)?;
        let plan = self.coordinator.stop_waiting(run_id, |holder, runs| {
            !runs.iter().any(|run| run.run_id == holder.run_id)
        });
        self.release(now, plan).map_err(failed)
    }

    /// Gives back, in one transaction, each idle Delegation in `plan`, its
    /// state written back to the file, and names another running Run in the
    /// row of each Delegation needing `REHOLD`; answers the waiters of the
    /// keys given back whose turn came.
    fn release(&mut self, now: SystemTime, plan: StopWaitingPlan) -> rusqlite::Result<Vec<Turn>> {
        if plan.is_empty() {
            return Ok(Vec::new());
        }
        let coordinator = &self.coordinator;
        let tables = coordinator.tables();
        let turns = transaction(
            &self.connection,
            &self.commits,
            Row::PolitenessRunTransactions,
            |transaction| {
                let mut turns = Vec::new();
                for key in &plan.idle {
                    if let Some(rule) = coordinator.delegation_rule(key) {
                        rule.0.write_back(tables, key, transaction)?;
                    }
                    transaction.prepare_cached(UNDELEGATE)?.execute([key])?;
                    let generation: i64 = transaction
                        .prepare_cached(NEXT_GENERATION)?
                        .query_row([key], |row| row.get(0))?;
                    turns.extend(next_turn(transaction, key, generation, now)?);
                }
                for (key, holder) in &plan.rehold {
                    transaction.prepare_cached(REHOLD)?.execute((
                        key,
                        &holder.run_id,
                        i64::try_from(holder.epoch).unwrap_or(i64::MAX),
                        holder.run_folder.to_string_lossy(),
                    ))?;
                }
                Ok(turns)
            },
        )?;
        for key in plan.idle {
            self.coordinator.finish_delegation_release(
                &key,
                ReleaseCommit::Idle {
                    promoted: Vec::new(),
                },
            );
        }
        for (key, holder) in plan.rehold {
            self.coordinator.update_meta(&key, holder);
        }
        Ok(turns)
    }

    /// Removes the waiters whose endpoint `gone` is gone, and answers the
    /// next waiter of `key` in turn for `generation`, in one transaction.
    pub(super) fn gone_waiters(
        &self,
        context: &Context,
        gone: &str,
        key: &str,
        generation: i64,
        now: SystemTime,
    ) -> Result<Option<Turn>, PolitenessError> {
        transaction(
            &self.connection,
            &self.commits,
            Row::PolitenessRunTransactions,
            |transaction| {
                transaction.prepare_cached(GONE_WAITERS)?.execute([gone])?;
                next_turn(transaction, key, generation, now)
            },
        )
        .map_err(|error| sqlite_error(&context.path, &error))
    }

    /// Whether the Delegation of `key` is no longer held by another
    /// engine's live Run, so a recall that found its holder's endpoint
    /// gone lets the recaller retake the key at once. A read outside a
    /// transaction: it changes nothing, and the retake reclaims.
    pub(super) fn holder_gone(
        &self,
        context: &Context,
        key: &str,
    ) -> Result<bool, PolitenessError> {
        delegation_holder(&self.connection, context, key)
            .map(|holder| !matches!(holder, DelegationHolder::Live(_)))
            .map_err(|error| sqlite_error(&context.path, &error))
    }
}

/// Who holds the Delegation of `key`, as one engine sees it.
enum DelegationHolder {
    /// No other engine's Run holds it.
    Free,
    /// Another engine's live Run holds it, woken at this endpoint.
    Live(String),
    /// Another engine's Run that is gone holds it, until it is reclaimed.
    Gone { run_id: String, epoch: i64 },
}

/// Who holds the Delegation of `key`, read on `connection`.
fn delegation_holder(
    connection: &Connection,
    context: &Context,
    key: &str,
) -> rusqlite::Result<DelegationHolder> {
    let held: Option<(String, i64, String, String, String)> = connection
        .prepare_cached(DELEGATION)?
        .query_row([key], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .optional()?;
    let Some((run_id, epoch, folder, engine, endpoint)) = held else {
        return Ok(DelegationHolder::Free);
    };
    if engine == context.engine {
        return Ok(DelegationHolder::Free);
    }
    if (context.holder_gone)(Path::new(&folder), u64::try_from(epoch).unwrap_or_default()) {
        Ok(DelegationHolder::Gone { run_id, epoch })
    } else {
        Ok(DelegationHolder::Live(endpoint))
    }
}

/// The wake endpoint of another engine whose live Run holds the
/// Delegation of `key`, if one does; one whose Run is gone is reclaimed,
/// in `transaction`, and the key's next request counts its delay from
/// `now`, as its holder may have sent one then.
///
/// # Errors
///
/// SQLite's error.
pub(super) fn held_elsewhere(
    transaction: &Connection,
    context: &Context,
    key: &str,
    rule: &dyn Erased,
    now: SystemTime,
) -> rusqlite::Result<Option<String>> {
    let (run_id, epoch) = match delegation_holder(transaction, context, key)? {
        DelegationHolder::Free => return Ok(None),
        DelegationHolder::Live(endpoint) => return Ok(Some(endpoint)),
        DelegationHolder::Gone { run_id, epoch } => (run_id, epoch),
    };
    tracing::debug!(%run_id, epoch, key, "the Delegation of a gone Run is reclaimed");
    transaction.prepare_cached(UNDELEGATE)?.execute([key])?;
    rule.restarted(transaction, key, now)?;
    Ok(None)
}

/// Whether the file holds no Permit of `key` another engine took and no
/// waiter of it at another endpoint, so this engine may ask for its
/// Delegation again.
fn used_by_this_engine_alone(
    transaction: &Connection,
    context: &Context,
    key: &str,
) -> rusqlite::Result<bool> {
    let endpoint = context.endpoint.as_deref().unwrap_or_default();
    let others: i64 = transaction
        .prepare_cached(USED_ELSEWHERE)?
        .query_row((key, &context.engine, endpoint), |row| row.get(0))?;
    Ok(others == 0)
}

/// The Permits of a key another engine holds, and its waiters at another
/// endpoint.
pub(super) const USED_ELSEWHERE: &str =
    "SELECT (SELECT count(*) FROM permits WHERE key = ?1 AND engine != ?2)
    + (SELECT count(*) FROM waiters WHERE key = ?1 AND endpoint != ?3)";

/// A waiter of a recalled Delegation, put ahead of every waiter the file
/// has for its key, the recaller's included, as woken for the recall's
/// generation: the next give back wakes it.
pub(super) const JOIN_AHEAD: &str =
    "INSERT OR IGNORE INTO waiters (key, run_id, endpoint, turn, woken, woken_at)
    VALUES (?1, ?2, ?3, (SELECT coalesce(min(turn), 1) FROM waiters WHERE key = ?1) - 1, ?4, 0)";

/// Takes the Delegation of `take`'s key in `transaction`, its state loaded
/// into `tables`, when no other engine's live Run holds it and the file
/// holds no Permit or waiter of it, the Permits of gone Runs reclaimed
/// first; answers whether it did.
fn delegated_in(
    transaction: &Connection,
    context: &Context,
    endpoint: &str,
    take: &Take<'_>,
    tables: &mut memory::MemoryTables,
) -> rusqlite::Result<bool> {
    let key = &*take.key;
    if held_elsewhere(transaction, context, key, &*take.rule.0, take.now)?.is_some() {
        return Ok(false);
    }
    reclaim(transaction, context, key)?;
    let waiters: i64 = transaction
        .prepare_cached(WAITERS_OF)?
        .query_row([key], |row| row.get(0))?;
    if in_flight(transaction, key)? > 0 || waiters > 0 {
        return Ok(false);
    }
    let holder = &*take.holder;
    transaction.prepare_cached(DELEGATE)?.execute((
        key,
        &holder.run_id,
        i64::try_from(holder.epoch).unwrap_or(i64::MAX),
        holder.run_folder.to_string_lossy(),
        &context.engine,
        endpoint,
    ))?;
    take.rule.0.delegate(transaction, key, tables)?;
    Ok(true)
}
