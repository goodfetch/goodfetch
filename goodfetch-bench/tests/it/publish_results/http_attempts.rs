//! HTTP attempt accounting across the release and publication readers.

use super::{
    CompileAxis, DocumentCacheState, ExecutionClass, FakeGitInspector, GuaranteeAxis,
    InvalidationState, IsoDate, Layer3TrialRecord, LifecycleKind, PublishRequest,
    ReleaseGateDecisionKind, ReleaseGateMode, VERSION_COMMIT, build_synthetic_run,
    evaluate_fixture_input, publish_run_with_git, recorded_workload, release_input, sample_host,
    setup_repo_competitors, write_announced_spider_and_crawlee, write_campaign_with_selection,
};
use crate::common::{capture_fixture_workload, fixture_warmups, plan_fixture_workloads};
use goodfetch_bench::publish::PublishedTrialSummary;
use goodfetch_bench::types::SiteTraffic;

fn no_reply(row: &mut Layer3TrialRecord) {
    row.verified_results = 0;
    row.same_work_ok = false;
    row.oracle_ok = false;
    row.failed_reason = Some("adapter exited without a result".into());
    let proof = row.provenance.as_mut().unwrap();
    proof.document_cache_state = None;
    let job = proof.workload.as_mut().unwrap();
    job.adapter_reported_success = None;
    job.adapter_reported_browser_launch = None;
    job.http_client = None;
    job.traffic = Some(SiteTraffic {
        peak_inflight: Some(0),
        ..SiteTraffic::default()
    });
}

fn failed_warmup(row: &mut Layer3TrialRecord) {
    row.invalidation = InvalidationState::InvalidatedOracle {
        reason: "worker limit differed during preparation".into(),
    };
    recorded_workload(row.provenance.as_mut().unwrap()).verified_warmups = 0;
}

fn measured_failure(row: &mut Layer3TrialRecord) {
    row.failed_reason = Some("failed after a valid warmup".into());
    row.verified_results = 0;
    recorded_workload(row.provenance.as_mut().unwrap()).adapter_reported_success = Some(false);
}

fn http_campaign(
    tmp: &std::path::Path,
) -> (
    PublishRequest,
    FakeGitInspector,
    super::CompetitiveReport,
    Vec<Layer3TrialRecord>,
) {
    let run = tmp.join("run");
    let root = tmp.join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    write_announced_spider_and_crawlee(&root);
    let (mut report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        20,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut warm = trials
        .iter()
        .find(|r| r.family == "raw" && r.key.allocator.as_deref() == Some("jemalloc"))
        .unwrap()
        .clone();
    let plan = report.claims_manifest.as_mut().unwrap();
    for row in trials.iter_mut().filter(|r| r.family == "raw") {
        row.lifecycle = LifecycleKind::Cold;
    }
    for key in plan
        .planned_blocks
        .iter_mut()
        .filter(|k| k.family.as_deref() == Some("raw"))
    {
        key.lifecycle = LifecycleKind::Cold;
    }
    plan_fixture_workloads(&mut trials, plan);

    warm.key.attempt_id = "warm-default".into();
    warm.key.guarantee_axis = GuaranteeAxis::Default;
    warm.key.settings_profile = Some("descriptive/default".into());
    warm.window_ms = 500.0;
    warm.wall_ms = 500.0;
    warm.usage.wall_seconds = 0.5;
    assert!(capture_fixture_workload(&mut warm));
    trials.push(warm);
    report
        .axes
        .push((CompileAxis::Peak, GuaranteeAxis::Default));
    report.warmup_iterations_discarded = fixture_warmups(&trials);
    report.total_trial_records = trials.len();
    (PublishRequest::new(run, root), git, report, trials)
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::cold_exit(GuaranteeAxis::Matched, no_reply, 19, 19_000, 18.19, true, Some(("rival_trial_failure", false)))]
#[case::cold_timeout(GuaranteeAxis::Matched, |r: &mut Layer3TrialRecord| { no_reply(r); r.timed_out = true; }, 19, 19_000, 18.19, true, Some(("rival_delivery_failure", true)))]
#[case::cold_success(GuaranteeAxis::Matched, |_: &mut Layer3TrialRecord| {}, 20, 20_000, 18.19, true, None)]
#[case::failed_warmup(GuaranteeAxis::Default, failed_warmup, 0, 0, 0.5, false, None)]
#[case::unreported_warmup(GuaranteeAxis::Default, |r: &mut Layer3TrialRecord| {
    recorded_workload(r.provenance.as_mut().unwrap()).verified_warmups = 0;
}, 0, 0, 0.5, false, None)]
#[case::measured_failure(GuaranteeAxis::Default, measured_failure, 0, 0, 0.5, true, None)]
#[case::valid_warmup(GuaranteeAxis::Default, |_: &mut Layer3TrialRecord| {}, 1, 1_000, 0.5, true, None)]
fn publication_preserves_http_attempts_and_charges_the_full_window(
    #[case] axis: GuaranteeAxis,
    #[case] outcome: fn(&mut Layer3TrialRecord),
    #[case] completed: usize,
    #[case] credit: u64,
    #[case] seconds: f64,
    #[case] eligible_estimate: bool,
    #[case] rival_failure: Option<(&str, bool)>,
) {
    let tmp = tempfile::tempdir().unwrap();
    let (mut request, git, report, mut trials) = http_campaign(tmp.path());
    let selection = git.selection(VERSION_COMMIT, &trials);
    let row = trials
        .iter_mut()
        .find(|r| r.key.allocator.as_deref() == Some("jemalloc") && r.key.guarantee_axis == axis)
        .unwrap();
    outcome(row);
    let changed = row.clone();
    write_campaign_with_selection(&request.run_dir, &report, &trials, &selection);

    request.version = Some("0.2.0".into());
    request.publish_date = Some(IsoDate::parse("2026-12-20").unwrap());
    let published = publish_run_with_git(&request, &git).unwrap();
    let cell = published
        .summary
        .cells
        .iter()
        .find(|c| c.allocator.as_deref() == Some("jemalloc") && c.guarantee_axis == axis)
        .unwrap();
    let view = cell.views.as_ref().unwrap();
    assert_eq!(view.blocks_completed, completed);
    assert_eq!(view.view1_raw.verified_results, credit);
    assert!((view.view1_raw.true_window_seconds - seconds).abs() < 1e-10);
    assert_eq!(cell.completion_ci95.is_some(), eligible_estimate);
    assert_eq!(view.invalidation.is_valid(), eligible_estimate);
    let saved: PublishedTrialSummary =
        serde_json::from_slice(&std::fs::read(published.compare_dir.join("trials.json")).unwrap())
            .unwrap();
    let kept = saved
        .published_trials
        .iter()
        .find(|r| r.key == changed.key)
        .unwrap();
    assert_eq!(kept.verified_results, changed.verified_results);
    assert_eq!(kept.invalidation, changed.invalidation);
    assert_eq!(kept.failed_reason, changed.failed_reason);
    assert_eq!(kept.same_work_ok, changed.same_work_ok);
    assert_eq!(kept.oracle_ok, changed.oracle_ok);
    assert_eq!(
        kept.provenance.as_ref().unwrap().workload,
        changed.provenance.as_ref().unwrap().workload
    );
    let gate = evaluate_fixture_input(&release_input(&report, &trials), ReleaseGateMode::Release);
    assert_eq!(
        gate.decision,
        ReleaseGateDecisionKind::Pass,
        "{:?}",
        gate.blocking_reasons
    );
    let failures = gate
        .rival_failures
        .iter()
        .map(|r| (r.kind.as_str(), r.eligible_for_ranking))
        .collect::<Vec<_>>();
    assert_eq!(failures, rival_failure.as_slice());
    if !eligible_estimate {
        let markdown = std::fs::read_to_string(published.compare_dir.join("report.md")).unwrap();
        let columns: Vec<_> = markdown
            .lines()
            .find(|line| line.starts_with("| raw |") && line.contains("descriptive/default"))
            .unwrap()
            .split('|')
            .map(str::trim)
            .collect();
        assert_eq!(&columns[12..=15], &["—", "—", "—", "—"]);
        assert!(columns[23].split(" · ").any(|s| s == "invalidated_oracle"));
    }
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::unobserved_log(|r: &mut Layer3TrialRecord| recorded_workload(r.provenance.as_mut().unwrap()).traffic = None)]
#[case::observed_traffic(|r: &mut Layer3TrialRecord| {
    let proof = r.provenance.as_mut().unwrap();
    recorded_workload(proof).traffic.as_mut().unwrap().total_requests = 1;
})]
#[case::reported_launch(|r: &mut Layer3TrialRecord| recorded_workload(r.provenance.as_mut().unwrap()).adapter_reported_browser_launch = Some(true))]
#[case::reported_failure(|r: &mut Layer3TrialRecord| {
    recorded_workload(r.provenance.as_mut().unwrap()).adapter_reported_success = Some(false);
})]
#[case::reported_success(|r: &mut Layer3TrialRecord| recorded_workload(r.provenance.as_mut().unwrap()).adapter_reported_success = Some(true))]
#[case::reported_client(|r: &mut Layer3TrialRecord| {
    let proof = r.provenance.as_mut().unwrap();
    recorded_workload(proof).http_client = crate::common::fixture_client("raw", 1, 30_000);
})]
#[case::wrong_executable_cache(|r: &mut Layer3TrialRecord| {
    r.provenance.as_mut().unwrap().requested_executable_cache = Some(goodfetch_bench::types::PageCacheMode::Warm);
})]
#[case::reported_cache(|r: &mut Layer3TrialRecord| r.provenance.as_mut().unwrap().document_cache_state = Some(DocumentCacheState::Cold))]
#[case::credited(|r: &mut Layer3TrialRecord| r.verified_results = 1)]
#[case::without_time(|r: &mut Layer3TrialRecord| r.window_ms = 0.0)]
#[case::orphan(|r: &mut Layer3TrialRecord| r.surviving_children = 1)]
#[case::ineligible(|r: &mut Layer3TrialRecord| r.witness_eligibility = goodfetch_bench::types::WitnessEligibility::Ineligible { reason: "missing proof".into() })]
fn failed_cold_attempt_does_not_hide_unwitnessed_work_or_unequal_caches(
    #[case] change: fn(&mut Layer3TrialRecord),
) {
    use goodfetch_bench::types::ProvenanceViolationKind;
    use goodfetch_bench::views::audit_trials_provenance;

    let cold = |arm: &str| {
        let mut row = super::TrialBuilder::new("raw", arm, arm, 0)
            .task("primary")
            .build();
        row.lifecycle = LifecycleKind::Cold;
        assert!(capture_fixture_workload(&mut row));
        row
    };
    let mut rival = cold("colly");
    no_reply(&mut rival);
    change(&mut rival);
    let audit =
        audit_trials_provenance(&[cold("foxhound"), rival], ExecutionClass::StrictExclusive);
    assert!(
        audit
            .violations
            .iter()
            .any(|issue| issue.kind == ProvenanceViolationKind::MixedCacheStates)
    );
}
