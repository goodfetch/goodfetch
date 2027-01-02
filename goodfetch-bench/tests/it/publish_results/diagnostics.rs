//! Browser deliveries and comparable results in whole-run reports.

use super::{
    ExecutionClass, FakeGitInspector, IsoDate, Layer3TrialRecord, PublishRequest, VERSION_COMMIT,
    build_synthetic_run, make_trial, publish_run_with_git, sample_host, setup_repo_competitors,
    write_campaign_with_selection,
};
use crate::common::{capture_fixture_workload, write_review_windows};
use goodfetch_bench::types::{SandboxCondition, WitnessEligibility};
use goodfetch_bench::views::FeasibilityStatus;

fn browser_campaign(
    tmp: &std::path::Path,
) -> (
    PublishRequest,
    FakeGitInspector,
    super::CompetitiveReport,
    Layer3TrialRecord,
) {
    let run = tmp.join("run");
    let root = tmp.join("repo");
    let registry = FakeGitInspector::standard().with_competitor(
        VERSION_COMMIT,
        "camoufox",
        include_str!("../../../competitors/camoufox/competitor.toml"),
        "uv.lock",
        "[[package]]\nname = \"camoufox\"\nversion = \"0.5.9\"\n",
    );
    let git = setup_repo_competitors(&root, registry, VERSION_COMMIT);
    write_review_windows(&root, &git, VERSION_COMMIT, &["camoufox"], "2026-11-01");
    let mut host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
    host.soft
        .pinned_versions
        .insert("camoufox".into(), "0.5.9".into());
    let (mut report, _) = build_synthetic_run(&run, VERSION_COMMIT, 1, host, true);
    report.claims_manifest = None;
    report.total_trial_records = 1;
    report.warmup_iterations_discarded = 0;
    let mut row = make_trial(
        VERSION_COMMIT,
        "browser",
        "camoufox",
        "0.5.9",
        0,
        500.0,
        0,
        false,
    );
    assert!(capture_fixture_workload(&mut row));
    row.key.settings_profile = Some("descriptive/matched".into());
    row.witness_eligibility = WitnessEligibility::Ineligible {
        reason: "different browser sandbox".into(),
    };
    let life = row.rendered_lifetime.as_mut().unwrap();
    life.sandbox = SandboxCondition::Unknown;
    life.chrome_version = None;
    let proof = row.provenance.as_mut().unwrap();
    proof.observed_browser_sandbox = Some(SandboxCondition::Unknown);
    proof.descriptive_reason = Some("different browser engine".into());
    let job = proof.workload.as_mut().unwrap();
    job.inputs.controls.remove("expected_chrome_version");
    row.key.workload_digest = job.inputs.comparison_digest(
        &row.family,
        1,
        row.key.concurrency,
        row.network_profile,
        row.lifecycle,
        row.key.guarantee_axis,
    );
    let mut request = PublishRequest::new(run, root);
    request.version = Some("0.2.0".into());
    request.publish_date = Some(IsoDate::parse("2026-12-20").unwrap());
    (request, git, report, row)
}

/// Covers: story:2-20, story:2-22
#[test]
fn published_browser_delivery_has_no_comparison_credit() {
    let tmp = tempfile::tempdir().unwrap();
    let (request, git, report, row) = browser_campaign(tmp.path());
    let trials = [row];
    let selection = git.selection(VERSION_COMMIT, &trials);
    write_campaign_with_selection(&request.run_dir, &report, &trials, &selection);

    let published = publish_run_with_git(&request, &git).unwrap();

    let summary = &published.summary;
    let view = summary.cells[0].views.as_ref().unwrap();
    assert_eq!(view.view1_raw.verified_results, 0);
    assert_eq!(view.blocks_completed, 0);
    let observed = view.descriptive_delivery.as_ref().unwrap();
    assert_eq!(observed.delivered_results, 1);
    assert!(summary.standings.is_empty() && summary.claims.is_empty());
    assert_eq!(summary.best_rival_conclusions, []);
    assert_eq!(summary.pareto_frontier_conclusions, []);
    let markdown = std::fs::read_to_string(published.compare_dir.join("report.md")).unwrap();
    let row = markdown
        .lines()
        .find(|line| line.starts_with("| browser |"))
        .unwrap();
    let cells: Vec<_> = row.split('|').map(str::trim).collect();
    assert_eq!(
        cells[12],
        "100.0% [20.7%, 100.0%] (1/1) · 1 delivered (2.00/s)"
    );
    assert_eq!(&cells[13..=16], &["—", "—", "—", "0"]);
    let arm = &summary.nutrition_label.as_ref().unwrap().arm_summaries[0];
    assert_eq!(arm.min_completion_rate, None);
    assert_eq!(arm.worst_feasibility, None);
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::missing_job(|row: &mut Layer3TrialRecord| row.provenance.as_mut().unwrap().workload = None)]
#[case::missing_provenance(|row: &mut Layer3TrialRecord| row.provenance = None)]
fn published_mixed_browser_delivery_retains_only_observed_counts(
    #[case] change: fn(&mut Layer3TrialRecord),
) {
    let tmp = tempfile::tempdir().unwrap();
    let (request, git, mut report, row) = browser_campaign(tmp.path());
    let mut trials = [row.clone(), row];
    trials[1].key.block = 1;
    trials[1].key.attempt_id = "next-browser".into();
    report.total_trial_records = 2;
    let selection = git.selection(VERSION_COMMIT, &trials);
    change(&mut trials[0]);
    write_campaign_with_selection(&request.run_dir, &report, &trials, &selection);

    let published = publish_run_with_git(&request, &git).unwrap();

    let cell = &published.summary.cells[0];
    assert!(cell.completion_ci95.is_none());
    let view = cell.views.as_ref().unwrap();
    assert_eq!(view.feasibility, FeasibilityStatus::Unavailable);
    assert_eq!(view.blocks_total, 2);
    assert_eq!(view.view1_raw.verified_results, 0);
    assert!((view.view1_raw.true_window_seconds - 1.0).abs() < 1e-10);
    let delivery = view.descriptive_delivery.as_ref().unwrap();
    assert_eq!(delivery.blocks_completed, 1);
    assert_eq!(delivery.delivered_results, 1);
    let wire = serde_json::to_value(view).unwrap();
    assert!(wire.get("completion_rate").is_none());
    assert!(
        wire["view1_raw"]
            .get("throughput_verified_per_sec")
            .is_none()
    );
    assert!(
        wire["view1_raw"]
            .get("harmonic_mean_rate_per_sec")
            .is_none()
    );
    assert!(
        wire["descriptive_delivery"]
            .get("completion_rate")
            .is_none()
    );
    assert!(
        wire["descriptive_delivery"]
            .get("delivered_per_sec")
            .is_none()
    );
}

/// Covers: story:2-20, story:2-22
#[test]
fn descriptive_attempts_contribute_to_totals_without_changing_comparative_feasibility() {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    super::write_announced_spider_and_crawlee(&root);
    let (mut report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let default_job = |block, count, ok| {
        let mut row = make_trial(
            VERSION_COMMIT,
            "browser",
            "playwright",
            "1.64.1",
            block,
            500.0,
            count,
            ok,
        );
        row.key.attempt_id = format!("default-browser-{block}");
        row.key.guarantee_axis = super::GuaranteeAxis::Default;
        row.key.settings_profile = Some("descriptive/default".into());
        assert!(capture_fixture_workload(&mut row));
        row
    };
    let mut broken = default_job(1, 0, false);
    broken.oracle_ok = false;
    broken.false_success_count = 1;
    trials.extend([default_job(0, 1, true), broken]);
    report.total_trial_records = trials.len();
    report
        .axes
        .push((super::CompileAxis::Peak, super::GuaranteeAxis::Default));
    super::write_campaign(&run, &report, &trials);
    let mut request = PublishRequest::new(run, root);
    request.version = Some("0.2.0".into());
    request.publish_date = Some(IsoDate::parse("2026-12-20").unwrap());

    let published = publish_run_with_git(&request, &git).unwrap();

    let label = published.summary.nutrition_label.as_ref().unwrap();
    let arm = label
        .arm_summaries
        .iter()
        .find(|arm| arm.arm == "playwright")
        .unwrap();
    assert_eq!(arm.cells_count, Some(2));
    assert_eq!(arm.verified_results, Some(13));
    assert_eq!(arm.false_success_count, Some(1));
    assert_eq!(arm.min_completion_rate, Some(1.0));
    assert_eq!(arm.worst_feasibility, Some(FeasibilityStatus::MeetsFloor));
}
