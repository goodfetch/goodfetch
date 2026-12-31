use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::needs_you::NeedsYouItem;
use goodfetch_protocol::run::{
    Lifecycle, Presence, RUN_LIST_REPORT_LIMIT, RunId, RunIndexRow, RunKind, RunList, Tags,
};
use serde_json::{Map, json};

use super::batch::InspectBatchState;
use super::{
    InspectRunOutcome, InspectRunsOptions, SelectionCancel, dedup_run_ids, inspect_runs_with,
    sort_needs_you_items,
};

fn item(id: &str, secs: u64, nanos: u32) -> NeedsYouItem {
    NeedsYouItem {
        id: id.to_owned(),
        kind: "run_stopped_by_limit".to_owned(),
        since: UNIX_EPOCH + Duration::new(secs, nanos),
        run: None,
        schedule: None,
        summary: format!("item {id}"),
        actions: Vec::new(),
        details: Map::new(),
    }
}

#[test]
fn sort_needs_you_items_orders_by_parsed_time_then_id() {
    let items = vec![
        item("b", 1_700_000_010, 0),
        item("a", 1_700_000_010, 0),
        item("late-subsec", 1_700_000_005, 500_000_000),
        item("early-subsec", 1_700_000_005, 50_000_000),
    ];
    let ordered = sort_needs_you_items(&items);
    let ids: Vec<&str> = ordered.iter().map(|entry| entry.id.as_str()).collect();
    assert_eq!(ids, vec!["early-subsec", "late-subsec", "a", "b"]);
}

#[test]
fn selection_cancel_signals_and_wakes() {
    goodfetch_test_support::runtime().block_on(async {
        let cancel = SelectionCancel::new();
        assert!(!cancel.is_cancelled());
        let cloned = cancel.clone();
        tokio::join!(cloned.wait(), async {
            tokio::task::yield_now().await;
            cancel.cancel();
        });
        assert!(cancel.is_cancelled());
    });
}

#[test]
fn duplicate_run_ids_in_inspect_both_resolve_to_row() {
    let run_id = RunId::parse("run-dup").unwrap();
    let row = RunIndexRow {
        run_id: run_id.clone(),
        location: "runs/run-dup".to_owned(),
        kind: RunKind::Collie,
        needs: Product::Collie,
        tags: Tags::default(),
        lifecycle: Lifecycle::Running,
        verdict: None,
        completeness: None,
        started_at: SystemTime::UNIX_EPOCH,
        ended_at: None,
        owner: None,
        presence: Presence::Present,
        progress_message: None,
        stop_reason: None,
        replayed: false,
        run_instance: None,
    };
    assert_eq!(row.presence, Presence::Present);
    let input = [run_id.clone(), run_id.clone()];
    let unique = dedup_run_ids(&input);
    assert_eq!(unique.len(), 1);
    let mut state = InspectBatchState::new(unique.len());
    let listed = crate::answer::Answer::from_parts(
        RunList {
            runs: vec![row],
            reports: BTreeMap::new(),
        },
        json!({}),
    );
    assert!(state.record_batch_result(&unique, &unique, false, None, Ok(listed)));
    let outcomes = state.finish(&input);
    assert_eq!(outcomes.len(), 2);
    assert!(
        outcomes
            .iter()
            .all(|outcome| matches!(outcome, InspectRunOutcome::Inspected { .. }))
    );
}

#[test]
fn inspect_runs_with_cancels_between_batches_without_sending_batch_2() {
    struct CancelOnDrop(Option<SelectionCancel>);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            if let Some(cancel) = self.0.take() {
                cancel.cancel();
            }
        }
    }

    let mut input = Vec::with_capacity(RUN_LIST_REPORT_LIMIT + 4);
    for i in 0..(RUN_LIST_REPORT_LIMIT + 4) {
        input.push(RunId::parse(&format!("run-{i:03}")).unwrap());
    }
    let cancel = SelectionCancel::new();
    let cancel_after_first = cancel.clone();
    let mut batches_sent = 0usize;

    let outcomes = goodfetch_test_support::runtime().block_on(inspect_runs_with(
        &input,
        InspectRunsOptions::new()
            .include_report(true)
            .cancel(cancel),
        |params| {
            batches_sent += 1;
            assert!(params.include_report);
            assert_eq!(params.run_ids.len(), RUN_LIST_REPORT_LIMIT);
            let runs = params
                .run_ids
                .iter()
                .map(|run_id| RunIndexRow {
                    run_id: run_id.clone(),
                    location: format!("runs/{run_id}"),
                    kind: RunKind::Collie,
                    needs: Product::Collie,
                    tags: Tags::default(),
                    lifecycle: Lifecycle::Running,
                    verdict: None,
                    completeness: None,
                    started_at: SystemTime::UNIX_EPOCH,
                    ended_at: None,
                    owner: None,
                    presence: Presence::Present,
                    progress_message: None,
                    stop_reason: None,
                    replayed: false,
                    run_instance: None,
                })
                .collect();
            let guard = CancelOnDrop(Some(cancel_after_first.clone()));
            async move {
                let _guard = guard;
                Ok(crate::answer::Answer::from_parts(
                    RunList {
                        runs,
                        reports: BTreeMap::new(),
                    },
                    json!({}),
                ))
            }
        },
    ));

    assert_eq!(
        batches_sent, 1,
        "cancel between batches must not send batch 2"
    );
    assert_eq!(outcomes.len(), RUN_LIST_REPORT_LIMIT + 4);
    assert!(matches!(&outcomes[0], InspectRunOutcome::Inspected { .. }));
    assert!(matches!(
        &outcomes[RUN_LIST_REPORT_LIMIT - 1],
        InspectRunOutcome::Inspected { .. }
    ));
    assert!(
        outcomes[RUN_LIST_REPORT_LIMIT..]
            .iter()
            .all(|outcome| matches!(outcome, InspectRunOutcome::Cancelled { .. }))
    );
}
