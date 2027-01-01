//! A validated block belongs to one invocation. Replacing it leaves a full audit trail.

use super::{
    ExecutionClass, FakeGitInspector, Layer3TrialRecord, PublishError, PublishRequest,
    RedoInvalidationReason, ReleaseGateMode, VERSION_COMMIT, apply_interleaved_redo,
    build_synthetic_run, evaluate_release_gate_input, publish_run_with_git, release_input,
    sample_host, setup_repo_competitors, write_campaign,
};
use goodfetch_bench::trial_schema::{parse_ndjson, serialize_ndjson};

fn replaced_block(trials: &[Layer3TrialRecord]) -> Vec<Layer3TrialRecord> {
    let mut batch = trials
        .iter()
        .filter(|row| row.family == "polite" && row.key.block == 0)
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(batch.len(), 2);
    for row in &mut batch {
        "redo-one".clone_into(&mut row.key.run_id);
        row.key.attempt_id.push_str("-redo1");
    }
    apply_interleaved_redo(
        trials,
        &batch,
        "2026-12-10T00:00:00Z",
        4831,
        Some(RedoInvalidationReason::InfrastructureFault),
    )
    .unwrap()
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::opponents_from_different_invocations("splice")]
#[case::nested_previous("nested")]
#[case::product_swap("product")]
#[case::rival_rename("rival")]
#[case::unidentified_invocation("anonymous")]
#[case::one_opponent_not_replaced("partial")]
#[case::archived_task_removed("truncated")]
#[case::archived_allocator_changed("variant")]
#[case::archived_reason_mismatch("reason")]
#[case::archived_at_missing("timestamp")]
#[case::wrong_generation("gap")]
#[case::missing_seed("missing-seed")]
#[case::split_seed("seed")]
#[case::generation_reuses_invocation("same-invocation")]
#[case::different_replacement_invocations("split-run")]
#[case::historical_rows_marked_active("active-history")]
fn claims_cannot_mix_independent_runs_or_partial_replacements(#[case] corruption: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (mut report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let index = trials
        .iter()
        .position(|row| row.family == "polite" && row.key.block == 0)
        .unwrap();
    match corruption {
        "splice" => trials[index].key.run_id.push_str("-elsewhere"),
        "nested" => trials
            .iter_mut()
            .filter(|row| row.key.arm == "collie")
            .for_each(|row| row.key.arm = "collie@previous@previous".to_owned()),
        "product" => trials
            .iter_mut()
            .filter(|row| row.key.arm == "foxhound")
            .for_each(|row| row.product = "collie".to_owned()),
        "rival" => trials
            .iter_mut()
            .filter(|row| row.key.arm == "spider")
            .for_each(|row| row.product = "scrapy".to_owned()),
        "anonymous" => trials[index].key.run_id = " ".to_owned(),
        _ => {
            let other = trials.len();
            let original = trials[index].clone();
            trials = replaced_block(&trials);
            match corruption {
                "partial" => {
                    trials.remove(other);
                    trials[index] = original;
                }
                "truncated" => {
                    trials.remove(index);
                }
                "variant" => trials[index].key.allocator = Some("other".to_owned()),
                "reason" => {
                    trials[index].redo_reason = Some(RedoInvalidationReason::HostInvalidated);
                }
                "timestamp" => trials[index].archived_at_utc = None,
                "gap" => trials[other..]
                    .iter_mut()
                    .for_each(|row| row.redo_generation = 2),
                "missing-seed" => trials[other..]
                    .iter_mut()
                    .for_each(|row| row.redo_seed = None),
                "seed" => trials[other].redo_seed = Some(4832),
                "same-invocation" => trials[other..]
                    .iter_mut()
                    .for_each(|row| row.key.run_id.clone_from(&original.key.run_id)),
                "split-run" => trials[other].key.run_id = "unrelated".to_owned(),
                "active-history" => trials[index].archived = false,
                _ => unreachable!(),
            }
        }
    }
    report.total_trial_records = trials.len();
    write_campaign(&run, &report, &trials);
    let mut req = PublishRequest::new(run, root);
    req.version = Some("0.2.0".to_owned());
    assert!(
        parse_ndjson(&serialize_ndjson(&trials).unwrap()).is_err(),
        "{corruption} accepted by reader"
    );
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::InvalidRunData { .. })
    ));
    let gate =
        evaluate_release_gate_input(&release_input(&report, &trials), ReleaseGateMode::Release);
    assert!(
        gate.blocking_reasons
            .iter()
            .any(|r| r.kind == "invalid_trial_history"),
        "{corruption}"
    );
    assert_eq!(gate.standings, []);
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::window("window")]
#[case::wall("wall")]
#[case::measured_duration("elapsed")]
#[case::false_delivery("false-success")]
#[case::nonexclusive("dev")]
#[case::no_execution_class("unknown")]
fn observed_job_boundaries_and_host_isolation_are_mandatory(#[case] mismatch: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let row = trials
        .iter_mut()
        .find(|r| r.family == "polite" && r.key.arm == "crawlee-js")
        .unwrap();
    match mismatch {
        "window" => row.window_ms = 1.0,
        "wall" => row.wall_ms = 1.0,
        "elapsed" => row.usage.wall_seconds = 0.001,
        "false-success" => {
            row.false_success_count = 1;
            assert!(row.is_failed_or_disqualified());
            assert!(!row.is_verified_delivery());
        }
        "dev" | "unknown" => {
            row.provenance.as_mut().unwrap().execution_class =
                (mismatch == "dev").then_some(ExecutionClass::DevIsolated);
        }
        _ => unreachable!(),
    }
    write_campaign(&run, &report, &trials);
    let mut req = PublishRequest::new(run, root);
    req.version = Some("0.2.0".to_owned());
    let Err(err) = publish_run_with_git(&req, &git) else {
        panic!("accepted {mismatch}");
    };
    let gate =
        evaluate_release_gate_input(&release_input(&report, &trials), ReleaseGateMode::Release);
    assert_eq!(gate.standings, []);
    if matches!(mismatch, "dev" | "unknown") {
        assert!(
            matches!(err, PublishError::InvalidProvenance { .. }),
            "{err}"
        );
        assert!(
            gate.blocking_reasons
                .iter()
                .any(|r| r.kind == "provenance_execution_class")
        );
    } else {
        assert!(
            matches!(err, PublishError::InvalidClaimsEvidence { .. }),
            "{err}"
        );
        assert!(gate.blocking_reasons.iter().any(|r| r.kind
            == if mismatch == "false-success" {
                "invalid_claims_manifest"
            } else {
                "view_aggregation_failed"
            }));
    }
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::cold_failure(false)]
#[case::reported_launch(true)]
fn a_failed_rival_needs_sandbox_evidence_only_if_the_browser_started(#[case] launched: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let row = trials
        .iter_mut()
        .find(|r| r.family == "browser" && r.key.arm == "playwright")
        .unwrap();
    row.timed_out = true;
    row.verified_results = 0;
    row.same_work_ok = false;
    row.oracle_ok = false;
    row.failed_reason = Some("adapter timeout".into());
    row.rendered_lifetime = None;
    let proof = row.provenance.as_mut().unwrap();
    proof.observed_browser_sandbox = None;
    let work = proof.workload.as_mut().unwrap();
    work.traffic = None;
    work.adapter_reported_success = None;
    work.adapter_reported_browser_launch = launched.then_some(true);
    write_campaign(&run, &report, &trials);
    let mut req = PublishRequest::new(run, root);
    req.version = Some("0.2.0".to_owned());
    let published = publish_run_with_git(&req, &git);
    let gate =
        evaluate_release_gate_input(&release_input(&report, &trials), ReleaseGateMode::Release);
    if launched {
        assert!(published.is_err());
        assert!(
            gate.blocking_reasons
                .iter()
                .any(|r| r.kind == "provenance_mismatched_browser_sandbox")
        );
    } else {
        published.expect("a rival failure must count against reliability");
        assert!(
            !gate
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "provenance_mismatched_browser_sandbox")
        );
        assert!(gate.standings.iter().any(|s| s.rival_arm == "playwright"));
    }
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::candidate("collie", 19, 20)]
#[case::rival("playwright", 20, 19)]
fn a_timeout_with_no_launch_or_delivery_counts_only_against_completion(
    #[case] arm: &str,
    #[case] candidate: usize,
    #[case] rival: usize,
) {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    super::write_announced_spider_and_crawlee(&root);
    let (report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        20,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let row = trials
        .iter_mut()
        .find(|r| r.family == "browser" && r.key.arm == arm)
        .unwrap();
    row.timed_out = true;
    row.verified_results = 0;
    row.same_work_ok = false;
    row.oracle_ok = false;
    row.failed_reason = Some("adapter timeout".into());
    row.rendered_lifetime = None;
    let proof = row.provenance.as_mut().unwrap();
    proof.observed_browser_sandbox = None;
    let work = proof.workload.as_mut().unwrap();
    work.traffic = None;
    work.adapter_reported_success = None;
    work.adapter_reported_browser_launch = None;
    write_campaign(&run, &report, &trials);
    let mut req = PublishRequest::new(run, root);
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(super::IsoDate::parse("2026-12-20").unwrap());
    let published = publish_run_with_git(&req, &git)
        .expect("retain the incomplete block")
        .summary;
    let view = published
        .cells
        .iter()
        .find(|c| c.family == "browser" && c.arm == arm)
        .unwrap()
        .views
        .as_ref()
        .unwrap();
    assert_eq!((view.blocks_completed, view.blocks_total), (19, 20));
    assert_eq!(view.view1_raw.verified_results, 19);
    assert!((view.view1_raw.true_window_seconds - 18.0).abs() < 1e-10);
    let ranking = published
        .best_rival_conclusions
        .iter()
        .find(|s| s.family == "browser")
        .unwrap();
    assert!(
        ranking
            .eligible_rivals
            .iter()
            .any(|r| r.starts_with("playwright")),
        "{ranking:?}"
    );
    let gate =
        evaluate_release_gate_input(&release_input(&report, &trials), ReleaseGateMode::Release);
    assert!(
        !gate
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "product_correctness_failure")
    );
    let st = gate
        .standings
        .iter()
        .find(|s| s.rival_arm == "playwright")
        .unwrap();
    assert_eq!(
        (st.candidate_blocks_ok, st.rival_blocks_ok),
        (candidate, rival)
    );
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::control("w8-antibot", "stock-headful-chrome", "playwright", true)]
#[case::guard("collie", "playwright-guard-off", "playwright", true)]
#[case::false_control("browser", "stock-headful-chrome", "playwright", false)]
#[case::false_guard("browser", "playwright-guard-off", "playwright", false)]
#[case::invented("collie", "spider-guard-off", "spider", false)]
#[case::foreign("collie", "playwright-guard-off", "puppeteer", false)]
fn descriptive_control_rows_are_bound_to_their_own_runner_and_scenario(
    #[case] family: &str,
    #[case] arm: &str,
    #[case] product: &str,
    #[case] valid: bool,
) {
    let mut row = super::TrialBuilder::new(family, product, arm, 0).build();
    row.key.settings_profile = Some("descriptive/matched".into());
    let json = serialize_ndjson(&[row]).unwrap();
    let result = parse_ndjson(&json);
    assert_eq!(
        result.is_ok(),
        valid,
        "{arm} with {product} on {family}: {result:?}"
    );
}
