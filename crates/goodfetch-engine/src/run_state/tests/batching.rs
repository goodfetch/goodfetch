//! The writer's open batch at a level that batches attempts (ADR 0142):
//! an attempt's write is answered before its batch is written, a barrier,
//! a threshold, the interval or the writer's end writes the batch, and a
//! batch costs one transaction and one sync, all or nothing.

use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_counted_work::{BatchSealCounts, Row};
use goodfetch_protocol::run::durability::BatchThreshold;
use goodfetch_test_support::{CountingVfs, CrashKind, CrashVfs, IoFault, TestEnv, after_crash};

use super::{insert, items, run_row, with_writer_options};
use crate::run_state::{
    BatchSync, Durability, RunState, RunStateError, RunStateOptions, Syncing, open_reader,
};
use crate::sync::{AtomicBool, Ordering};

/// An attempt's write of `value` that ends one attempt.
async fn ended(state: &RunState, value: i64) {
    state
        .write_with(Syncing::Attempt { ended: 1, bytes: 0 }, insert(value))
        .await
        .unwrap();
}

fn at(value: u64) -> BatchThreshold {
    BatchThreshold::At(NonZeroU64::new(value).unwrap())
}

/// `batch`'s preset with only the thresholds given.
fn batching(pages: BatchThreshold, interval: BatchThreshold, bytes: BatchThreshold) -> Durability {
    Durability {
        pages,
        interval,
        bytes,
        ..Durability::BATCH
    }
}

fn options(durability: Durability) -> RunStateOptions {
    RunStateOptions {
        durability,
        ..RunStateOptions::default()
    }
}

/// Waits until the writer acknowledged more commits than `before`.
async fn committed_after(state: &RunState, before: u64) {
    state
        .commits()
        .wait_for(|count| *count > before)
        .await
        .unwrap();
}

/// At `batch`, an attempt's write is answered once it is in the open batch,
/// which a reader does not see; a barrier writes the batch with its own
/// write before it answers.
///
/// Covers: `story:3-25`, `setting:run_state.durability`
#[test]
fn at_batch_an_attempts_write_is_answered_before_a_barrier_writes_its_batch() {
    let env = TestEnv::new();

    let (before, after) = with_writer_options(&env, &options(Durability::BATCH), async |state| {
        ended(state, 1).await;
        let before = state.read(items).await.unwrap();
        state.write(insert(2)).await.unwrap();
        (before, state.read(items).await.unwrap())
    });

    assert_eq!((before, after), (vec![], vec![1, 2]));
}

/// A seal writes the open batch and answers once it is in the file, so a
/// read that follows it sees every write answered before it; with no batch
/// open it commits nothing.
///
/// Covers: `story:3-25`
#[test]
fn a_seal_writes_the_open_batch_and_with_none_open_commits_nothing() {
    let env = TestEnv::new();
    let options = options(Durability::BATCH);
    let work = options.work.clone();

    let (sealed, transactions) = with_writer_options(&env, &options, async |state| {
        ended(state, 1).await;
        state.seal().await.unwrap();
        let sealed = state.read(items).await.unwrap();
        let before = work.read(Row::RunTransactions);
        state.seal().await.unwrap();
        (sealed, work.read(Row::RunTransactions) - before)
    });

    assert_eq!((sealed, transactions), (vec![1], 0));
}

/// At `full`, each attempt's writes are a batch of their own: an attempt's
/// write is synced and in the file as it is answered.
///
/// Covers: `story:3-25`, `setting:run_state.durability`
#[test]
fn at_full_an_attempts_write_is_synced_and_written_as_it_is_answered() {
    let env = TestEnv::new();
    let vfs = CountingVfs::register();
    let options = RunStateOptions {
        vfs: Some(vfs.name().to_owned()),
        ..options(Durability::FULL)
    };

    let (synced, found) = with_writer_options(&env, &options, async |state| {
        state.write(run_row).await.unwrap();
        let before = vfs.syncs();
        ended(state, 1).await;
        (vfs.syncs() - before, state.read(items).await.unwrap())
    });

    assert_eq!((synced, found), (1, vec![1]));
}

/// The attempts a batch ended, the bytes of its rows and its age each seal
/// it at their threshold: the writer writes it without a barrier.
///
/// Covers: `setting:run_state.batch.pages`, `setting:run_state.batch.bytes`,
/// `setting:run_state.batch.interval`
#[rstest::rstest]
#[case::pages(batching(at(3), BatchThreshold::Never, BatchThreshold::Never), Syncing::Attempt { ended: 1, bytes: 0 }, 3)]
#[case::bytes(batching(BatchThreshold::Never, BatchThreshold::Never, at(100)), Syncing::Attempt { ended: 0, bytes: 40 }, 3)]
fn a_threshold_writes_the_batch_it_reaches(
    #[case] durability: Durability,
    #[case] syncing: Syncing,
    #[case] writes: i64,
) {
    let env = TestEnv::new();

    let (short, reached) = with_writer_options(&env, &options(durability), async |state| {
        let before = *state.commits().borrow();
        for value in 1..writes {
            state.write_with(syncing, insert(value)).await.unwrap();
        }
        let short = state.read(items).await.unwrap();
        state.write_with(syncing, insert(writes)).await.unwrap();
        committed_after(state, before).await;
        (short, state.read(items).await.unwrap())
    });

    assert_eq!((short, reached), (vec![], vec![1, 2, 3]));
}

/// The interval writes an idle writer's open batch once it passed since
/// the batch opened.
///
/// Covers: `setting:run_state.batch.interval`
#[test]
fn the_interval_writes_an_idle_writers_open_batch() {
    let env = TestEnv::new();
    let interval = Duration::from_millis(1_000);
    let durability = batching(BatchThreshold::Never, at(1_000), BatchThreshold::Never);

    let (early, late) = with_writer_options(&env, &options(durability), async |state| {
        ended(state, 1).await;
        tokio::time::sleep(interval / 2).await;
        let early = state.read(items).await.unwrap();
        tokio::time::sleep(interval).await;
        (early, state.read(items).await.unwrap())
    });

    assert_eq!((early, late), (vec![], vec![1]));
}

/// A writer whose every handle is gone writes its open batch as it ends,
/// so the file holds it when it opens again.
///
/// Covers: `story:3-25`
#[test]
fn a_writer_whose_handles_are_gone_writes_its_open_batch() {
    let env = TestEnv::new();
    let durability = batching(
        BatchThreshold::Never,
        BatchThreshold::Never,
        BatchThreshold::Never,
    );
    with_writer_options(&env, &options(durability), async |state| {
        ended(state, 1).await;
        ended(state, 2).await;
    });

    let reopened = with_writer_options(&env, &options(durability), async |state| {
        state.read(items).await.unwrap()
    });

    assert_eq!(reopened, vec![1, 2]);
}

/// A batch is one transaction and one sync, however many attempts it
/// holds, at `batch` (`run_state.batch.sync: each`).
///
/// Covers: `story:3-25`, `setting:run_state.durability`
#[test]
fn a_batch_of_attempts_and_its_barrier_commit_in_one_synced_transaction() {
    let env = TestEnv::new();
    let vfs = CountingVfs::register();
    let options = RunStateOptions {
        vfs: Some(vfs.name().to_owned()),
        ..options(Durability::BATCH)
    };
    let work = options.work.clone();

    let (transactions, syncs) = with_writer_options(&env, &options, async |state| {
        state.write(run_row).await.unwrap();
        let (transactions, syncs) = (work.read(Row::RunTransactions), vfs.syncs());
        for value in 1..=5 {
            ended(state, value).await;
        }
        state.write(insert(6)).await.unwrap();
        (
            work.read(Row::RunTransactions) - transactions,
            vfs.syncs() - syncs,
        )
    });

    assert_eq!((transactions, syncs), (1, 1));
}

/// A batch is written all or nothing: a power cut before its commit leaves
/// the run file as of the batch before, though its attempts were answered.
///
/// Covers: `story:3-25`
#[test]
fn a_power_cut_inside_an_open_batch_leaves_the_file_as_of_the_batch_before() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("open-batch"), env.seed()).unwrap();
    let options = RunStateOptions {
        vfs: Some(vfs.name().to_owned()),
        ..options(Durability::BATCH)
    };
    let path = env.folder().join("run.sqlite");

    with_writer_options(&env, &options, async |state| {
        state.write(insert(1)).await.unwrap();
        ended(state, 2).await;
        vfs.crash(CrashKind::PowerCut);
    });
    let after = after_crash(&vfs, &path.to_string_lossy()).unwrap();

    assert_eq!(items(&after).unwrap(), vec![1]);
}

/// At `off`, the writer's last write rides the batch open when the writer
/// stops, which its stop writes as one batch; the sync that clears the
/// "unclean" mark then writes nothing of the batch's.
///
/// Covers: `story:3-27`, `setting:run_state.durability`
#[test]
fn at_off_the_last_write_rides_the_open_batch_its_stop_writes() {
    let env = TestEnv::new();
    let options = options(Durability::OFF);
    let work = options.work.clone();

    let batches = with_writer_options(&env, &options, async |state| {
        let before = work.read(Row::RunBatches);
        ended(state, 1).await;
        state.write_last(insert(2)).await.unwrap();
        work.read(Row::RunBatches) - before
    });

    assert_eq!(batches, 1);
}

/// What interrupts a real Run-state write group between members (#4884).
#[derive(Clone, Copy, Debug)]
enum GroupInterruption {
    DiskFull,
    IoFailure,
    Corruption,
    OnConflictRollback,
    ExplicitRollback,
}

impl GroupInterruption {
    fn is_storage(self) -> bool {
        matches!(self, Self::DiskFull | Self::IoFailure | Self::Corruption)
    }

    fn run(self, connection: &rusqlite::Connection) -> rusqlite::Result<()> {
        insert(2)(connection)?;
        match self {
            Self::DiskFull => Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
                Some("database or disk is full".to_owned()),
            )),
            Self::IoFailure => Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
                Some("disk I/O error".to_owned()),
            )),
            Self::Corruption => Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                Some("database disk image is malformed".to_owned()),
            )),
            Self::OnConflictRollback => {
                connection.execute(
                    "CREATE TABLE IF NOT EXISTS unique_items (value INTEGER NOT NULL UNIQUE) STRICT",
                    [],
                )?;
                connection.execute("INSERT INTO unique_items (value) VALUES (1)", [])?;
                connection
                    .execute(
                        "INSERT OR ROLLBACK INTO unique_items (value) VALUES (1)",
                        [],
                    )
                    .map(drop)
            }
            Self::ExplicitRollback => connection.execute("ROLLBACK", []).map(drop),
        }
    }
}

/// Interrupting a real batched group between members (with disk exhaustion,
/// an I/O failure, corruption, or premature transaction termination) stops
/// executing the group, rolls back where possible, preserves the cause,
/// reports failure to every member (including earlier riding writes in the
/// same group), runs no tail write, and leaves an independent reader seeing
/// none of the group (#4884).
///
/// Covers: `row:RT-03`, `story:3-25`
#[rstest::rstest]
#[case::disk_full(GroupInterruption::DiskFull)]
#[case::io_failure(GroupInterruption::IoFailure)]
#[case::corruption(GroupInterruption::Corruption)]
#[case::on_conflict_rollback(GroupInterruption::OnConflictRollback)]
#[case::explicit_rollback(GroupInterruption::ExplicitRollback)]
fn a_batched_group_interrupted_between_members_fails_every_member_and_runs_no_tail(
    #[case] interruption: GroupInterruption,
) {
    let env = TestEnv::new();
    let path = env.folder().join("run.sqlite");
    let tail_ran = Arc::new(AtomicBool::new(false));
    let tail_flag = Arc::clone(&tail_ran);

    let (answers, failure_signal) = with_writer_options(
        &env,
        &options(batching(
            BatchThreshold::Never,
            BatchThreshold::Never,
            BatchThreshold::Never,
        )),
        async |state| {
            state.write(insert(0)).await.unwrap();
            let first = state
                .reserve()
                .await
                .unwrap()
                .write_with(Syncing::Attempt { ended: 1, bytes: 0 }, insert(1));
            let second = state
                .reserve()
                .await
                .unwrap()
                .write_with(Syncing::Attempt { ended: 1, bytes: 0 }, move |connection| {
                    interruption.run(connection)
                });
            let third = state.reserve().await.unwrap().write_with(
                Syncing::Attempt { ended: 1, bytes: 0 },
                move |connection| {
                    tail_flag.store(true, Ordering::SeqCst);
                    insert(3)(connection)
                },
            );
            let answers = tokio::join!(first, second, third);
            let failure_signal = state.storage_failures().borrow().clone();
            (answers, failure_signal)
        },
    );

    let reader = open_reader(&path, None).unwrap();
    let visible = items(&reader).unwrap();
    let integrity: String = reader
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();

    assert!(
        !tail_ran.load(Ordering::SeqCst),
        "tail write must never execute after group interruption ({interruption:?})"
    );
    let results = [&answers.0, &answers.1, &answers.2];
    for (index, result) in results.iter().enumerate() {
        assert!(
            result.is_err(),
            "member {index} must receive failure, never a commit acknowledgement: {answers:?}"
        );
    }
    if interruption.is_storage() {
        for result in results {
            assert!(
                matches!(result, Err(RunStateError::Storage { message, .. }) if !message.is_empty()),
                "storage interruption must preserve Storage cause for every member: {answers:?}"
            );
        }
        assert!(
            failure_signal.is_some(),
            "storage_failures must report the storage cause"
        );
    } else {
        for result in results {
            assert!(
                matches!(result, Err(RunStateError::Sqlite { message, .. }) if !message.is_empty()),
                "premature transaction termination must preserve Sqlite cause for every member: {answers:?}"
            );
        }
        assert_eq!(failure_signal, None);
    }
    assert_eq!(
        (visible, integrity.as_str()),
        (vec![0], "ok"),
        "independent reader must see only pre-existing committed rows"
    );
}

/// When a batched group mixes a riding write with a barrier and the group's
/// commit meets disk exhaustion, neither the riding write nor the barrier
/// receives a commit acknowledgement (#4884).
///
/// Covers: `row:RT-03`, `story:3-25`
#[test]
fn a_batched_group_whose_commit_fails_acknowledges_no_member() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("batch-commit-full"), env.seed()).unwrap();
    let options = RunStateOptions {
        vfs: Some(vfs.name().to_owned()),
        ..options(Durability::BATCH)
    };
    let path = env.folder().join("run.sqlite");

    let (answers, reported) = with_writer_options(&env, &options, async |state| {
        state.write(insert(0)).await.unwrap();
        vfs.fail_at(vfs.operations(), IoFault::Full);
        let riding = state
            .reserve()
            .await
            .unwrap()
            .write_with(Syncing::Attempt { ended: 1, bytes: 0 }, insert(1));
        let barrier = state.reserve().await.unwrap().write(insert(2));
        let answers = tokio::join!(riding, barrier);
        (answers, state.storage_failures().borrow().is_some())
    });
    vfs.free_space();

    let reader = open_reader(&path, Some(vfs.name())).unwrap();
    let visible = items(&reader).unwrap();
    assert_eq!(
        (
            matches!(answers.0, Err(RunStateError::Storage { .. })),
            matches!(answers.1, Err(RunStateError::Storage { .. })),
            reported,
            visible,
        ),
        (true, true, true, vec![0]),
        "{answers:?}"
    );
}

/// A recoverable single-write error rolls back its own savepoint without
/// failing sibling writes in the group or counting towards batch thresholds,
/// while a successful control group commits every member with zero extra
/// transactions or syncs (#4884).
///
/// Covers: `story:3-25`
#[rstest::rstest]
#[case::full(Durability::FULL, 3, 1)]
#[case::batch(batching(at(3), BatchThreshold::Never, BatchThreshold::Never), 1, 1)]
fn a_recoverable_single_write_error_rolls_back_alone_against_a_successful_group(
    #[case] durability: Durability,
    #[case] expected_control_transactions: u64,
    #[case] expected_control_syncs: u64,
) {
    let env = TestEnv::new();
    let vfs = CountingVfs::register();
    let opts = RunStateOptions {
        vfs: Some(vfs.name().to_owned()),
        ..options(durability)
    };
    let work = opts.work.clone();

    let (control_counts, recoverable_answers, visible_after_recoverable, sealed_early) =
        with_writer_options(&env, &opts, async |state| {
            state.write(run_row).await.unwrap();

            // Control: successful 3-member group (at `batch`, 3 ended pages hit threshold -> 1 tx, 1 sync).
            let tx_before = work.read(Row::RunTransactions);
            let syncs_before = vfs.syncs();
            let c1 = state
                .reserve()
                .await
                .unwrap()
                .write_with(Syncing::Attempt { ended: 1, bytes: 0 }, insert(10));
            let c2 = state
                .reserve()
                .await
                .unwrap()
                .write_with(Syncing::Attempt { ended: 1, bytes: 0 }, insert(11));
            let c3 = state
                .reserve()
                .await
                .unwrap()
                .write_with(Syncing::Attempt { ended: 1, bytes: 0 }, insert(12));
            let (r1, r2, r3) = tokio::join!(c1, c2, c3);
            r1.unwrap();
            r2.unwrap();
            r3.unwrap();
            let control_counts = (
                work.read(Row::RunTransactions) - tx_before,
                vfs.syncs() - syncs_before,
            );

            // Recoverable single-write failure between two valid writes:
            // at `batch` (threshold 3 pages), only 2 succeed so the batch stays open.
            let commits_before = *state.commits().borrow();
            let m1 = state
                .reserve()
                .await
                .unwrap()
                .write_with(Syncing::Attempt { ended: 1, bytes: 0 }, insert(20));
            let m2 = state.reserve().await.unwrap().write_with(
                Syncing::Attempt { ended: 1, bytes: 0 },
                |connection| {
                    insert(21)(connection)?;
                    Err::<(), _>(rusqlite::Error::InvalidQuery)
                },
            );
            let m3 = state
                .reserve()
                .await
                .unwrap()
                .write_with(Syncing::Attempt { ended: 1, bytes: 0 }, insert(22));
            let recoverable_answers = tokio::join!(m1, m2, m3);
            let sealed_early =
                !durability.per_attempt && *state.commits().borrow() > commits_before;
            state.seal().await.unwrap();
            let visible = state.read(items).await.unwrap();
            (control_counts, recoverable_answers, visible, sealed_early)
        });

    assert_eq!(
        control_counts,
        (expected_control_transactions, expected_control_syncs)
    );
    assert!(recoverable_answers.0.is_ok(), "{recoverable_answers:?}");
    assert!(
        matches!(recoverable_answers.1, Err(RunStateError::Sqlite { .. })),
        "{recoverable_answers:?}"
    );
    assert!(recoverable_answers.2.is_ok(), "{recoverable_answers:?}");
    assert!(
        !sealed_early,
        "a rolled-back write must not count towards the batch page threshold"
    );
    assert_eq!(visible_after_recoverable, vec![10, 11, 12, 20, 22]);
}

/// Dynamic row bytes reported by [`RunState::write_counting`] accumulate toward
/// `run_state.batch.bytes`, exclude rolled-back savepoints and zero-byte writes,
/// and allow a concurrent group to overshoot the threshold and seal once
/// (spec #4746, #4780).
///
/// Covers: `setting:run_state.batch.bytes`, `story:3-25`
#[test]
fn counted_writes_seal_at_byte_threshold_exclude_rollback_and_allow_concurrent_group_overshoot() {
    let env = TestEnv::new();
    let durability = batching(BatchThreshold::Never, BatchThreshold::Never, at(100));
    let options = options(durability);
    let work = options.work.clone();

    let (
        after_zero,
        after_rollback,
        after_first_partial,
        visible_after_overshoot,
        overshoot_txs,
        open_after_seal,
    ) = with_writer_options(&env, &options, async |state| {
        let attempt = Syncing::Attempt { ended: 1, bytes: 0 };

        // 1. Zero-byte write does not trigger the byte threshold.
        state
            .write_counting(attempt, |conn| insert(1)(conn).map(|()| ((), 0)))
            .await
            .unwrap();
        let after_zero = state.read(items).await.unwrap();

        // 2. Recoverable savepoint rollback contributes 0 bytes even if a large
        //    write fails inside its savepoint.
        let rolled_back = state
            .write_counting(attempt, |conn| {
                insert(2)(conn)?;
                Err::<((), u64), _>(rusqlite::Error::InvalidQuery)
            })
            .await;
        assert!(matches!(rolled_back, Err(RunStateError::Sqlite { .. })));
        let after_rollback = state.read(items).await.unwrap();

        // 3. Partial write (40 bytes < 100) stays open and records telemetry.
        state
            .write_counting(attempt, |conn| insert(3)(conn).map(|()| ((), 40)))
            .await
            .unwrap();
        assert!(state.has_open_batch());
        assert_eq!(state.open_batch_bytes(), 40);
        let after_first_partial = state.read(items).await.unwrap();

        // 4. Concurrent group overshoot: two writes of 45 bytes each (total
        //    40 + 45 + 45 = 130 > 100) execute atomically and seal once in 1 tx.
        let before_commits = *state.commits().borrow();
        let before_txs = work.read(Row::RunTransactions);
        let w1 = state
            .reserve()
            .await
            .unwrap()
            .write_counting(attempt, |conn| insert(4)(conn).map(|()| ((), 45)));
        let w2 = state
            .reserve()
            .await
            .unwrap()
            .write_counting(attempt, |conn| insert(5)(conn).map(|()| ((), 45)));
        let (r1, r2) = tokio::join!(w1, w2);
        r1.unwrap();
        r2.unwrap();
        committed_after(state, before_commits).await;
        let overshoot_txs = work.read(Row::RunTransactions) - before_txs;
        let visible_after_overshoot = state.read(items).await.unwrap();
        let open_after_seal = (state.has_open_batch(), state.open_batch_bytes());

        (
            after_zero,
            after_rollback,
            after_first_partial,
            visible_after_overshoot,
            overshoot_txs,
            open_after_seal,
        )
    });

    assert_eq!(after_zero, Vec::<i64>::new());
    assert_eq!(after_rollback, Vec::<i64>::new());
    assert_eq!(after_first_partial, Vec::<i64>::new());
    assert_eq!(visible_after_overshoot, vec![1, 3, 4, 5]);
    assert_eq!(overshoot_txs, 1);
    assert_eq!(open_after_seal, (false, 0));
}

fn seal_delta(before: BatchSealCounts, after: BatchSealCounts) -> BatchSealCounts {
    BatchSealCounts {
        planned: after.planned - before.planned,
        one_off: after.one_off - before.one_off,
        early: after.early - before.early,
    }
}

/// Three independent real byte seals classify as planned (zero early seals on
/// `F2.batches`) and reconcile 1:1 with commits and transactions
/// (spec #4746, #4781).
///
/// Covers: `setting:run_state.batch.bytes`, `story:3-25`
#[test]
fn three_independent_byte_seals_count_planned_with_zero_early_seals() {
    let env = TestEnv::new();
    let durability = batching(BatchThreshold::Never, BatchThreshold::Never, at(100));
    let opts = options(durability);
    let work = opts.work.clone();

    let (commits_delta, txs, seals) = with_writer_options(&env, &opts, async |state| {
        let commits_start = *state.commits().borrow();
        let tx_before = work.read(Row::RunTransactions);
        let seals_before = work.batch_seals();
        for batch_idx in 0..3_i64 {
            let commits_before = *state.commits().borrow();
            state
                .write_counting(Syncing::Attempt { ended: 1, bytes: 0 }, move |conn| {
                    insert(batch_idx * 10 + 1)(conn).map(|()| ((), 60))
                })
                .await
                .unwrap();
            state
                .write_counting(Syncing::Attempt { ended: 1, bytes: 0 }, move |conn| {
                    insert(batch_idx * 10 + 2)(conn).map(|()| ((), 60))
                })
                .await
                .unwrap();
            committed_after(state, commits_before).await;
        }
        (
            *state.commits().borrow() - commits_start,
            work.read(Row::RunTransactions) - tx_before,
            seal_delta(seals_before, work.batch_seals()),
        )
    });

    assert_eq!(commits_delta, 3);
    assert_eq!(txs, 3);
    assert_eq!(
        seals,
        BatchSealCounts {
            planned: 3,
            one_off: 0,
            early: 0,
        },
        "three real byte seals must count as 3 planned, 0 one-off, 0 early"
    );
    assert_eq!(seals.total(), commits_delta);
}

/// Simultaneous planned thresholds (`pages` + `bytes`) combined with a one-off
/// call in one group count once as a single `Planned` seal (spec #4746, #4781).
///
/// Covers: `setting:run_state.batch.bytes`, `setting:run_state.batch.pages`,
/// `setting:run_state.batch.interval`, `story:3-25`
#[test]
fn simultaneous_planned_triggers_and_one_off_call_count_once() {
    let sim_env = TestEnv::new();
    let sim_opts = options(batching(at(2), at(250), at(100)));
    let sim_work = sim_opts.work.clone();
    let (sim_commits, sim_txs, sim_seals) =
        with_writer_options(&sim_env, &sim_opts, async |state| {
            let commits_start = *state.commits().borrow();
            let tx_before = sim_work.read(Row::RunTransactions);
            let seals_before = sim_work.batch_seals();
            state
                .write_counting(Syncing::Attempt { ended: 1, bytes: 0 }, |conn| {
                    insert(1)(conn).map(|()| ((), 50))
                })
                .await
                .unwrap();
            let w1 = state
                .reserve()
                .await
                .unwrap()
                .write_counting(Syncing::Attempt { ended: 1, bytes: 0 }, |conn| {
                    insert(2)(conn).map(|()| ((), 70))
                });
            let w2 = state.reserve().await.unwrap().write_one_off(insert(3));
            let (r1, r2) = tokio::join!(w1, w2);
            r1.unwrap();
            r2.unwrap();
            committed_after(state, commits_start).await;
            (
                *state.commits().borrow() - commits_start,
                sim_work.read(Row::RunTransactions) - tx_before,
                seal_delta(seals_before, sim_work.batch_seals()),
            )
        });

    assert_eq!(sim_commits, 1);
    assert_eq!(sim_txs, 1);
    assert_eq!(
        sim_seals,
        BatchSealCounts {
            planned: 1,
            one_off: 0,
            early: 0,
        },
        "simultaneous planned thresholds and one-off call must count once"
    );
}

/// Shared one-off calls (`write_one_off`) count once as `one_off` without
/// incrementing `F2.batches`, repeated empty drains commit nothing, a one-off
/// call never hides an unrelated early barrier, and a third genuinely early
/// seal exceeds the bound of two (spec #4746, #4781).
///
/// Covers: `story:3-25`
#[test]
fn one_off_calls_count_separately_without_hiding_early_seals_and_empty_drains_commit_nothing() {
    let env = TestEnv::new();
    let opts = options(batching(
        BatchThreshold::Never,
        BatchThreshold::Never,
        at(1_000),
    ));
    let work = opts.work.clone();

    let (shared_one_off, empty_drain_txs, empty_drain_seals, mixed_early, third_early_total) =
        with_writer_options(&env, &opts, async |state| {
            let before = work.batch_seals();
            let tx_before = work.read(Row::RunTransactions);
            let a = state.reserve().await.unwrap().write_one_off(insert(1));
            let b = state.reserve().await.unwrap().write_one_off(insert(2));
            let (ra, rb) = tokio::join!(a, b);
            ra.unwrap();
            rb.unwrap();
            let shared_one_off = (
                work.read(Row::RunTransactions) - tx_before,
                seal_delta(before, work.batch_seals()),
            );

            let tx_before_drain = work.read(Row::RunTransactions);
            let seals_before_drain = work.batch_seals();
            state.seal().await.unwrap();
            state.seal().await.unwrap();
            let empty_drain_txs = work.read(Row::RunTransactions) - tx_before_drain;
            let empty_drain_seals = seal_delta(seals_before_drain, work.batch_seals());

            let before_mixed = work.batch_seals();
            let one_off = state.reserve().await.unwrap().write_one_off(insert(3));
            let premature = state.reserve().await.unwrap().write(insert(4));
            let (ro, rp) = tokio::join!(one_off, premature);
            ro.unwrap();
            rp.unwrap();
            let mixed_early = seal_delta(before_mixed, work.batch_seals());

            state.write(insert(5)).await.unwrap();
            ended(state, 6).await;
            state.seal().await.unwrap();
            (
                shared_one_off,
                empty_drain_txs,
                empty_drain_seals,
                mixed_early,
                work.read(Row::RunBatches),
            )
        });

    assert_eq!(
        shared_one_off,
        (
            1,
            BatchSealCounts {
                planned: 0,
                one_off: 1,
                early: 0,
            }
        )
    );
    assert_eq!(empty_drain_txs, 0);
    assert_eq!(empty_drain_seals, BatchSealCounts::default());
    assert_eq!(
        mixed_early,
        BatchSealCounts {
            planned: 0,
            one_off: 0,
            early: 1,
        }
    );
    assert_eq!(
        third_early_total, 3,
        "a third genuinely early seal must exceed the bound of two"
    );
}

/// Default `batch` uses effective sync `each` (syncing every planned batch),
/// while `run_state.batch.sync = interval` defers fsync until the configured
/// `commit_interval` elapses and performs zero commits on subsequent idle
/// ticks with no new work (spec #4746, #4781).
///
/// Covers: `setting:run_state.durability`, `setting:run_state.batch.sync`,
/// `setting:run_state.commit_interval`
#[test]
fn default_batch_syncs_each_and_configured_interval_syncs_on_commit_interval() {
    assert_eq!(Durability::BATCH.sync, BatchSync::Each);
    let each_env = TestEnv::new();
    let each_vfs = CountingVfs::register();
    let each_opts = RunStateOptions {
        vfs: Some(each_vfs.name().to_owned()),
        ..options(batching(
            at(2),
            BatchThreshold::Never,
            BatchThreshold::Never,
        ))
    };
    let each_syncs = with_writer_options(&each_env, &each_opts, async |state| {
        state.write(run_row).await.unwrap();
        let syncs_before = each_vfs.syncs();
        let commits_before = *state.commits().borrow();
        ended(state, 1).await;
        ended(state, 2).await;
        committed_after(state, commits_before).await;
        each_vfs.syncs() - syncs_before
    });
    assert_eq!(each_syncs, 1);

    let interval_env = TestEnv::new();
    let interval_vfs = CountingVfs::register();
    let sync_interval = Duration::from_millis(250);
    let interval_opts = RunStateOptions {
        vfs: Some(interval_vfs.name().to_owned()),
        ..options(Durability {
            sync: BatchSync::Interval(sync_interval),
            ..batching(at(2), BatchThreshold::Never, BatchThreshold::Never)
        })
    };
    let interval_work = interval_opts.work.clone();
    let (unsynced_batch_syncs, synced_after_interval, idle_extra_txs, early_during_interval) =
        with_writer_options(&interval_env, &interval_opts, async |state| {
            state.write(run_row).await.unwrap();
            let early_before = interval_work.read(Row::RunBatches);
            let syncs_before_batch = interval_vfs.syncs();
            let commits_before = *state.commits().borrow();
            ended(state, 1).await;
            ended(state, 2).await;
            committed_after(state, commits_before).await;
            let unsynced_batch_syncs = interval_vfs.syncs() - syncs_before_batch;

            let syncs_before_wait = interval_vfs.syncs();
            tokio::time::sleep(sync_interval + Duration::from_millis(150)).await;
            let synced_after_interval = interval_vfs.syncs() - syncs_before_wait;

            let tx_before_idle = interval_work.read(Row::RunTransactions);
            tokio::time::sleep(sync_interval + Duration::from_millis(150)).await;
            (
                unsynced_batch_syncs,
                synced_after_interval,
                interval_work.read(Row::RunTransactions) - tx_before_idle,
                interval_work.read(Row::RunBatches) - early_before,
            )
        });

    assert_eq!(unsynced_batch_syncs, 0);
    assert_eq!(synced_after_interval, 1);
    assert_eq!(idle_extra_txs, 0);
    assert_eq!(early_during_interval, 0);
}

/// A `seal()` coalesced into the same writer group as a failing write or
/// failing batch commit receives the storage error, never `Ok(())` (#4884).
///
/// Covers: `row:RT-03`, `story:3-25`
#[rstest::rstest]
#[case::batched_group_interrupted(Durability::BATCH, false)]
#[case::batched_commit_full(Durability::BATCH, true)]
#[case::per_attempt_commit_full(Durability::FULL, true)]
fn a_seal_coalesced_with_a_failing_group_receives_the_failure(
    #[case] durability: Durability,
    #[case] fail_commit: bool,
) {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(
        &env.unique_name(&format!("coalesced-seal-{fail_commit}")),
        env.seed(),
    )
    .unwrap();
    let opts = RunStateOptions {
        vfs: Some(vfs.name().to_owned()),
        ..options(durability)
    };
    let path = env.folder().join("run.sqlite");

    let (write_result, seal_result) = with_writer_options(&env, &opts, async |state| {
        state.write(insert(0)).await.unwrap();
        if fail_commit {
            vfs.fail_at(vfs.operations(), IoFault::Full);
        }
        if fail_commit {
            let write = state.reserve().await.unwrap().write(insert(1));
            let seal = state.seal();
            tokio::join!(write, seal)
        } else {
            let write = state
                .reserve()
                .await
                .unwrap()
                .write_with(Syncing::Attempt { ended: 1, bytes: 0 }, |connection| {
                    GroupInterruption::DiskFull.run(connection)
                });
            let seal = state.seal();
            tokio::join!(write, seal)
        }
    });
    vfs.free_space();

    let reader = open_reader(&path, Some(vfs.name())).unwrap();
    assert_eq!(items(&reader).unwrap(), vec![0]);
    assert!(
        matches!(write_result, Err(RunStateError::Storage { .. })),
        "write must fail with Storage: {write_result:?}"
    );
    assert!(
        matches!(seal_result, Err(RunStateError::Storage { .. })),
        "coalesced seal must fail with Storage, never Ok(()): {seal_result:?}"
    );
}
