//! Cross-engine row-store Sink parity suite across SQLite, DuckDB,
//! PostgreSQL, MySQL/MariaDB, and MongoDB (replica-set `Fenced` and
//! standalone `RecordFenced`): canonical 11-column / 3-metadata-table SQL
//! alignment, delivery-ID idempotency, uniform keyed-mode enforcement, scoped
//! `history` takeover reopening (including open-tombstone semantics),
//! concurrent multi-Run `replace` staging isolation plus superseded `finish`,
//! read-only ad-hoc `probe`, and 0-Record Run-scoped `probe` fencing
//! (ADRs 0026 and 0129; spec #5153).

use std::sync::Arc;

use goodfetch_protocol::foxhound::sink::{SchemaContract, SinkSchema, WriteMode};
use goodfetch_sink::{
    Batch, Delivered, DeliveryId, Driver, DuckDbSink, FailureKind, GuaranteeClass, Primitives,
    ProbeOutcome, RunCopy, SqliteSink, Status, Written,
};
use rusqlite::Connection;
use serde_json::json;

use crate::run_files::{commit_at, run_file};

const TARGET: &str = "items";
const SINK: &str = "warehouse";

pub(crate) const T1: &str = "2026-01-01T00:00:00Z";
pub(crate) const T2: &str = "2026-01-02T00:00:00Z";
pub(crate) const T3: &str = "2026-01-03T00:00:00Z";
pub(crate) const T4: &str = "2026-01-04T00:00:00Z";
pub(crate) const T5: &str = "2026-01-05T00:00:00Z";

pub(crate) const CANONICAL_SYSTEM_COLUMNS: [&str; 11] = [
    "_goodfetch_delivery_id",
    "_goodfetch_dataset",
    "_goodfetch_record_number",
    "_goodfetch_run_id",
    "_goodfetch_run_epoch",
    "_goodfetch_committed_at",
    "_goodfetch_meta",
    "_goodfetch_key",
    "_goodfetch_deleted",
    "_goodfetch_valid_from",
    "_goodfetch_valid_to",
];

pub(crate) const CANONICAL_DELIVERIES_COLS: [&str; 3] = ["target", "run_id", "run_epoch"];
pub(crate) const CANONICAL_DELIVERY_LOG_COLS: [&str; 6] = [
    "target",
    "delivery_id",
    "run_id",
    "run_epoch",
    "dataset",
    "record_number",
];
pub(crate) const CANONICAL_SWAPS_COLS: [&str; 3] = ["target", "run_id", "run_epoch"];

pub(crate) fn copy(run_id: &str, run_epoch: u64) -> RunCopy {
    RunCopy {
        run_id: run_id.to_owned(),
        run_epoch,
    }
}

/// One history row read back from any row-store engine for cross-engine parity
/// comparison.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HistoryRow {
    pub(crate) sku: String,
    pub(crate) v: i64,
    pub(crate) deleted: bool,
    pub(crate) valid_to: Option<String>,
}

/// Engine adapter enabling identical [`Driver`] parity scenarios to run across
/// SQLite, DuckDB, PostgreSQL, MySQL/MariaDB, and MongoDB (both replica-set
/// `Fenced` and standalone `RecordFenced`).
pub(crate) trait RowStoreParityBackend {
    type Sink: Primitives + 'static;

    /// Guarantee class this backend must report on `Driver::probe()`.
    fn expected_class(&self) -> GuaranteeClass;

    /// Whether two Sink handles against the same destination file/server may be
    /// open concurrently (false only for embedded single-writer DuckDB files).
    fn allows_concurrent_handles(&self) -> bool {
        true
    }

    /// Opens a fresh Sink targeting `target` in `mode` (with optional `key`
    /// metadata for sink processes).
    fn open_sink(&self, target: &str, mode: WriteMode, key: Option<Vec<String>>) -> Self::Sink;

    /// Seeds an untouched closed-only history row directly in `target` to prove
    /// takeover never scans unrelated keys across the table.
    #[expect(
        clippy::too_many_arguments,
        reason = "parity seed helper carries row identity, version value, and closed validity bounds"
    )]
    fn seed_closed_only_history_row(
        &self,
        target: &str,
        delivery_id: &str,
        run_id: &str,
        sku: &str,
        v: i64,
        valid_from: &str,
        valid_to: &str,
    );

    /// Closes the open version of `("products", sku)` at `at` and inserts an
    /// open SCD Type 2 tombstone (`_goodfetch_deleted = true`,
    /// `_goodfetch_valid_to = null`).
    #[expect(
        clippy::too_many_arguments,
        reason = "parity tombstone seed helper carries delivery identity, epoch, record number, value, and timestamp"
    )]
    fn seed_open_tombstone_history_row(
        &self,
        target: &str,
        delivery_id: &str,
        run_id: &str,
        run_epoch: u64,
        record_number: u64,
        sku: &str,
        v: i64,
        at: &str,
    );

    /// Reads all history rows in `target` ordered by `(sku, v)`.
    fn read_history_rows(&self, target: &str) -> Vec<HistoryRow>;

    /// Reads all `(sku, owner)` rows in `target` ordered by `sku`.
    fn read_replace_rows(&self, target: &str) -> Vec<(String, String)>;

    /// Counts entries in `_goodfetch_deliveries` where `run_id = ''` (returning
    /// `0` if `_goodfetch_deliveries` has not been created yet).
    fn count_empty_run_deliveries(&self, target: &str) -> u64;
}

/// Verifies a built-in SQL engine's canonical 11 system columns (in exact
/// order) and 3 metadata tables (`_goodfetch_deliveries`,
/// `_goodfetch_delivery_log`, `_goodfetch_swaps`).
pub(crate) fn assert_canonical_sql_schema(
    engine: &str,
    target_cols: &[String],
    deliveries_cols: &[String],
    delivery_log_cols: &[String],
    swaps_cols: &[String],
) {
    let system_cols: Vec<&str> = target_cols
        .iter()
        .take(CANONICAL_SYSTEM_COLUMNS.len())
        .map(String::as_str)
        .collect();
    assert_eq!(
        system_cols, CANONICAL_SYSTEM_COLUMNS,
        "{engine}: target table must carry canonical 11 system columns in exact order"
    );
    assert_eq!(
        deliveries_cols
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        CANONICAL_DELIVERIES_COLS,
        "{engine}: _goodfetch_deliveries schema mismatch"
    );
    assert_eq!(
        delivery_log_cols
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        CANONICAL_DELIVERY_LOG_COLS,
        "{engine}: _goodfetch_delivery_log schema mismatch"
    );
    assert_eq!(
        swaps_cols.iter().map(String::as_str).collect::<Vec<_>>(),
        CANONICAL_SWAPS_COLS,
        "{engine}: _goodfetch_swaps schema mismatch"
    );
}

/// Shared Scenario 1: Scoped `WriteMode::History` takeover reopening:
/// - reopens prior Run's latest version for keys deleted from stale epoch;
/// - does NOT reopen earlier closed versions of the same key;
/// - does NOT touch untouched keys (including a closed-only key);
/// - does NOT reopen an earlier version when another Run already holds an open
///   version (live OR open tombstone `_goodfetch_deleted = true, _goodfetch_valid_to = null`);
/// - cleanly reverts a stale epoch's open tombstone so the prior live version
///   reopens;
/// - chains a subsequent epoch-2 write onto the reopened version cleanly;
/// - fences out zombie epoch 1 on both `Driver::probe` and `Driver::deliver`.
pub(crate) fn run_history_takeover_parity<B: RowStoreParityBackend>(backend: &B, target: &str) {
    let key = Some(vec!["sku".to_owned()]);
    let expected_class = backend.expected_class();

    // 1. Seed prior Run `run-0` with two versions of `k1` (v1 closed, v2 open),
    //    plus open versions of `k_tomb_reverted`, `k_other_tomb`, `k_concurrent`,
    //    and `k_untouched`.
    let r0 = run_file(&[]);
    commit_at(&r0, "products", 1, &[json!({ "sku": "k1", "v": 1 })], T1);
    commit_at(&r0, "products", 2, &[json!({ "sku": "k1", "v": 2 })], T2);
    commit_at(
        &r0,
        "products",
        3,
        &[json!({ "sku": "k_tomb_reverted", "v": 10 })],
        T1,
    );
    commit_at(
        &r0,
        "products",
        4,
        &[json!({ "sku": "k_other_tomb", "v": 20 })],
        T1,
    );
    commit_at(
        &r0,
        "products",
        5,
        &[json!({ "sku": "k_concurrent", "v": 30 })],
        T1,
    );
    commit_at(
        &r0,
        "products",
        6,
        &[json!({ "sku": "k_untouched", "v": 40 })],
        T1,
    );
    {
        let mut d0 = Driver::new(
            SINK,
            backend.open_sink(target, WriteMode::History, key.clone()),
            copy("run-0", 1),
            vec!["products".to_owned()],
        )
        .keyed(key.clone());
        assert_eq!(d0.deliver(&r0).unwrap(), Status::Complete);
    }

    // 2. Seed an untouched closed-only key directly to prove takeover never
    //    scans unrelated keys across the table.
    backend.seed_closed_only_history_row(
        target,
        "run-x/warehouse/products/1",
        "run-x",
        "k_closed_only",
        99,
        T1,
        T2,
    );

    // 3. Stale copy `run-1` epoch 1 writes:
    //    - two stale versions of `k1` (v3, v4) closing run-0's v2;
    //    - one version of `k_other_tomb` (v21) closing run-0's v20;
    //    - one version of `k_concurrent` (v31) closing run-0's v30;
    //    - one brand-new key `k_only_stale` (v50).
    let r1_e1 = run_file(&[]);
    commit_at(&r1_e1, "products", 1, &[json!({ "sku": "k1", "v": 3 })], T3);
    commit_at(&r1_e1, "products", 2, &[json!({ "sku": "k1", "v": 4 })], T4);
    commit_at(
        &r1_e1,
        "products",
        3,
        &[json!({ "sku": "k_other_tomb", "v": 21 })],
        T3,
    );
    commit_at(
        &r1_e1,
        "products",
        4,
        &[json!({ "sku": "k_concurrent", "v": 31 })],
        T3,
    );
    commit_at(
        &r1_e1,
        "products",
        5,
        &[json!({ "sku": "k_only_stale", "v": 50 })],
        T3,
    );
    {
        let mut d1_e1 = Driver::new(
            SINK,
            backend.open_sink(target, WriteMode::History, key.clone()),
            copy("run-1", 1),
            vec!["products".to_owned()],
        )
        .keyed(key.clone());
        assert_eq!(d1_e1.deliver(&r1_e1).unwrap(), Status::Complete);
    }

    // 4. Seed two SCD Type 2 open tombstones:
    //    - stale `run-1` epoch 1 soft-deleted `k_tomb_reverted` at T3;
    //    - concurrent `run-2` epoch 1 soft-deleted `k_other_tomb` at T4.
    backend.seed_open_tombstone_history_row(
        target,
        "run-1/warehouse/products/6",
        "run-1",
        1,
        6,
        "k_tomb_reverted",
        10,
        T3,
    );
    backend.seed_open_tombstone_history_row(
        target,
        "run-2/warehouse/products/1",
        "run-2",
        1,
        1,
        "k_other_tomb",
        21,
        T4,
    );

    // 5. Concurrent Run `run-2` rewrites `k_concurrent` (v32, open).
    let r2 = run_file(&[]);
    commit_at(
        &r2,
        "products",
        2,
        &[json!({ "sku": "k_concurrent", "v": 32 })],
        T4,
    );
    {
        let mut d2 = Driver::new(
            SINK,
            backend.open_sink(target, WriteMode::History, key.clone()),
            copy("run-2", 1),
            vec!["products".to_owned()],
        )
        .keyed(key.clone());
        assert_eq!(d2.deliver(&r2).unwrap(), Status::Complete);
    }

    // 6. `run-1` epoch 2 takes over via 0-Record Run-scoped `Driver::probe()`.
    let mut d1_e2 = Driver::new(
        SINK,
        backend.open_sink(target, WriteMode::History, key.clone()),
        copy("run-1", 2),
        vec!["products".to_owned()],
    )
    .keyed(key.clone());
    assert_eq!(d1_e2.probe().unwrap(), ProbeOutcome::Ready(expected_class));
    if !backend.allows_concurrent_handles() {
        drop(d1_e2);
    }

    // 7. Assert exact post-takeover state across every key.
    assert_eq!(
        backend.read_history_rows(target),
        vec![
            HistoryRow {
                sku: "k1".into(),
                v: 1,
                deleted: false,
                valid_to: Some(T2.into()),
            },
            HistoryRow {
                sku: "k1".into(),
                v: 2,
                deleted: false,
                valid_to: None,
            },
            HistoryRow {
                sku: "k_closed_only".into(),
                v: 99,
                deleted: false,
                valid_to: Some(T2.into()),
            },
            HistoryRow {
                sku: "k_concurrent".into(),
                v: 30,
                deleted: false,
                valid_to: Some(T3.into()),
            },
            HistoryRow {
                sku: "k_concurrent".into(),
                v: 32,
                deleted: false,
                valid_to: None,
            },
            HistoryRow {
                sku: "k_other_tomb".into(),
                v: 20,
                deleted: false,
                valid_to: Some(T3.into()),
            },
            HistoryRow {
                sku: "k_other_tomb".into(),
                v: 21,
                deleted: true,
                valid_to: None,
            },
            HistoryRow {
                sku: "k_tomb_reverted".into(),
                v: 10,
                deleted: false,
                valid_to: None,
            },
            HistoryRow {
                sku: "k_untouched".into(),
                v: 40,
                deleted: false,
                valid_to: None,
            },
        ]
    );

    // 8. Reopened version (`k1` v2) must chain cleanly when epoch 2 later writes `k1` v5.
    let r1_e2 = run_file(&[]);
    commit_at(&r1_e2, "products", 1, &[json!({ "sku": "k1", "v": 5 })], T5);
    {
        let mut d1_e2_write = Driver::new(
            SINK,
            backend.open_sink(target, WriteMode::History, key.clone()),
            copy("run-1", 2),
            vec!["products".to_owned()],
        )
        .keyed(key.clone());
        assert_eq!(d1_e2_write.deliver(&r1_e2).unwrap(), Status::Complete);
    }
    let k1_rows: Vec<HistoryRow> = backend
        .read_history_rows(target)
        .into_iter()
        .filter(|r| r.sku == "k1")
        .collect();
    assert_eq!(
        k1_rows,
        vec![
            HistoryRow {
                sku: "k1".into(),
                v: 1,
                deleted: false,
                valid_to: Some(T2.into()),
            },
            HistoryRow {
                sku: "k1".into(),
                v: 2,
                deleted: false,
                valid_to: Some(T5.into()),
            },
            HistoryRow {
                sku: "k1".into(),
                v: 5,
                deleted: false,
                valid_to: None,
            },
        ]
    );

    // 9. Stale epoch 1 probing or delivering gets cleanly superseded.
    let mut zombie = Driver::new(
        SINK,
        backend.open_sink(target, WriteMode::History, key.clone()),
        copy("run-1", 1),
        vec!["products".to_owned()],
    )
    .keyed(key);
    assert_eq!(
        zombie.probe().unwrap(),
        ProbeOutcome::Superseded { run_epoch: 2 }
    );
    assert_eq!(
        zombie.deliver(&r1_e1).unwrap(),
        Status::Superseded { run_epoch: 2 }
    );
}

/// Shared Scenario 2: Concurrent multi-Run `WriteMode::Replace` staging
/// isolation before `finish` plus superseded `finish`.
pub(crate) fn run_replace_isolation_and_superseded_finish_parity<B: RowStoreParityBackend>(
    backend: &B,
    target: &str,
) {
    let key = Some(vec!["sku".to_owned()]);

    let r_a = run_file(&[]);
    commit_at(
        &r_a,
        "products",
        1,
        &[
            json!({ "sku": "shared", "owner": "A1" }),
            json!({ "sku": "only-a", "owner": "A" }),
        ],
        T1,
    );
    let r_b = run_file(&[]);
    commit_at(
        &r_b,
        "products",
        1,
        &[
            json!({ "sku": "shared", "owner": "B1" }),
            json!({ "sku": "only-b", "owner": "B" }),
        ],
        T2,
    );
    let r_c_e1 = run_file(&[]);
    commit_at(
        &r_c_e1,
        "products",
        1,
        &[
            json!({ "sku": "shared", "owner": "C_STALE" }),
            json!({ "sku": "only-c-stale", "owner": "C1" }),
        ],
        T3,
    );
    let r_c_e2 = run_file(&[]);
    commit_at(
        &r_c_e2,
        "products",
        1,
        &[
            json!({ "sku": "shared", "owner": "C2" }),
            json!({ "sku": "only-c2", "owner": "C2" }),
        ],
        T4,
    );

    if backend.allows_concurrent_handles() {
        let mut drv_a = Driver::new(
            SINK,
            backend.open_sink(target, WriteMode::Replace, key.clone()),
            copy("run-a", 1),
            vec!["products".to_owned()],
        )
        .keyed(key.clone());
        let mut drv_b = Driver::new(
            SINK,
            backend.open_sink(target, WriteMode::Replace, key.clone()),
            copy("run-b", 1),
            vec!["products".to_owned()],
        )
        .keyed(key.clone());
        let mut drv_c_e1 = Driver::new(
            SINK,
            backend.open_sink(target, WriteMode::Replace, key.clone()),
            copy("run-c", 1),
            vec!["products".to_owned()],
        )
        .keyed(key.clone());

        // Every live Run calls `probe()` at Run startup before committing its
        // first Record (`Delivery::start` -> `probe_all`). Probing all three
        // before any writes verifies concurrent schema evolution does not fail
        // with duplicate-column errors.
        let expected_class = backend.expected_class();
        assert_eq!(drv_a.probe().unwrap(), ProbeOutcome::Ready(expected_class));
        assert_eq!(drv_b.probe().unwrap(), ProbeOutcome::Ready(expected_class));
        assert_eq!(
            drv_c_e1.probe().unwrap(),
            ProbeOutcome::Ready(expected_class)
        );

        // Stage all three Runs concurrently with overlapping `shared` key.
        assert_eq!(drv_a.deliver(&r_a).unwrap(), Status::Complete);
        assert_eq!(drv_b.deliver(&r_b).unwrap(), Status::Complete);
        assert_eq!(drv_c_e1.deliver(&r_c_e1).unwrap(), Status::Complete);

        // Finish Run A: must publish A's exact staged rows intact.
        assert_eq!(drv_a.finish(), Status::Complete);
        assert_eq!(drv_a.delivered_count(), 2);
        assert_eq!(
            backend.read_replace_rows(target),
            vec![
                ("only-a".into(), "A".into()),
                ("shared".into(), "A1".into()),
            ]
        );

        // Finish Run B: Run A's finish must not have touched Run B's staged rows.
        assert_eq!(drv_b.finish(), Status::Complete);
        assert_eq!(drv_b.delivered_count(), 2);
        assert_eq!(
            backend.read_replace_rows(target),
            vec![
                ("only-b".into(), "B".into()),
                ("shared".into(), "B1".into()),
            ]
        );

        // Run C epoch 2 takes over, stages, and finishes.
        let mut drv_c_e2 = Driver::new(
            SINK,
            backend.open_sink(target, WriteMode::Replace, key.clone()),
            copy("run-c", 2),
            vec!["products".to_owned()],
        )
        .keyed(key);
        assert_eq!(drv_c_e2.deliver(&r_c_e2).unwrap(), Status::Complete);
        assert_eq!(drv_c_e2.finish(), Status::Complete);
        assert_eq!(drv_c_e2.delivered_count(), 2);

        // Zombie Run C epoch 1 calling `finish()` must be superseded without touching target.
        assert_eq!(drv_c_e1.finish(), Status::Superseded { run_epoch: 2 });
        assert_eq!(drv_c_e1.delivered_count(), 0);
        assert_eq!(
            backend.read_replace_rows(target),
            vec![
                ("only-c2".into(), "C2".into()),
                ("shared".into(), "C2".into()),
            ]
        );
    } else {
        // Embedded single-writer handle mode (DuckDB): drop each Driver before
        // opening the next while still staging all three Runs before any finish.
        {
            let mut drv_a = Driver::new(
                SINK,
                backend.open_sink(target, WriteMode::Replace, key.clone()),
                copy("run-a", 1),
                vec!["products".to_owned()],
            )
            .keyed(key.clone());
            assert_eq!(drv_a.deliver(&r_a).unwrap(), Status::Complete);
        }
        {
            let mut drv_b = Driver::new(
                SINK,
                backend.open_sink(target, WriteMode::Replace, key.clone()),
                copy("run-b", 1),
                vec!["products".to_owned()],
            )
            .keyed(key.clone());
            assert_eq!(drv_b.deliver(&r_b).unwrap(), Status::Complete);
        }
        {
            let mut drv_c_e1 = Driver::new(
                SINK,
                backend.open_sink(target, WriteMode::Replace, key.clone()),
                copy("run-c", 1),
                vec!["products".to_owned()],
            )
            .keyed(key.clone());
            assert_eq!(drv_c_e1.deliver(&r_c_e1).unwrap(), Status::Complete);
        }
        {
            let mut fin_a = Driver::new(
                SINK,
                backend.open_sink(target, WriteMode::Replace, key.clone()),
                copy("run-a", 1),
                vec!["products".to_owned()],
            )
            .keyed(key.clone());
            assert_eq!(fin_a.finish(), Status::Complete);
            assert_eq!(fin_a.delivered_count(), 2);
        }
        assert_eq!(
            backend.read_replace_rows(target),
            vec![
                ("only-a".into(), "A".into()),
                ("shared".into(), "A1".into()),
            ]
        );
        {
            let mut fin_b = Driver::new(
                SINK,
                backend.open_sink(target, WriteMode::Replace, key.clone()),
                copy("run-b", 1),
                vec!["products".to_owned()],
            )
            .keyed(key.clone());
            assert_eq!(fin_b.finish(), Status::Complete);
            assert_eq!(fin_b.delivered_count(), 2);
        }
        assert_eq!(
            backend.read_replace_rows(target),
            vec![
                ("only-b".into(), "B".into()),
                ("shared".into(), "B1".into()),
            ]
        );
        {
            let mut drv_c_e2 = Driver::new(
                SINK,
                backend.open_sink(target, WriteMode::Replace, key.clone()),
                copy("run-c", 2),
                vec!["products".to_owned()],
            )
            .keyed(key.clone());
            assert_eq!(drv_c_e2.deliver(&r_c_e2).unwrap(), Status::Complete);
            assert_eq!(drv_c_e2.finish(), Status::Complete);
            assert_eq!(drv_c_e2.delivered_count(), 2);
        }
        {
            let mut fin_c_e1 = Driver::new(
                SINK,
                backend.open_sink(target, WriteMode::Replace, key.clone()),
                copy("run-c", 1),
                vec!["products".to_owned()],
            )
            .keyed(key);
            assert_eq!(fin_c_e1.finish(), Status::Superseded { run_epoch: 2 });
            assert_eq!(fin_c_e1.delivered_count(), 0);
        }
        assert_eq!(
            backend.read_replace_rows(target),
            vec![
                ("only-c2".into(), "C2".into()),
                ("shared".into(), "C2".into()),
            ]
        );
    }
}

/// Shared Scenario 3 & 4: Ad-hoc empty-Run `probe` stays strictly read-only
/// without mutating `_goodfetch_deliveries`, while a 0-Record Run-scoped
/// `probe` atomically fences out an older copy cleanly through `Driver::probe`
/// and `Driver::deliver`.
pub(crate) fn run_probe_fencing_and_readonly_adhoc_parity<B: RowStoreParityBackend>(
    backend: &B,
    target: &str,
) {
    let expected_class = backend.expected_class();

    // 1. Ad-hoc empty-Run probe BEFORE any delivery leaves `_goodfetch_deliveries` untouched.
    {
        let mut adhoc_initial = Driver::new(
            SINK,
            backend.open_sink(target, WriteMode::Append, None),
            copy("", 0),
            vec!["products".to_owned()],
        );
        assert_eq!(
            adhoc_initial.probe().unwrap(),
            ProbeOutcome::Ready(expected_class)
        );
    }
    assert_eq!(
        backend.count_empty_run_deliveries(target),
        0,
        "initial ad-hoc probe must not write _goodfetch_deliveries"
    );

    // 2. Deliver 1 Record under `run-1` epoch 1.
    let r1 = run_file(&[]);
    commit_at(&r1, "products", 1, &[json!({ "sku": "a" })], T1);
    let mut e1_driver = Some(Driver::new(
        SINK,
        backend.open_sink(target, WriteMode::Append, None),
        copy("run-1", 1),
        vec!["products".to_owned()],
    ));
    assert_eq!(
        e1_driver.as_mut().unwrap().deliver(&r1).unwrap(),
        Status::Complete
    );
    if !backend.allows_concurrent_handles() {
        e1_driver = None;
    }

    // 3. Ad-hoc empty-Run probe AFTER delivery also leaves `_goodfetch_deliveries` untouched.
    {
        let mut adhoc_after = Driver::new(
            SINK,
            backend.open_sink(target, WriteMode::Append, None),
            copy("", 0),
            vec!["products".to_owned()],
        );
        assert_eq!(
            adhoc_after.probe().unwrap(),
            ProbeOutcome::Ready(expected_class)
        );
    }
    assert_eq!(
        backend.count_empty_run_deliveries(target),
        0,
        "post-delivery ad-hoc probe must not write _goodfetch_deliveries"
    );

    // 4. 0-Record Run-scoped probe at epoch 2 fences out epoch 1 immediately.
    {
        let mut e2_probe = Driver::new(
            SINK,
            backend.open_sink(target, WriteMode::Append, None),
            copy("run-1", 2),
            vec!["products".to_owned()],
        );
        assert_eq!(
            e2_probe.probe().unwrap(),
            ProbeOutcome::Ready(expected_class)
        );
    }

    // 5. Older copy probing or reprobing (both warm cached-cursor and fresh)
    //    gets `ProbeOutcome::Superseded { run_epoch: 2 }` and attempting
    //    delivery gets `Status::Superseded { run_epoch: 2 }`.
    if let Some(ref mut e1_cached) = e1_driver {
        assert_eq!(
            e1_cached.reprobe().unwrap(),
            ProbeOutcome::Superseded { run_epoch: 2 }
        );
    }
    let mut e1_fresh = Driver::new(
        SINK,
        backend.open_sink(target, WriteMode::Append, None),
        copy("run-1", 1),
        vec!["products".to_owned()],
    );
    assert_eq!(
        e1_fresh.reprobe().unwrap(),
        ProbeOutcome::Superseded { run_epoch: 2 }
    );
    assert_eq!(
        e1_fresh.probe().unwrap(),
        ProbeOutcome::Superseded { run_epoch: 2 }
    );
    commit_at(&r1, "products", 2, &[json!({ "sku": "b" })], T5);
    assert_eq!(
        e1_fresh.deliver(&r1).unwrap(),
        Status::Superseded { run_epoch: 2 }
    );
}

/// Shared Scenario 4: Complete Record key identity with long keys sharing
/// `>255`-character and `>512`-character common prefixes (same-batch and
/// cross-batch) across `InsertOnly`, `Upsert`, `Replace` (concurrent multi-Run
/// staging and swap), and `History` (chaining and takeover reopening),
/// asserting exact stored rows and `delivered_count` across every engine
/// (ADR 0026; issue #5207).
pub(crate) fn run_long_key_parity<B: RowStoreParityBackend>(backend: &B, prefix: &str) {
    let key = Some(vec!["sku".to_owned()]);
    let expected_class = backend.expected_class();

    // Common prefixes exceeding MySQL's former 255-char index prefix and
    // 512-char VARCHAR cap while staying well below PostgreSQL's 2704-byte
    // B-tree index tuple limit.
    let p260 = "k260_".repeat(54); // 270 chars (> 255)
    let p540 = "k540_".repeat(110); // 550 chars (> 512)
    let k260_a = format!("{p260}-alpha");
    let k260_b = format!("{p260}-beta");
    let k540_a = format!("{p540}-alpha");
    let k540_b = format!("{p540}-beta");
    let k540_c = format!("{p540}-gamma");

    // 1. InsertOnly: same-batch and cross-batch first-write-wins with no prefix drops.
    let io_target = format!("{prefix}_long_io");
    {
        let r_io = run_file(&[]);
        commit_at(
            &r_io,
            "products",
            1,
            &[
                json!({ "sku": k260_a, "owner": "first-260-a" }),
                json!({ "sku": k260_b, "owner": "first-260-b" }),
                json!({ "sku": k260_a, "owner": "dup-same-260-a" }),
                json!({ "sku": k540_a, "owner": "first-540-a" }),
                json!({ "sku": k540_b, "owner": "first-540-b" }),
                json!({ "sku": k540_b, "owner": "dup-same-540-b" }),
            ],
            T1,
        );
        let mut drv = Driver::new(
            SINK,
            backend.open_sink(&io_target, WriteMode::InsertOnly, key.clone()),
            copy("run-long-io", 1),
            vec!["products".to_owned()],
        )
        .keyed(key.clone());
        assert_eq!(drv.deliver(&r_io).unwrap(), Status::Complete);
        assert_eq!(drv.delivered_count(), 6);

        commit_at(
            &r_io,
            "products",
            7,
            &[
                json!({ "sku": k260_a, "owner": "dup-cross-260-a" }),
                json!({ "sku": k260_b, "owner": "dup-cross-260-b" }),
                json!({ "sku": k540_a, "owner": "dup-cross-540-a" }),
                json!({ "sku": k540_b, "owner": "dup-cross-540-b" }),
                json!({ "sku": k540_c, "owner": "first-540-c" }),
            ],
            T2,
        );
        assert_eq!(drv.deliver(&r_io).unwrap(), Status::Complete);
        assert_eq!(drv.delivered_count(), 11);
    }
    assert_eq!(
        backend.read_replace_rows(&io_target),
        vec![
            (k260_a.clone(), "first-260-a".into()),
            (k260_b.clone(), "first-260-b".into()),
            (k540_a.clone(), "first-540-a".into()),
            (k540_b.clone(), "first-540-b".into()),
            (k540_c, "first-540-c".into()),
        ],
        "InsertOnly must keep every distinct >255/>512 common-prefix key with first-write values"
    );

    // 2. Upsert: same-batch and cross-batch last-write-wins without clobbering siblings.
    let up_target = format!("{prefix}_long_up");
    {
        let r_up = run_file(&[]);
        commit_at(
            &r_up,
            "products",
            1,
            &[
                json!({ "sku": k260_a, "owner": "v1-260-a" }),
                json!({ "sku": k260_b, "owner": "v1-260-b" }),
                json!({ "sku": k260_a, "owner": "v2-260-a" }),
                json!({ "sku": k540_a, "owner": "v1-540-a" }),
                json!({ "sku": k540_b, "owner": "v1-540-b" }),
                json!({ "sku": k540_a, "owner": "v2-540-a" }),
            ],
            T1,
        );
        let mut drv = Driver::new(
            SINK,
            backend.open_sink(&up_target, WriteMode::Upsert, key.clone()),
            copy("run-long-up", 1),
            vec!["products".to_owned()],
        )
        .keyed(key.clone());
        assert_eq!(drv.deliver(&r_up).unwrap(), Status::Complete);
        assert_eq!(drv.delivered_count(), 6);

        commit_at(
            &r_up,
            "products",
            7,
            &[
                json!({ "sku": k260_b, "owner": "v2-260-b" }),
                json!({ "sku": k540_b, "owner": "v2-540-b" }),
            ],
            T2,
        );
        assert_eq!(drv.deliver(&r_up).unwrap(), Status::Complete);
        assert_eq!(drv.delivered_count(), 8);
    }
    assert_eq!(
        backend.read_replace_rows(&up_target),
        vec![
            (k260_a.clone(), "v2-260-a".into()),
            (k260_b.clone(), "v2-260-b".into()),
            (k540_a.clone(), "v2-540-a".into()),
            (k540_b.clone(), "v2-540-b".into()),
        ],
        "Upsert must update matching long keys without clobbering shared-prefix siblings"
    );

    // 3. Replace: concurrent multi-Run staging isolation (same-batch and
    //    cross-batch >255/>512 common-prefix siblings) and atomic swap.
    let rep_target = format!("{prefix}_long_rep");
    let r_rep_a = run_file(&[]);
    commit_at(
        &r_rep_a,
        "products",
        1,
        &[
            json!({ "sku": k260_a, "owner": "A-260-a" }),
            json!({ "sku": k260_b, "owner": "A-260-b" }),
            json!({ "sku": k540_a, "owner": "A-540-a" }),
        ],
        T1,
    );
    let r_rep_b = run_file(&[]);
    commit_at(
        &r_rep_b,
        "products",
        1,
        &[
            json!({ "sku": k260_a, "owner": "B-260-a" }),
            json!({ "sku": k260_b, "owner": "B-260-b" }),
            json!({ "sku": k540_a, "owner": "B-540-a" }),
            json!({ "sku": k540_b, "owner": "B-540-b" }),
        ],
        T2,
    );
    if backend.allows_concurrent_handles() {
        let mut drv_a = Driver::new(
            SINK,
            backend.open_sink(&rep_target, WriteMode::Replace, key.clone()),
            copy("run-long-rep-a", 1),
            vec!["products".to_owned()],
        )
        .keyed(key.clone());
        let mut drv_b = Driver::new(
            SINK,
            backend.open_sink(&rep_target, WriteMode::Replace, key.clone()),
            copy("run-long-rep-b", 1),
            vec!["products".to_owned()],
        )
        .keyed(key.clone());
        assert_eq!(drv_a.deliver(&r_rep_a).unwrap(), Status::Complete);
        // Cross-batch >512-prefix sibling staged in Run A before swap.
        commit_at(
            &r_rep_a,
            "products",
            4,
            &[json!({ "sku": k540_b, "owner": "A-540-b" })],
            T2,
        );
        assert_eq!(drv_a.deliver(&r_rep_a).unwrap(), Status::Complete);
        assert_eq!(drv_b.deliver(&r_rep_b).unwrap(), Status::Complete);

        assert_eq!(drv_a.finish(), Status::Complete);
        assert_eq!(drv_a.delivered_count(), 4);
        assert_eq!(
            backend.read_replace_rows(&rep_target),
            vec![
                (k260_a.clone(), "A-260-a".into()),
                (k260_b.clone(), "A-260-b".into()),
                (k540_a.clone(), "A-540-a".into()),
                (k540_b.clone(), "A-540-b".into()),
            ]
        );

        assert_eq!(drv_b.finish(), Status::Complete);
        assert_eq!(drv_b.delivered_count(), 4);
        assert_eq!(
            backend.read_replace_rows(&rep_target),
            vec![
                (k260_a.clone(), "B-260-a".into()),
                (k260_b.clone(), "B-260-b".into()),
                (k540_a.clone(), "B-540-a".into()),
                (k540_b.clone(), "B-540-b".into()),
            ]
        );
    } else {
        {
            let mut drv_a = Driver::new(
                SINK,
                backend.open_sink(&rep_target, WriteMode::Replace, key.clone()),
                copy("run-long-rep-a", 1),
                vec!["products".to_owned()],
            )
            .keyed(key.clone());
            assert_eq!(drv_a.deliver(&r_rep_a).unwrap(), Status::Complete);
            commit_at(
                &r_rep_a,
                "products",
                4,
                &[json!({ "sku": k540_b, "owner": "A-540-b" })],
                T2,
            );
            assert_eq!(drv_a.deliver(&r_rep_a).unwrap(), Status::Complete);
        }
        {
            let mut drv_b = Driver::new(
                SINK,
                backend.open_sink(&rep_target, WriteMode::Replace, key.clone()),
                copy("run-long-rep-b", 1),
                vec!["products".to_owned()],
            )
            .keyed(key.clone());
            assert_eq!(drv_b.deliver(&r_rep_b).unwrap(), Status::Complete);
        }
        {
            let mut fin_a = Driver::new(
                SINK,
                backend.open_sink(&rep_target, WriteMode::Replace, key.clone()),
                copy("run-long-rep-a", 1),
                vec!["products".to_owned()],
            )
            .keyed(key.clone());
            assert_eq!(fin_a.finish(), Status::Complete);
            assert_eq!(fin_a.delivered_count(), 4);
        }
        assert_eq!(
            backend.read_replace_rows(&rep_target),
            vec![
                (k260_a.clone(), "A-260-a".into()),
                (k260_b.clone(), "A-260-b".into()),
                (k540_a.clone(), "A-540-a".into()),
                (k540_b.clone(), "A-540-b".into()),
            ]
        );
        {
            let mut fin_b = Driver::new(
                SINK,
                backend.open_sink(&rep_target, WriteMode::Replace, key.clone()),
                copy("run-long-rep-b", 1),
                vec!["products".to_owned()],
            )
            .keyed(key.clone());
            assert_eq!(fin_b.finish(), Status::Complete);
            assert_eq!(fin_b.delivered_count(), 4);
        }
        assert_eq!(
            backend.read_replace_rows(&rep_target),
            vec![
                (k260_a.clone(), "B-260-a".into()),
                (k260_b.clone(), "B-260-b".into()),
                (k540_a.clone(), "B-540-a".into()),
                (k540_b.clone(), "B-540-b".into()),
            ]
        );
    }

    // Intra-Run duplicate-key overwrite in `Replace` staging across >512-char
    // common-prefix siblings: updating `k540_a` in a second batch replaces its
    // staged row without colliding with sibling `k540_b`.
    {
        let r_rep_dup = run_file(&[]);
        commit_at(
            &r_rep_dup,
            "products",
            1,
            &[json!({ "sku": k540_a, "owner": "C-540-a-v1" })],
            T1,
        );
        let mut drv_dup = Driver::new(
            SINK,
            backend.open_sink(&rep_target, WriteMode::Replace, key.clone()),
            copy("run-long-rep-dup", 1),
            vec!["products".to_owned()],
        )
        .keyed(key.clone());
        assert_eq!(drv_dup.deliver(&r_rep_dup).unwrap(), Status::Complete);
        commit_at(
            &r_rep_dup,
            "products",
            2,
            &[
                json!({ "sku": k540_a, "owner": "C-540-a-v2" }),
                json!({ "sku": k540_b, "owner": "C-540-b" }),
            ],
            T2,
        );
        assert_eq!(drv_dup.deliver(&r_rep_dup).unwrap(), Status::Complete);
        assert_eq!(drv_dup.finish(), Status::Complete);
        drop(drv_dup);
        assert_eq!(
            backend.read_replace_rows(&rep_target),
            vec![
                (k540_a.clone(), "C-540-a-v2".into()),
                (k540_b.clone(), "C-540-b".into()),
            ]
        );
    }

    // 4. History: same-batch chaining, cross-batch closing, takeover reopening,
    //    and post-takeover chaining across long shared-prefix keys.
    let hist_target = format!("{prefix}_long_hist");
    {
        let r0 = run_file(&[]);
        commit_at(
            &r0,
            "products",
            1,
            &[
                json!({ "sku": k260_a, "v": 1 }),
                json!({ "sku": k260_b, "v": 10 }),
                json!({ "sku": k540_a, "v": 100 }),
                json!({ "sku": k540_b, "v": 200 }),
            ],
            T1,
        );
        commit_at(
            &r0,
            "products",
            5,
            &[
                json!({ "sku": k260_a, "v": 2 }),
                json!({ "sku": k540_a, "v": 101 }),
            ],
            T2,
        );
        let mut d0 = Driver::new(
            SINK,
            backend.open_sink(&hist_target, WriteMode::History, key.clone()),
            copy("run-long-h0", 1),
            vec!["products".to_owned()],
        )
        .keyed(key.clone());
        assert_eq!(d0.deliver(&r0).unwrap(), Status::Complete);
        assert_eq!(d0.delivered_count(), 6);
    }
    {
        // Stale copy `run-long-h1` epoch 1 closes only `k260_a` v2 and `k540_a` v101.
        let r1_e1 = run_file(&[]);
        commit_at(
            &r1_e1,
            "products",
            1,
            &[
                json!({ "sku": k260_a, "v": 3 }),
                json!({ "sku": k540_a, "v": 102 }),
            ],
            T3,
        );
        let mut d1_e1 = Driver::new(
            SINK,
            backend.open_sink(&hist_target, WriteMode::History, key.clone()),
            copy("run-long-h1", 1),
            vec!["products".to_owned()],
        )
        .keyed(key.clone());
        assert_eq!(d1_e1.deliver(&r1_e1).unwrap(), Status::Complete);
        assert_eq!(d1_e1.delivered_count(), 2);
    }
    {
        // Epoch 2 takeover reopens `k260_a` v2 and `k540_a` v101 without touching siblings.
        let mut d1_e2 = Driver::new(
            SINK,
            backend.open_sink(&hist_target, WriteMode::History, key.clone()),
            copy("run-long-h1", 2),
            vec!["products".to_owned()],
        )
        .keyed(key.clone());
        assert_eq!(d1_e2.probe().unwrap(), ProbeOutcome::Ready(expected_class));
    }
    assert_eq!(
        backend.read_history_rows(&hist_target),
        vec![
            HistoryRow {
                sku: k260_a.clone(),
                v: 1,
                deleted: false,
                valid_to: Some(T2.into()),
            },
            HistoryRow {
                sku: k260_a.clone(),
                v: 2,
                deleted: false,
                valid_to: None,
            },
            HistoryRow {
                sku: k260_b.clone(),
                v: 10,
                deleted: false,
                valid_to: None,
            },
            HistoryRow {
                sku: k540_a.clone(),
                v: 100,
                deleted: false,
                valid_to: Some(T2.into()),
            },
            HistoryRow {
                sku: k540_a.clone(),
                v: 101,
                deleted: false,
                valid_to: None,
            },
            HistoryRow {
                sku: k540_b.clone(),
                v: 200,
                deleted: false,
                valid_to: None,
            },
        ],
        "History takeover must reopen only deleted long keys' latest prior versions"
    );
    {
        // Follow-up cross-batch writes on epoch 2 chain cleanly onto reopened and sibling keys.
        let r1_e2 = run_file(&[]);
        commit_at(
            &r1_e2,
            "products",
            1,
            &[
                json!({ "sku": k260_a, "v": 4 }),
                json!({ "sku": k540_b, "v": 201 }),
            ],
            T4,
        );
        let mut d1_e2_write = Driver::new(
            SINK,
            backend.open_sink(&hist_target, WriteMode::History, key.clone()),
            copy("run-long-h1", 2),
            vec!["products".to_owned()],
        )
        .keyed(key);
        assert_eq!(d1_e2_write.deliver(&r1_e2).unwrap(), Status::Complete);
        assert_eq!(d1_e2_write.delivered_count(), 2);
    }
    assert_eq!(
        backend.read_history_rows(&hist_target),
        vec![
            HistoryRow {
                sku: k260_a.clone(),
                v: 1,
                deleted: false,
                valid_to: Some(T2.into()),
            },
            HistoryRow {
                sku: k260_a.clone(),
                v: 2,
                deleted: false,
                valid_to: Some(T4.into()),
            },
            HistoryRow {
                sku: k260_a,
                v: 4,
                deleted: false,
                valid_to: None,
            },
            HistoryRow {
                sku: k260_b,
                v: 10,
                deleted: false,
                valid_to: None,
            },
            HistoryRow {
                sku: k540_a.clone(),
                v: 100,
                deleted: false,
                valid_to: Some(T2.into()),
            },
            HistoryRow {
                sku: k540_a,
                v: 101,
                deleted: false,
                valid_to: None,
            },
            HistoryRow {
                sku: k540_b.clone(),
                v: 200,
                deleted: false,
                valid_to: Some(T4.into()),
            },
            HistoryRow {
                sku: k540_b,
                v: 201,
                deleted: false,
                valid_to: None,
            },
        ],
        "History follow-up writes must chain only matching long keys"
    );
}

/// Runs all four shared cross-engine parity suites (history takeover,
/// concurrent replace staging + superseded finish, probe fencing, and
/// complete-key long-prefix parity) against `backend` using distinct targets
/// under `prefix`.
pub(crate) fn run_full_row_store_parity<B: RowStoreParityBackend>(backend: &B, prefix: &str) {
    run_history_takeover_parity(backend, &format!("{prefix}_history"));
    run_replace_isolation_and_superseded_finish_parity(backend, &format!("{prefix}_replace"));
    run_probe_fencing_and_readonly_adhoc_parity(backend, &format!("{prefix}_probe"));
    run_long_key_parity(backend, prefix);
}

#[expect(
    clippy::disallowed_methods,
    reason = "test opens SQLite directly to seed or inspect fixture database"
)]
fn open_sqlite(path: &std::path::Path) -> Connection {
    Connection::open(path).unwrap()
}

struct SqliteParityBackend {
    path: std::path::PathBuf,
}

impl RowStoreParityBackend for SqliteParityBackend {
    type Sink = SqliteSink;

    fn expected_class(&self) -> GuaranteeClass {
        GuaranteeClass::Fenced
    }

    fn open_sink(&self, target: &str, mode: WriteMode, _key: Option<Vec<String>>) -> Self::Sink {
        SqliteSink::new(open_sqlite(&self.path), target).with_mode(mode)
    }

    fn seed_closed_only_history_row(
        &self,
        target: &str,
        delivery_id: &str,
        run_id: &str,
        sku: &str,
        v: i64,
        valid_from: &str,
        valid_to: &str,
    ) {
        let conn = open_sqlite(&self.path);
        let key_json = format!(r#"["{sku}"]"#);
        conn.prepare_cached(&format!(
            "INSERT INTO \"{target}\" (
                _goodfetch_delivery_id, _goodfetch_dataset, _goodfetch_record_number,
                _goodfetch_run_id, _goodfetch_run_epoch, _goodfetch_committed_at,
                _goodfetch_meta, _goodfetch_key, _goodfetch_deleted,
                _goodfetch_valid_from, _goodfetch_valid_to, sku, v
            ) VALUES (
                ?1, 'products', 1, ?2, 1, ?3, NULL, ?4, 0, ?3, ?5, ?6, ?7
            )"
        ))
        .unwrap()
        .execute((delivery_id, run_id, valid_from, key_json, valid_to, sku, v))
        .unwrap();
    }

    fn seed_open_tombstone_history_row(
        &self,
        target: &str,
        delivery_id: &str,
        run_id: &str,
        run_epoch: u64,
        record_number: u64,
        sku: &str,
        v: i64,
        at: &str,
    ) {
        let conn = open_sqlite(&self.path);
        let key_json = format!(r#"["{sku}"]"#);
        conn.prepare_cached(&format!(
            "UPDATE \"{target}\" SET _goodfetch_valid_to = ?1
             WHERE _goodfetch_dataset = 'products' AND _goodfetch_key = ?2 AND _goodfetch_valid_to IS NULL"
        ))
        .unwrap()
        .execute((at, &key_json))
        .unwrap();
        conn.prepare_cached(&format!(
            "INSERT INTO \"{target}\" (
                _goodfetch_delivery_id, _goodfetch_dataset, _goodfetch_record_number,
                _goodfetch_run_id, _goodfetch_run_epoch, _goodfetch_committed_at,
                _goodfetch_meta, _goodfetch_key, _goodfetch_deleted,
                _goodfetch_valid_from, _goodfetch_valid_to, sku, v
            ) VALUES (
                ?1, 'products', ?2, ?3, ?4, ?5, NULL, ?6, 1, ?5, NULL, ?7, ?8
            )"
        ))
        .unwrap()
        .execute((
            delivery_id,
            i64::try_from(record_number).unwrap(),
            run_id,
            i64::try_from(run_epoch).unwrap(),
            at,
            &key_json,
            sku,
            v,
        ))
        .unwrap();
    }

    fn read_history_rows(&self, target: &str) -> Vec<HistoryRow> {
        let conn = open_sqlite(&self.path);
        #[expect(
            clippy::disallowed_methods,
            reason = "test inspects SQLite history rows outside Shared paths"
        )]
        let mut stmt = conn
            .prepare(&format!(
                "SELECT sku, v, _goodfetch_deleted, _goodfetch_valid_to
                 FROM \"{target}\"
                 ORDER BY sku, v"
            ))
            .unwrap();
        stmt.query_map([], |r| {
            let deleted_int: i64 = r.get(2)?;
            Ok(HistoryRow {
                sku: r.get(0)?,
                v: r.get(1)?,
                deleted: deleted_int != 0,
                valid_to: r.get(3)?,
            })
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    fn read_replace_rows(&self, target: &str) -> Vec<(String, String)> {
        let conn = open_sqlite(&self.path);
        #[expect(
            clippy::disallowed_methods,
            reason = "test inspects SQLite replace rows outside Shared paths"
        )]
        let mut stmt = conn
            .prepare(&format!("SELECT sku, owner FROM \"{target}\" ORDER BY sku"))
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn count_empty_run_deliveries(&self, target: &str) -> u64 {
        let conn = open_sqlite(&self.path);
        let exists: i64 = conn
            .prepare_cached(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '_goodfetch_deliveries'",
            )
            .unwrap()
            .query_row([], |r| r.get(0))
            .unwrap();
        if exists == 0 {
            return 0;
        }
        let count: i64 = conn
            .prepare_cached(
                "SELECT COUNT(*) FROM _goodfetch_deliveries WHERE target = ?1 AND run_id = ''",
            )
            .unwrap()
            .query_row([target], |r| r.get(0))
            .unwrap();
        u64::try_from(count).unwrap()
    }
}

struct DuckDbParityBackend {
    path: std::path::PathBuf,
    dsn: String,
}

impl RowStoreParityBackend for DuckDbParityBackend {
    type Sink = DuckDbSink;

    fn expected_class(&self) -> GuaranteeClass {
        GuaranteeClass::Fenced
    }

    fn allows_concurrent_handles(&self) -> bool {
        false
    }

    fn open_sink(&self, target: &str, mode: WriteMode, _key: Option<Vec<String>>) -> Self::Sink {
        DuckDbSink::open(&self.dsn, target, mode, SchemaContract::Evolve, false).unwrap()
    }

    fn seed_closed_only_history_row(
        &self,
        target: &str,
        delivery_id: &str,
        run_id: &str,
        sku: &str,
        v: i64,
        valid_from: &str,
        valid_to: &str,
    ) {
        let conn = duckdb::Connection::open(&self.path).unwrap();
        let key_json = format!(r#"["{sku}"]"#);
        conn.execute(
            &format!(
                "INSERT INTO \"{target}\" (
                    _goodfetch_delivery_id, _goodfetch_dataset, _goodfetch_record_number,
                    _goodfetch_run_id, _goodfetch_run_epoch, _goodfetch_committed_at,
                    _goodfetch_meta, _goodfetch_key, _goodfetch_deleted,
                    _goodfetch_valid_from, _goodfetch_valid_to, sku, v
                ) VALUES (
                    ?, 'products', 1, ?, 1, ?, NULL, ?, FALSE, ?, ?, ?, ?
                )"
            ),
            duckdb::params![
                delivery_id,
                run_id,
                valid_from,
                key_json,
                valid_from,
                valid_to,
                sku,
                v
            ],
        )
        .unwrap();
    }

    fn seed_open_tombstone_history_row(
        &self,
        target: &str,
        delivery_id: &str,
        run_id: &str,
        run_epoch: u64,
        record_number: u64,
        sku: &str,
        v: i64,
        at: &str,
    ) {
        let conn = duckdb::Connection::open(&self.path).unwrap();
        let key_json = format!(r#"["{sku}"]"#);
        conn.execute(
            &format!(
                "UPDATE \"{target}\" SET _goodfetch_valid_to = ?
                 WHERE _goodfetch_dataset = 'products' AND _goodfetch_key = ? AND _goodfetch_valid_to IS NULL"
            ),
            duckdb::params![at, &key_json],
        )
        .unwrap();
        conn.execute(
            &format!(
                "INSERT INTO \"{target}\" (
                    _goodfetch_delivery_id, _goodfetch_dataset, _goodfetch_record_number,
                    _goodfetch_run_id, _goodfetch_run_epoch, _goodfetch_committed_at,
                    _goodfetch_meta, _goodfetch_key, _goodfetch_deleted,
                    _goodfetch_valid_from, _goodfetch_valid_to, sku, v
                ) VALUES (
                    ?, 'products', ?, ?, ?, ?, NULL, ?, TRUE, ?, NULL, ?, ?
                )"
            ),
            duckdb::params![
                delivery_id,
                i64::try_from(record_number).unwrap(),
                run_id,
                i64::try_from(run_epoch).unwrap(),
                at,
                &key_json,
                at,
                sku,
                v
            ],
        )
        .unwrap();
    }

    fn read_history_rows(&self, target: &str) -> Vec<HistoryRow> {
        let conn = duckdb::Connection::open(&self.path).unwrap();
        let mut stmt = conn
            .prepare(&format!(
                "SELECT sku, v, _goodfetch_deleted, _goodfetch_valid_to
                 FROM \"{target}\"
                 ORDER BY sku, v"
            ))
            .unwrap();
        stmt.query_map([], |r| {
            Ok(HistoryRow {
                sku: r.get(0)?,
                v: r.get(1)?,
                deleted: r.get(2)?,
                valid_to: r.get(3)?,
            })
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    fn read_replace_rows(&self, target: &str) -> Vec<(String, String)> {
        let conn = duckdb::Connection::open(&self.path).unwrap();
        let mut stmt = conn
            .prepare(&format!("SELECT sku, owner FROM \"{target}\" ORDER BY sku"))
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn count_empty_run_deliveries(&self, target: &str) -> u64 {
        let conn = duckdb::Connection::open(&self.path).unwrap();
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM information_schema.tables WHERE table_name = '_goodfetch_deliveries'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if exists == 0 {
            return 0;
        }
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM _goodfetch_deliveries WHERE target = ? AND run_id = ''",
                [target],
                |r| r.get(0),
            )
            .unwrap();
        u64::try_from(count).unwrap()
    }
}

/// SQLite and DuckDB both create all 11 canonical system columns
/// unconditionally in exact canonical order (`_goodfetch_deleted` defaulting to
/// false/0) and all 3 metadata tables (`_goodfetch_deliveries`,
/// `_goodfetch_delivery_log`, `_goodfetch_swaps`).
#[test]
fn sqlite_and_duckdb_create_canonical_11_system_columns_and_3_metadata_tables() {
    let dir = tempfile::tempdir().unwrap();
    let run = run_file(&[]);
    commit_at(
        &run,
        "products",
        1,
        &[json!({ "sku": "a", "price": 10 })],
        T1,
    );

    // SQLite
    let sq_path = dir.path().join("canonical.sqlite");
    {
        let mut driver = Driver::new(
            SINK,
            SqliteSink::new(open_sqlite(&sq_path), TARGET),
            copy("run-1", 1),
            vec!["products".to_owned()],
        );
        assert_eq!(driver.deliver(&run).unwrap(), Status::Complete);
    }
    {
        let conn = open_sqlite(&sq_path);
        #[expect(
            clippy::disallowed_methods,
            reason = "test inspects SQLite schema outside Shared paths"
        )]
        let cols: Vec<(String, String, Option<String>)> = conn
            .prepare("SELECT name, type, dflt_value FROM pragma_table_info('items') ORDER BY cid")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let col_names: Vec<String> = cols.iter().map(|(n, _, _)| n.clone()).collect();
        let deleted_col = cols
            .iter()
            .find(|(n, _, _)| n == "_goodfetch_deleted")
            .unwrap();
        assert_eq!(deleted_col.1, "INTEGER");
        assert_eq!(deleted_col.2.as_deref(), Some("0"));
        let deleted_val: i64 = conn
            .prepare_cached("SELECT _goodfetch_deleted FROM items")
            .unwrap()
            .query_row([], |r| r.get(0))
            .unwrap();
        assert_eq!(deleted_val, 0);

        let table_cols = |table: &str| -> Vec<String> {
            conn.prepare_cached(&format!(
                "SELECT name FROM pragma_table_info('{table}') ORDER BY cid"
            ))
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
        };
        assert_canonical_sql_schema(
            "sqlite",
            &col_names,
            &table_cols("_goodfetch_deliveries"),
            &table_cols("_goodfetch_delivery_log"),
            &table_cols("_goodfetch_swaps"),
        );
        assert!(
            !col_names.iter().any(|c| c == "_goodfetch_key_hash"),
            "SQLite must retain 11-column schema without dialect-internal _goodfetch_key_hash"
        );
    }

    // DuckDB
    let dk_path = dir.path().join("canonical.duckdb");
    let dk_dsn = format!("duckdb://{}", dk_path.display());
    {
        let mut driver = Driver::new(
            SINK,
            DuckDbSink::open(
                &dk_dsn,
                TARGET,
                WriteMode::Append,
                SchemaContract::Evolve,
                false,
            )
            .unwrap(),
            copy("run-1", 1),
            vec!["products".to_owned()],
        );
        assert_eq!(driver.deliver(&run).unwrap(), Status::Complete);
    }
    {
        let conn = duckdb::Connection::open(&dk_path).unwrap();
        let table_cols = |table: &str| -> Vec<String> {
            let mut stmt = conn
                .prepare(
                    "SELECT column_name FROM information_schema.columns
                     WHERE table_name = ? ORDER BY ordinal_position",
                )
                .unwrap();
            stmt.query_map([table], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let dk_target_cols = table_cols(TARGET);
        assert_canonical_sql_schema(
            "duckdb",
            &dk_target_cols,
            &table_cols("_goodfetch_deliveries"),
            &table_cols("_goodfetch_delivery_log"),
            &table_cols("_goodfetch_swaps"),
        );
        assert!(
            !dk_target_cols.iter().any(|c| c == "_goodfetch_key_hash"),
            "DuckDB must retain 11-column schema without dialect-internal _goodfetch_key_hash"
        );
        let deleted_val: bool = conn
            .query_row("SELECT _goodfetch_deleted FROM items", [], |r| r.get(0))
            .unwrap();
        assert!(!deleted_val);
    }
}

/// SQLite tracks delivery IDs in `_goodfetch_delivery_log` so redelivering an
/// older `upsert` Record whose row was later overwritten does not clobber the
/// newer value, and `discard_row` Records are logged idempotently.
#[test]
fn sqlite_delivery_log_enforces_upsert_and_discard_row_idempotency() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("idemp.sqlite");

    // 1. Upsert redelivery after key overwrite must not revert newer value.
    let mut upsert_sink =
        SqliteSink::new(open_sqlite(&db_path), "upsert_items").with_mode(WriteMode::Upsert);
    let run = copy("run-upsert", 1);
    let _ = upsert_sink.probe(&run).unwrap();

    let rec1 = Delivered {
        delivery_id: DeliveryId::new("run-upsert", SINK, "products", 1),
        number: 1,
        committed_at: T1.to_owned(),
        value: json!({ "sku": "K1", "price": 10 }),
        key: Some(json!(["K1"])),
    };
    let rec2 = Delivered {
        delivery_id: DeliveryId::new("run-upsert", SINK, "products", 2),
        number: 2,
        committed_at: T2.to_owned(),
        value: json!({ "sku": "K1", "price": 25 }),
        key: Some(json!(["K1"])),
    };
    let batch1 = Batch {
        run: run.clone(),
        dataset: "products".to_owned(),
        declared_schema: None,
        records: Arc::from([rec1]),
    };
    let batch2 = Batch {
        run,
        dataset: "products".to_owned(),
        declared_schema: None,
        records: Arc::from([rec2]),
    };
    assert_eq!(upsert_sink.write(&batch1).unwrap(), Written::Delivered);
    assert_eq!(upsert_sink.write(&batch2).unwrap(), Written::Delivered);
    // Redeliver record 1 (its delivery_id was overwritten in `upsert_items` by record 2).
    assert_eq!(upsert_sink.write(&batch1).unwrap(), Written::Delivered);

    let price: i64 = upsert_sink
        .connection()
        .prepare_cached("SELECT price FROM upsert_items WHERE sku = 'K1'")
        .unwrap()
        .query_row([], |r| r.get(0))
        .unwrap();
    assert_eq!(
        price, 25,
        "redelivering older delivery_id must not revert upserted value"
    );

    // 2. DiscardRow records are recorded in `_goodfetch_delivery_log`.
    let mut discard_sink =
        SqliteSink::new(open_sqlite(&db_path), "discard_items").with_schema(SinkSchema {
            contract: Some(SchemaContract::DiscardRow),
            flatten: None,
        });
    let drun = copy("run-discard", 1);
    let _ = discard_sink.probe(&drun).unwrap();
    let d_batch = Batch {
        run: drun.clone(),
        dataset: "products".to_owned(),
        declared_schema: Some(json!({
            "type": "object",
            "properties": { "sku": { "type": "string" } }
        })),
        records: Arc::from([
            Delivered {
                delivery_id: DeliveryId::new("run-discard", SINK, "products", 1),
                number: 1,
                committed_at: T1.to_owned(),
                value: json!({ "sku": "ok" }),
                key: None,
            },
            Delivered {
                delivery_id: DeliveryId::new("run-discard", SINK, "products", 2),
                number: 2,
                committed_at: T2.to_owned(),
                value: json!({ "sku": "bad", "extra": 99 }),
                key: None,
            },
        ]),
    };
    assert_eq!(discard_sink.write(&d_batch).unwrap(), Written::Delivered);
    let probed = discard_sink.probe(&drun).unwrap();
    assert_eq!(
        probed.delivered.get("products"),
        Some(&2),
        "discarded row must still advance delivery watermark in _goodfetch_delivery_log"
    );
}

/// Direct `SqliteSink::write` in any keyed mode refuses a keyless Record with
/// `FailureKind::RejectedRecords`, matching PostgreSQL, MySQL, and DuckDB.
#[rstest::rstest]
#[case::upsert(WriteMode::Upsert)]
#[case::insert_only(WriteMode::InsertOnly)]
#[case::replace(WriteMode::Replace)]
#[case::history(WriteMode::History)]
fn sqlite_direct_write_refuses_keyless_records_in_keyed_modes(#[case] mode: WriteMode) {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens in-memory SQLite directly"
    )]
    let conn = Connection::open_in_memory().unwrap();
    let mut sink = SqliteSink::new(conn, TARGET).with_mode(mode);
    let run = copy("run-keyless", 1);
    let _ = sink.probe(&run).unwrap();
    let batch = Batch {
        run,
        dataset: "products".to_owned(),
        declared_schema: None,
        records: Arc::from([Delivered {
            delivery_id: DeliveryId::new("run-keyless", SINK, "products", 1),
            number: 1,
            committed_at: T1.to_owned(),
            value: json!({ "sku": "no-key" }),
            key: None,
        }]),
    };
    let err = sink
        .write(&batch)
        .expect_err("keyed mode must refuse keyless Record");
    assert_eq!(
        err.kind(),
        FailureKind::RejectedRecords,
        "mode {mode:?} must map keyless Record refusal to RejectedRecords"
    );
}

/// Runs the shared cross-engine row-store parity suite on SQLite.
#[test]
fn sqlite_passes_shared_row_store_parity_suite() {
    let dir = tempfile::tempdir().unwrap();
    let backend = SqliteParityBackend {
        path: dir.path().join("parity.sqlite"),
    };
    run_full_row_store_parity(&backend, "sq");
}

/// Regression for concurrent SQLite Runs that both call `probe()` at Run start
/// before Run A writes new or evolved columns: Run B must handle same-type
/// columns, conflicting-type columns (reloading schema to emit a variant
/// column), `INTEGER -> REAL` widening, and `REAL` accepting `INTEGER`
/// without failing with `duplicate column name` (ADR 0026; #5153).
#[test]
fn sqlite_concurrent_runs_probing_before_first_write_handle_same_and_conflicting_column_evolution()
{
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("concurrent-evolve.sqlite");

    // 1. Existing table (`sku` only); Run A and Run B both probe before either evolves `tag`.
    let seed = run_file(&[]);
    commit_at(&seed, "products", 1, &[json!({ "sku": "seed" })], T1);
    let mut seeder = Driver::new(
        SINK,
        SqliteSink::new(open_sqlite(&db_path), TARGET),
        copy("run-seed", 1),
        vec!["products".to_owned()],
    );
    assert_eq!(seeder.deliver(&seed).unwrap(), Status::Complete);

    let r_a = run_file(&[]);
    commit_at(
        &r_a,
        "products",
        1,
        &[json!({
            "sku": "a1",
            "tag": "alpha",
            "metric": 42,
            "price": 10,
            "score": 9.5
        })],
        T2,
    );
    let r_b = run_file(&[]);
    commit_at(
        &r_b,
        "products",
        1,
        &[json!({
            "sku": "b1",
            "tag": "beta",
            "metric": "high",
            "price": 12.5,
            "score": 10
        })],
        T3,
    );

    let mut drv_a = Driver::new(
        SINK,
        SqliteSink::new(open_sqlite(&db_path), TARGET),
        copy("run-evolve-a", 1),
        vec!["products".to_owned()],
    );
    let mut drv_b = Driver::new(
        SINK,
        SqliteSink::new(open_sqlite(&db_path), TARGET),
        copy("run-evolve-b", 1),
        vec!["products".to_owned()],
    );

    assert_eq!(
        drv_a.probe().unwrap(),
        ProbeOutcome::Ready(GuaranteeClass::Fenced)
    );
    assert_eq!(
        drv_b.probe().unwrap(),
        ProbeOutcome::Ready(GuaranteeClass::Fenced)
    );

    assert_eq!(drv_a.deliver(&r_a).unwrap(), Status::Complete);
    assert_eq!(
        drv_b.deliver(&r_b).unwrap(),
        Status::Complete,
        "Run B probing before Run A evolved columns must deliver cleanly without duplicate column failure"
    );

    // Follow-up float on `score` from Run B (which saw `score: 10` as Integer
    // while SQLite already stored `score REAL`) must skip redundant rebuilds.
    commit_at(
        &r_b,
        "products",
        2,
        &[json!({ "sku": "b2", "score": 10.5 })],
        T4,
    );
    assert_eq!(drv_b.deliver(&r_b).unwrap(), Status::Complete);

    let conn = open_sqlite(&db_path);
    let (tag_a, metric_a, price_a, score_a): (String, i64, f64, f64) = conn
        .prepare_cached(&format!(
            "SELECT tag, metric, price, score FROM \"{TARGET}\" WHERE sku = 'a1'"
        ))
        .unwrap()
        .query_row([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap();
    assert_eq!(tag_a, "alpha");
    assert_eq!(metric_a, 42);
    assert!((price_a - 10.0).abs() < f64::EPSILON);
    assert!((score_a - 9.5).abs() < f64::EPSILON);

    let (tag_b, metric_b_text, price_b, score_b): (String, String, f64, f64) = conn
        .prepare_cached(&format!(
            "SELECT tag, metric__v_text, price, score FROM \"{TARGET}\" WHERE sku = 'b1'"
        ))
        .unwrap()
        .query_row([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap();
    assert_eq!(tag_b, "beta");
    assert_eq!(metric_b_text, "high");
    assert!((price_b - 12.5).abs() < f64::EPSILON);
    assert!((score_b - 10.0).abs() < f64::EPSILON);

    let score_b2: f64 = conn
        .prepare_cached(&format!("SELECT score FROM \"{TARGET}\" WHERE sku = 'b2'"))
        .unwrap()
        .query_row([], |row| row.get(0))
        .unwrap();
    assert!((score_b2 - 10.5).abs() < f64::EPSILON);
}

/// Runs the shared cross-engine row-store parity suite on DuckDB.
#[test]
fn duckdb_passes_shared_row_store_parity_suite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("parity.duckdb");
    let backend = DuckDbParityBackend {
        dsn: format!("duckdb://{}", path.display()),
        path,
    };
    run_full_row_store_parity(&backend, "dk");
}

/// Verifies structurally that each built-in SQL dialect module implements
/// `RowStoreDialect` and never implements `Primitives` directly
/// (ADRs 0026 and 0129; issue #5166).
#[rstest::rstest]
#[case::sqlite("sqlite.rs", "SqliteDialect", include_str!("../../../src/sqlite.rs"))]
#[case::duckdb("duckdb_sink.rs", "DuckDbDialect", include_str!("../../../src/duckdb_sink.rs"))]
#[case::postgres("postgres.rs", "PostgresDialect", include_str!("../../../src/postgres.rs"))]
#[case::mysql("mysql.rs", "MySqlDialect", include_str!("../../../src/mysql.rs"))]
fn sql_dialect_implements_row_store_dialect_and_never_primitives(
    #[case] file: &str,
    #[case] dialect_name: &str,
    #[case] source: &str,
) {
    let code_lines: Vec<&str> = source
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("//"))
        .collect();
    assert!(
        !code_lines
            .iter()
            .any(|line| line.starts_with("impl") && line.contains("Primitives for")),
        "{file} must not implement Primitives directly; only RowStoreSink<D> may implement Primitives for built-in SQL Sinks"
    );
    let expected_dialect_impl = format!("impl RowStoreDialect for {dialect_name}");
    assert!(
        code_lines
            .iter()
            .any(|line| line.starts_with(&expected_dialect_impl)),
        "{file} must implement RowStoreDialect for {dialect_name}"
    );
}

/// Verifies structurally and at compile time that `RowStoreSink<D>` is the
/// sole `Primitives` implementation for SQLite, DuckDB, PostgreSQL, and
/// MySQL/MariaDB and exposes one `RowStoreSink::finish_replacement`
/// orchestration seam ready for `#4869` (ADRs 0026 and 0129; issue #5166).
#[test]
fn row_store_sink_is_the_sole_sql_primitives_impl_and_exposes_one_finish_seam() {
    use std::any::TypeId;

    use goodfetch_sink::{
        DuckDbDialect, MySqlDialect, MySqlSink, PostgresDialect, PostgresSink, RowStoreDialect,
        RowStoreSink, SqliteDialect,
    };

    fn assert_row_store_primitives<D: RowStoreDialect + 'static>()
    where
        RowStoreSink<D>: Primitives,
    {
    }

    assert_eq!(
        TypeId::of::<SqliteSink>(),
        TypeId::of::<RowStoreSink<SqliteDialect>>()
    );
    assert_eq!(
        TypeId::of::<DuckDbSink>(),
        TypeId::of::<RowStoreSink<DuckDbDialect>>()
    );
    assert_eq!(
        TypeId::of::<PostgresSink>(),
        TypeId::of::<RowStoreSink<PostgresDialect>>()
    );
    assert_eq!(
        TypeId::of::<MySqlSink>(),
        TypeId::of::<RowStoreSink<MySqlDialect>>()
    );

    assert_row_store_primitives::<SqliteDialect>();
    assert_row_store_primitives::<DuckDbDialect>();
    assert_row_store_primitives::<PostgresDialect>();
    assert_row_store_primitives::<MySqlDialect>();

    let row_store_src = include_str!("../../../src/row_store.rs");
    let row_store_lines: Vec<&str> = row_store_src
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("//"))
        .collect();
    assert!(
        row_store_lines
            .iter()
            .any(|line| line.starts_with("impl<D: RowStoreDialect> Primitives for RowStoreSink<D>")),
        "row_store.rs must provide the sole SQL `impl<D: RowStoreDialect> Primitives for RowStoreSink<D>`"
    );
    assert!(
        row_store_lines
            .iter()
            .any(|line| line.contains("fn finish_replacement(")),
        "row_store.rs must expose RowStoreSink::finish_replacement for #4869"
    );
    let finish_idx = row_store_lines
        .iter()
        .position(|line| line.starts_with("fn finish(&mut self, run: &RunCopy)"))
        .expect("RowStoreSink::finish implementation");
    assert!(
        row_store_lines[finish_idx..finish_idx + 3]
            .iter()
            .any(|line| line.contains("self.finish_replacement(run)")),
        "Primitives::finish for RowStoreSink<D> must delegate directly to RowStoreSink::finish_replacement"
    );
}

/// Under `WriteMode::Append`, redelivering a `delivery_id` still recorded in
/// `_goodfetch_delivery_log` restores the row if it was deleted from the target
/// table and deduplicates cleanly on a subsequent redelivery (ADR 0026).
#[test]
fn append_redeliver_restores_deleted_target_row_and_deduplicates_across_sqlite_and_duckdb() {
    let dir = tempfile::tempdir().unwrap();
    let run = copy("run-redeliver", 1);
    let rec1 = Delivered {
        delivery_id: DeliveryId::new("run-redeliver", SINK, "pages", 1),
        number: 1,
        committed_at: T1.to_owned(),
        value: json!({ "url": "https://a.test/1" }),
        key: None,
    };
    let rec2 = Delivered {
        delivery_id: DeliveryId::new("run-redeliver", SINK, "pages", 2),
        number: 2,
        committed_at: T2.to_owned(),
        value: json!({ "url": "https://a.test/2" }),
        key: None,
    };
    let initial = Batch {
        run: run.clone(),
        dataset: "pages".to_owned(),
        declared_schema: None,
        records: Arc::from([rec1.clone(), rec2]),
    };
    let redeliver = Batch {
        run: run.clone(),
        dataset: "pages".to_owned(),
        declared_schema: None,
        records: Arc::from([rec1]),
    };

    // SQLite
    let sq_path = dir.path().join("redeliver.sqlite");
    let mut sq_sink = SqliteSink::new(open_sqlite(&sq_path), "records");
    let _ = sq_sink.probe(&run).unwrap();
    assert_eq!(sq_sink.write(&initial).unwrap(), Written::Delivered);
    sq_sink
        .connection()
        .prepare_cached("DELETE FROM records WHERE _goodfetch_record_number = 1")
        .unwrap()
        .execute([])
        .unwrap();
    assert_eq!(sq_sink.write(&redeliver).unwrap(), Written::Delivered);
    assert_eq!(sq_sink.write(&redeliver).unwrap(), Written::Delivered);
    let sq_count: i64 = sq_sink
        .connection()
        .prepare_cached("SELECT COUNT(*) FROM records")
        .unwrap()
        .query_row([], |r| r.get(0))
        .unwrap();
    let sq_log_count: i64 = sq_sink
        .connection()
        .prepare_cached("SELECT COUNT(*) FROM _goodfetch_delivery_log")
        .unwrap()
        .query_row([], |r| r.get(0))
        .unwrap();
    assert_eq!(
        sq_count, 2,
        "sqlite: deleted row must be restored and deduped"
    );
    assert_eq!(
        sq_log_count, 2,
        "sqlite: delivery log must not duplicate rows"
    );

    // DuckDB
    let dk_path = dir.path().join("redeliver.duckdb");
    let mut dk_sink = DuckDbSink::open(
        dk_path.to_str().unwrap(),
        "records",
        WriteMode::Append,
        SchemaContract::Evolve,
        false,
    )
    .unwrap();
    let _ = dk_sink.probe(&run).unwrap();
    assert_eq!(dk_sink.write(&initial).unwrap(), Written::Delivered);
    drop(dk_sink);
    {
        let conn = duckdb::Connection::open(&dk_path).unwrap();
        conn.execute("DELETE FROM records WHERE _goodfetch_record_number = 1", [])
            .unwrap();
    }
    let mut dk_sink = DuckDbSink::open(
        dk_path.to_str().unwrap(),
        "records",
        WriteMode::Append,
        SchemaContract::Evolve,
        false,
    )
    .unwrap();
    let _ = dk_sink.probe(&run).unwrap();
    assert_eq!(dk_sink.write(&redeliver).unwrap(), Written::Delivered);
    assert_eq!(dk_sink.write(&redeliver).unwrap(), Written::Delivered);
    drop(dk_sink);
    let conn = duckdb::Connection::open(&dk_path).unwrap();
    let dk_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM records", [], |r| r.get(0))
        .unwrap();
    let dk_log_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM _goodfetch_delivery_log", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        dk_count, 2,
        "duckdb: deleted row must be restored and deduped"
    );
    assert_eq!(
        dk_log_count, 2,
        "duckdb: delivery log must not duplicate rows"
    );
}
