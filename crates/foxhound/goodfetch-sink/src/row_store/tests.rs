//! Unit tests for the shared [`RowStoreSink`] driver's single
//! `finish_replacement` orchestration seam reserved for `#4869` (ADRs 0026
//! and 0129; issue #5166).

use std::collections::BTreeMap;

use goodfetch_protocol::foxhound::sink::{SinkSchema, WriteMode};
use rstest::rstest;

use super::{ReplaceOutcome, RowStoreConfig, RowStoreDialect, RowStoreSink, conflict_key_digest};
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
    reject_probe: bool,
    ensure_ready_calls: usize,
    load_schema_calls: usize,
    apply_batch_calls: usize,
    finish_replace_calls: usize,
    drift_remaining: usize,
    superseded_by: Option<u64>,
    loaded_columns: Vec<(String, crate::schema::ColumnType)>,
    outcomes: Vec<ReplaceOutcome>,
}

impl FakeDialect {
    fn with_outcomes(outcomes: Vec<ReplaceOutcome>) -> Self {
        Self {
            reject_probe: false,
            ensure_ready_calls: 0,
            load_schema_calls: 0,
            apply_batch_calls: 0,
            finish_replace_calls: 0,
            drift_remaining: 0,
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
        if self.reject_probe {
            return Err(FakeError {
                reason: "probe refused".to_owned(),
                schema_drift: false,
            });
        }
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
        if self.drift_remaining > 0 {
            self.drift_remaining -= 1;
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
    // A retry can copy zero rows after the first swap committed.
    assert_eq!(swapped_sink.finish(&run).unwrap(), Written::Delivered);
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
    dialect.drift_remaining = 1;
    let mut sink = RowStoreSink::from_dialect(
        dialect,
        "items".to_owned(),
        WriteMode::Append,
        SinkSchema::default(),
    );
    let ad_hoc = copy("", 0);
    assert_eq!(sink.probe(&ad_hoc).unwrap().class, GuaranteeClass::Fenced);
    assert_eq!(
        sink.reprobe(&ad_hoc).unwrap(),
        ProbeOutcome::Ready(GuaranteeClass::Fenced)
    );
    sink.target_and_dialect_mut().1.reject_probe = true;
    assert!(sink.probe(&ad_hoc).is_err());
    assert!(sink.reprobe(&ad_hoc).is_err());
    sink.target_and_dialect_mut().1.reject_probe = false;
    assert_eq!(sink.dialect().ensure_ready_calls, 0);
    assert_eq!(sink.dialect().load_schema_calls, 0);

    let run = copy("run-drift", 1);
    assert!(sink.probe(&run).unwrap().superseded_by.is_none());
    assert_eq!(sink.dialect().load_schema_calls, 1);
    assert!(sink.probe(&run).unwrap().superseded_by.is_none());
    assert_eq!(sink.dialect().load_schema_calls, 2);

    assert_eq!(
        sink.reprobe(&run).unwrap(),
        ProbeOutcome::Ready(GuaranteeClass::Fenced)
    );
    assert_eq!(sink.dialect().load_schema_calls, 2);

    sink.target_and_dialect_mut().1.superseded_by = Some(4);
    assert_eq!(sink.probe(&run).unwrap().superseded_by, Some(4));
    assert_eq!(
        sink.reprobe(&run).unwrap(),
        ProbeOutcome::Superseded { run_epoch: 4 }
    );
    assert_eq!(sink.dialect().load_schema_calls, 2);
    sink.target_and_dialect_mut().1.superseded_by = None;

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

#[test]
fn conflict_key_digest_enforces_domain_tag_length_framing_and_mode_separation() {
    use sha2::{Digest as _, Sha256};

    // 1. Domain tag `"gf-key-v1"` separates digests from untagged or differently tagged SHA-256.
    let d_upsert = conflict_key_digest(WriteMode::Upsert, "run-1", "products", r#"["sku-1"]"#);
    let untagged: [u8; 32] = {
        let mut h = Sha256::new();
        h.update(2_u64.to_le_bytes());
        h.update((b"products".len() as u64).to_le_bytes());
        h.update(b"products");
        h.update((br#"["sku-1"]"#.len() as u64).to_le_bytes());
        h.update(br#"["sku-1"]"#);
        h.finalize().into()
    };
    assert_ne!(
        d_upsert, untagged,
        "conflict_key_digest must include explicit domain tag"
    );
    let other_domain: [u8; 32] = {
        let mut h = Sha256::new();
        h.update(b"gf-key-v2");
        h.update(2_u64.to_le_bytes());
        h.update((b"products".len() as u64).to_le_bytes());
        h.update(b"products");
        h.update((br#"["sku-1"]"#.len() as u64).to_le_bytes());
        h.update(br#"["sku-1"]"#);
        h.finalize().into()
    };
    assert_ne!(
        d_upsert, other_domain,
        "conflict_key_digest must pin domain tag gf-key-v1"
    );

    // 2. Length-prefixed framing prevents concatenation collisions across segments.
    assert_ne!(
        conflict_key_digest(WriteMode::Upsert, "run-1", "a", "bc"),
        conflict_key_digest(WriteMode::Upsert, "run-1", "ab", "c"),
        "2-tuple framing must distinguish (\"a\", \"bc\") from (\"ab\", \"c\")"
    );
    assert_ne!(
        conflict_key_digest(WriteMode::Replace, "a", "b", "cd"),
        conflict_key_digest(WriteMode::Replace, "a", "bc", "d"),
        "3-tuple framing must distinguish (\"a\", \"b\", \"cd\") from (\"a\", \"bc\", \"d\")"
    );
    assert_ne!(
        conflict_key_digest(WriteMode::Replace, "a", "bc", "d"),
        conflict_key_digest(WriteMode::Replace, "ab", "c", "d"),
        "3-tuple framing must distinguish (\"a\", \"bc\", \"d\") from (\"ab\", \"c\", \"d\")"
    );

    // 3. 2-tuple modes (Upsert/InsertOnly/History) share identity independent of run_id,
    //    while 3-tuple Replace staging separates by run_id and never collides with 2-tuple modes.
    assert_eq!(
        d_upsert,
        conflict_key_digest(WriteMode::Upsert, "run-2", "products", r#"["sku-1"]"#),
        "Upsert digest must be independent of run_id"
    );
    assert_eq!(
        d_upsert,
        conflict_key_digest(WriteMode::InsertOnly, "run-2", "products", r#"["sku-1"]"#),
        "InsertOnly digest must match Upsert 2-tuple identity"
    );
    assert_eq!(
        d_upsert,
        conflict_key_digest(WriteMode::History, "run-2", "products", r#"["sku-1"]"#),
        "History digest must match Upsert 2-tuple identity"
    );
    let d_replace_r1 = conflict_key_digest(WriteMode::Replace, "run-1", "products", r#"["sku-1"]"#);
    let d_replace_r2 = conflict_key_digest(WriteMode::Replace, "run-2", "products", r#"["sku-1"]"#);
    assert_ne!(
        d_replace_r1, d_upsert,
        "Replace 3-tuple digest must separate from 2-tuple keyed modes"
    );
    assert_ne!(
        conflict_key_digest(WriteMode::Replace, "", "products", r#"["sku-1"]"#),
        conflict_key_digest(WriteMode::Upsert, "", "products", r#"["sku-1"]"#),
        "Replace 3-tuple digest must separate from 2-tuple modes even with empty run_id"
    );
    assert_ne!(
        d_replace_r1, d_replace_r2,
        "Replace staging digest must isolate distinct run_ids"
    );

    // 4. Long keys sharing >512-byte common prefix yield distinct digests.
    let shared_prefix = "p".repeat(600);
    let key_a = format!(r#"["{shared_prefix}-a"]"#);
    let key_b = format!(r#"["{shared_prefix}-b"]"#);
    assert_ne!(
        conflict_key_digest(WriteMode::Upsert, "run-1", "products", &key_a),
        conflict_key_digest(WriteMode::Upsert, "run-1", "products", &key_b),
    );
}

#[test]
fn row_store_primitives_return_failure_directly_after_schema_drift_retry_budget() {
    use crate::contract::Delivered;
    use serde_json::json;

    let mut keyed_sink = RowStoreSink::from_dialect(
        FakeDialect::with_outcomes(vec![]),
        "items".to_owned(),
        WriteMode::Upsert,
        SinkSchema::default(),
    );
    let run = copy("run-direct-failure", 1);
    let keyless_batch = Batch {
        run: run.clone(),
        dataset: "products".to_owned(),
        declared_schema: None,
        records: [Delivered::new(
            "run-direct-failure",
            "out",
            "products",
            1,
            std::time::SystemTime::UNIX_EPOCH,
            json!({ "sku": "no-key" }),
        )]
        .into(),
    };
    let failure: Failure = keyed_sink.write(&keyless_batch).unwrap_err();
    assert_eq!(failure.kind(), FailureKind::RejectedRecords);

    let mut drifting_dialect = FakeDialect::with_outcomes(vec![]);
    drifting_dialect.drift_remaining = 2;
    let mut drifting_sink = RowStoreSink::from_dialect(
        drifting_dialect,
        "items".to_owned(),
        WriteMode::Append,
        SinkSchema::default(),
    );
    let _ = drifting_sink.probe(&run).unwrap();
    let drift_failure: Failure = drifting_sink.write(&keyless_batch).unwrap_err();
    assert_eq!(drift_failure.kind(), FailureKind::Transient);
    assert_eq!(drifting_sink.dialect().apply_batch_calls, 2);
    assert_eq!(drifting_sink.dialect().load_schema_calls, 2);
}
