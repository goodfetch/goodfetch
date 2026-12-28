//! Unit tests for the shared [`RowStoreSink`] driver's single
//! `finish_replacement` orchestration seam reserved for `#4869` (ADRs 0026
//! and 0129; issue #5166).

use std::collections::BTreeMap;

use goodfetch_protocol::foxhound::sink::{SinkSchema, WriteMode};
use rstest::rstest;

use super::{ReplaceOutcome, RowStoreConfig, RowStoreDialect, RowStoreSink};
use crate::contract::{
    Batch, Failure, FailureKind, GuaranteeClass, Primitives, Probe, RunCopy, Written,
};
use crate::schema::{PreparedBatch, TableSchema};

#[derive(Debug)]
struct FakeError {
    reason: String,
    schema_drift: bool,
}

struct FakeDialect {
    ensure_ready_calls: usize,
    load_schema_calls: usize,
    apply_batch_calls: usize,
    finish_replace_calls: usize,
    drift_once: bool,
    superseded_by: Option<u64>,
    loaded_columns: Vec<(String, crate::schema::ColumnType)>,
    outcomes: Vec<ReplaceOutcome>,
}

impl FakeDialect {
    fn with_outcomes(outcomes: Vec<ReplaceOutcome>) -> Self {
        Self {
            ensure_ready_calls: 0,
            load_schema_calls: 0,
            apply_batch_calls: 0,
            finish_replace_calls: 0,
            drift_once: false,
            superseded_by: None,
            loaded_columns: Vec::new(),
            outcomes,
        }
    }
}

impl RowStoreDialect for FakeDialect {
    type Error = FakeError;

    fn ensure_ready(&mut self, _config: &RowStoreConfig<'_>) -> Result<(), Self::Error> {
        self.ensure_ready_calls += 1;
        Ok(())
    }

    fn load_schema(&mut self, _config: &RowStoreConfig<'_>) -> Result<TableSchema, Self::Error> {
        self.load_schema_calls += 1;
        Ok(TableSchema::from_existing(&self.loaded_columns))
    }

    fn probe_and_fence(
        &mut self,
        _config: &RowStoreConfig<'_>,
        _run: &RunCopy,
    ) -> Result<Probe, Self::Error> {
        Ok(Probe {
            class: GuaranteeClass::Fenced,
            delivered: BTreeMap::new(),
            superseded_by: self.superseded_by,
        })
    }

    fn apply_batch(
        &mut self,
        _config: &RowStoreConfig<'_>,
        _batch: &Batch,
        _schema: &TableSchema,
        _prepared: &PreparedBatch<'_>,
    ) -> Result<Written, Self::Error> {
        self.apply_batch_calls += 1;
        if self.drift_once {
            self.drift_once = false;
            return Err(FakeError {
                reason: "schema drifted".to_owned(),
                schema_drift: true,
            });
        }
        Ok(Written::Delivered)
    }

    fn finish_replace(
        &mut self,
        _config: &RowStoreConfig<'_>,
        _run: &RunCopy,
    ) -> Result<ReplaceOutcome, Self::Error> {
        self.finish_replace_calls += 1;
        Ok(self.outcomes.remove(0))
    }

    fn current_epoch(
        &mut self,
        _config: &RowStoreConfig<'_>,
        _run_id: &str,
    ) -> Result<Option<u64>, Self::Error> {
        Ok(None)
    }

    fn rejected_record(reason: String) -> Self::Error {
        FakeError {
            reason,
            schema_drift: false,
        }
    }

    fn is_schema_drift(&self, error: &Self::Error) -> bool {
        error.schema_drift
    }

    fn map_failure(&self, error: Self::Error) -> Failure {
        let kind = if error.schema_drift {
            FailureKind::Transient
        } else {
            FailureKind::RejectedRecords
        };
        Failure::new(kind, error.reason)
    }
}

fn copy(run_id: &str, run_epoch: u64) -> RunCopy {
    RunCopy {
        run_id: run_id.to_owned(),
        run_epoch,
    }
}

#[rstest]
#[case::append(WriteMode::Append)]
#[case::upsert(WriteMode::Upsert)]
#[case::insert_only(WriteMode::InsertOnly)]
#[case::history(WriteMode::History)]
fn finish_replacement_is_a_noop_outside_replace_mode(#[case] mode: WriteMode) {
    let mut sink = RowStoreSink::from_dialect(
        FakeDialect::with_outcomes(vec![]),
        "items".to_owned(),
        mode,
        SinkSchema::default(),
    );
    let run = copy("run-noop", 1);

    assert_eq!(sink.finish_replacement(&run).unwrap(), Written::Delivered);
    assert_eq!(sink.finish(&run).unwrap(), Written::Delivered);
    assert_eq!(sink.published_records(), None);
    assert_eq!(sink.dialect().ensure_ready_calls, 0);
    assert_eq!(sink.dialect().finish_replace_calls, 0);
}

#[test]
fn finish_routes_through_single_finish_replacement_seam_for_swap_and_supersession() {
    let mut swapped_sink = RowStoreSink::from_dialect(
        FakeDialect::with_outcomes(vec![
            ReplaceOutcome::Swapped { rows: 7 },
            ReplaceOutcome::Swapped { rows: 0 },
        ]),
        "items".to_owned(),
        WriteMode::Replace,
        SinkSchema::default(),
    );
    let run = copy("run-swap", 1);

    assert_eq!(swapped_sink.published_records(), Some(0));
    assert_eq!(swapped_sink.finish(&run).unwrap(), Written::Delivered);
    assert_eq!(swapped_sink.published_records(), Some(7));
    // Idempotent retry reporting 0 newly copied rows preserves published count.
    assert_eq!(
        swapped_sink.finish_replacement(&run).unwrap(),
        Written::Delivered
    );
    assert_eq!(swapped_sink.published_records(), Some(7));
    assert_eq!(swapped_sink.dialect().ensure_ready_calls, 2);
    assert_eq!(swapped_sink.dialect().finish_replace_calls, 2);

    let mut superseded_sink = RowStoreSink::from_dialect(
        FakeDialect::with_outcomes(vec![ReplaceOutcome::Superseded { run_epoch: 3 }]),
        "items".to_owned(),
        WriteMode::Replace,
        SinkSchema::default(),
    );
    assert_eq!(
        superseded_sink.finish(&run).unwrap(),
        Written::Superseded { run_epoch: 3 }
    );
    assert_eq!(superseded_sink.published_records(), Some(0));
    assert_eq!(superseded_sink.dialect().ensure_ready_calls, 1);
    assert_eq!(superseded_sink.dialect().finish_replace_calls, 1);
}

#[test]
fn probe_reloads_schema_reprobe_reports_supersession_and_write_reloads_once_on_drift() {
    use crate::contract::{Delivered, ProbeOutcome};
    use crate::schema::ColumnType;
    use serde_json::json;

    let mut dialect = FakeDialect::with_outcomes(vec![]);
    dialect.drift_once = true;
    let mut sink = RowStoreSink::from_dialect(
        dialect,
        "items".to_owned(),
        WriteMode::Append,
        SinkSchema::default(),
    );
    let run = copy("run-drift", 1);

    // 1. Repeated `probe` reloads schema from the dialect when not superseded.
    assert!(sink.probe(&run).unwrap().superseded_by.is_none());
    assert_eq!(sink.dialect().load_schema_calls, 1);
    assert!(sink.probe(&run).unwrap().superseded_by.is_none());
    assert_eq!(sink.dialect().load_schema_calls, 2);

    // 2. Healthy `reprobe` preserves in-memory schema without reloading, and
    //    superseded `reprobe` returns `ProbeOutcome::Superseded`.
    assert_eq!(
        sink.reprobe(&run).unwrap(),
        ProbeOutcome::Ready(GuaranteeClass::Fenced)
    );
    assert_eq!(sink.dialect().load_schema_calls, 2);

    sink.target_and_dialect_mut().1.superseded_by = Some(4);
    assert_eq!(
        sink.reprobe(&run).unwrap(),
        ProbeOutcome::Superseded { run_epoch: 4 }
    );
    sink.target_and_dialect_mut().1.superseded_by = None;

    // 3. `write` reloads schema once when the dialect reports schema drift.
    sink.target_and_dialect_mut().1.loaded_columns =
        vec![("metric".to_owned(), ColumnType::Integer)];
    let batch = Batch {
        run,
        dataset: "products".to_owned(),
        declared_schema: None,
        records: [Delivered::new(
            "run-drift",
            "out",
            "products",
            1,
            std::time::SystemTime::UNIX_EPOCH,
            json!({ "metric": "high" }),
        )]
        .into(),
    };
    assert_eq!(sink.write(&batch).unwrap(), Written::Delivered);
    assert_eq!(sink.dialect().apply_batch_calls, 2);
    assert_eq!(sink.dialect().load_schema_calls, 3);
}
