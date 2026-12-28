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
struct FakeError(String);

struct FakeDialect {
    ensure_ready_calls: usize,
    finish_replace_calls: usize,
    outcomes: Vec<ReplaceOutcome>,
}

impl FakeDialect {
    fn with_outcomes(outcomes: Vec<ReplaceOutcome>) -> Self {
        Self {
            ensure_ready_calls: 0,
            finish_replace_calls: 0,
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
        Ok(TableSchema::from_existing(&[]))
    }

    fn probe_and_fence(
        &mut self,
        _config: &RowStoreConfig<'_>,
        _run: &RunCopy,
    ) -> Result<Probe, Self::Error> {
        Ok(Probe {
            class: GuaranteeClass::Fenced,
            delivered: BTreeMap::new(),
            superseded_by: None,
        })
    }

    fn apply_batch(
        &mut self,
        _config: &RowStoreConfig<'_>,
        _batch: &Batch,
        _schema: &TableSchema,
        _prepared: &PreparedBatch<'_>,
    ) -> Result<Written, Self::Error> {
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
        FakeError(reason)
    }

    fn map_failure(&self, error: Self::Error) -> Failure {
        Failure::new(FailureKind::RejectedRecords, error.0)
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
