//! HTTP attempt accounting across the release and publication readers.

use super::{
    CompileAxis, DocumentCacheState, ExecutionClass, FakeGitInspector, GuaranteeAxis,
    InvalidationState, IsoDate, Layer3TrialRecord, LifecycleKind, PublishRequest,
    ReleaseGateDecisionKind, ReleaseGateMode, VERSION_COMMIT, build_synthetic_run,
    evaluate_fixture_input, publish_run_with_git, recorded_workload, release_input, sample_host,
    setup_repo_competitors, write_announced_spider_and_crawlee, write_campaign_with_selection,
};
use crate::common::{
    TrialBuilder, capture_fixture_workload, fixture_warmups, manifest_from_fixture_standings,
    plan_fixture_workloads,
};
use goodfetch_bench::publish::PublishedTrialSummary;
use goodfetch_bench::stats::{
    PairedStatsConfig, StandingComparison, StandingVerdict, compare_campaign_claims,
    compare_paired_blocks,
};
use goodfetch_bench::trial_schema::{OpenLoopTimestamps, parse_ndjson, serialize_ndjson};
use goodfetch_bench::types::{ExecutableCacheEvidence, Metric, PageCacheMode, SiteTraffic};
use goodfetch_bench::views::{ComputeRateCard, FeasibilityStatus, build_views};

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

fn cold_timeout(row: &mut Layer3TrialRecord) {
    no_reply(row);
    row.timed_out = true;
}

fn unreported_warmup(row: &mut Layer3TrialRecord) {
    recorded_workload(row.provenance.as_mut().unwrap()).verified_warmups = 0;
}

fn missing_job(row: &mut Layer3TrialRecord) {
    row.provenance.as_mut().unwrap().workload = None;
}

fn missing_provenance(row: &mut Layer3TrialRecord) {
    row.provenance = None;
}

fn stale_warmup_count(row: &mut Layer3TrialRecord) {
    let job = recorded_workload(row.provenance.as_mut().unwrap());
    job.inputs.warmup_iterations = 0;
    job.verified_warmups = 0;
}

fn bind_inputs(row: &mut Layer3TrialRecord) {
    let job = recorded_workload(row.provenance.as_mut().unwrap());
    row.key.workload_digest = job.inputs.comparison_digest(
        &row.family,
        row.key.workload_size.unwrap(),
        row.key.concurrency,
        row.network_profile,
        row.lifecycle,
        row.key.guarantee_axis,
    );
}

fn unprimed(row: &mut Layer3TrialRecord) {
    stale_warmup_count(row);
    bind_inputs(row);
}

fn unchanged(_: &mut Layer3TrialRecord) {}

fn raw_pair(
    lifecycle: LifecycleKind,
    prepare: fn(&mut Layer3TrialRecord),
) -> Vec<Layer3TrialRecord> {
    let mut rows = Vec::new();
    for block in 0..12 {
        for (arm, wall) in [("foxhound", 100.0), ("spider", 300.0)] {
            let mut row = TrialBuilder::new("raw", arm, arm, block)
                .task("primary")
                .window_and_wall_ms(wall, wall)
                .build();
            row.lifecycle = lifecycle;
            assert!(capture_fixture_workload(&mut row));
            prepare(&mut row);
            rows.push(row);
        }
    }
    parse_ndjson(&serialize_ndjson(&rows).unwrap()).unwrap()
}

fn declared_pair(
    rows: &[Layer3TrialRecord],
    config: &PairedStatsConfig,
) -> Vec<StandingComparison> {
    let manifest = manifest_from_fixture_standings(&compare_paired_blocks(rows, config), rows);
    compare_campaign_claims(rows, &manifest, config).unwrap()
}

#[rstest::rstest]
#[case::paired_blocks(compare_paired_blocks)]
#[case::declared_claims(declared_pair)]
fn an_unprimed_matched_pair_has_no_estimates_even_with_a_bound_plan(
    #[case] compare: fn(&[Layer3TrialRecord], &PairedStatsConfig) -> Vec<StandingComparison>,
) {
    let rows = raw_pair(LifecycleKind::Warm, unprimed);

    let standings = compare(&rows, &PairedStatsConfig::confirmatory("foxhound"));

    let [pair] = standings.as_slice() else {
        panic!("one matched pair expected")
    };
    assert_eq!(pair.verdict, StandingVerdict::Invalidated);
    assert!(!pair.publishable);
    assert_eq!(pair.blocks_total, 12);
    assert_eq!(pair.candidate_blocks_ok, 0);
    assert_eq!(pair.rival_blocks_ok, 0);
    assert_eq!(pair.candidate_completion_rate, None);
    assert_eq!(pair.rival_completion_rate, None);
    assert_eq!(pair.candidate_completion_ci95, None);
    assert_eq!(pair.rival_completion_ci95, None);
    assert_eq!(pair.candidate_feasibility, FeasibilityStatus::Unavailable);
    assert_eq!(pair.rival_feasibility, FeasibilityStatus::Unavailable);
    assert_eq!(pair.candidate_absolute, None);
    assert_eq!(pair.rival_absolute, None);
    assert_eq!(pair.effect_ratio_geomean, None);
}

#[rstest::rstest]
#[case::primed(LifecycleKind::Warm, unchanged)]
#[case::cold(LifecycleKind::Cold, unchanged)]
#[case::twice_primed(LifecycleKind::Warm, |row: &mut Layer3TrialRecord| {
    let job = recorded_workload(row.provenance.as_mut().unwrap());
    job.inputs.warmup_iterations = 2;
    job.verified_warmups = 2;
    bind_inputs(row);
})]
fn correctly_prepared_matched_pairs_can_earn_a_standing(
    #[case] lifecycle: LifecycleKind,
    #[case] prepare: fn(&mut Layer3TrialRecord),
) {
    let rows = raw_pair(lifecycle, prepare);
    let config = PairedStatsConfig::confirmatory("foxhound");

    let standings = compare_paired_blocks(&rows, &config);

    assert_eq!(standings.len(), 1);
    let pair = &standings[0];
    assert_eq!(pair.verdict, StandingVerdict::Ahead);
    assert!(pair.publishable);
    assert_eq!(pair.candidate_blocks_ok, 12);
    assert_eq!(pair.rival_blocks_ok, 12);
    assert_eq!(pair.candidate_completion_rate, Some(1.0));
    assert_eq!(pair.rival_completion_rate, Some(1.0));
    assert_eq!(
        declared_pair(&rows, &config)[0].verdict,
        StandingVerdict::Ahead
    );
}

#[rstest::rstest]
#[case::matched(unprimed, None, None, FeasibilityStatus::Unavailable)]
#[case::descriptive(|row: &mut Layer3TrialRecord| {
    unprimed(row);
    row.provenance.as_mut().unwrap().descriptive_reason = Some("unprimed".into());
}, Some(1.0), Some(1_000.0), FeasibilityStatus::MeetsFloor)]
fn unprimed_warm_jobs_only_supply_descriptive_delivery_estimates(
    #[case] prepare: fn(&mut Layer3TrialRecord),
    #[case] completion: Option<f64>,
    #[case] throughput: Option<f64>,
    #[case] feasibility: FeasibilityStatus,
) {
    let rows = raw_pair(LifecycleKind::Warm, prepare);

    let views = build_views(&rows, &ComputeRateCard::default_public()).unwrap();

    assert_eq!(views.len(), 2);
    let view = views.iter().find(|view| view.arm == "foxhound").unwrap();
    assert_eq!(view.blocks_total, 12);
    assert_eq!(view.invalidation.is_valid(), completion.is_some());
    assert_estimates(
        &serde_json::to_value(view).unwrap(),
        completion,
        throughput,
        feasibility,
    );
}

fn http_attempt(
    trials: &mut [Layer3TrialRecord],
    axis: GuaranteeAxis,
    outcome: fn(&mut Layer3TrialRecord),
) -> &Layer3TrialRecord {
    let row = trials
        .iter_mut()
        .find(|r| r.key.allocator.as_deref() == Some("jemalloc") && r.key.guarantee_axis == axis)
        .unwrap();
    outcome(row);
    row
}

fn assert_estimates(
    wire: &serde_json::Value,
    completion: Option<f64>,
    throughput: Option<f64>,
    feasibility: FeasibilityStatus,
) {
    assert_eq!(wire["feasibility"], feasibility.label());
    assert_eq!(wire["completion_rate"], serde_json::json!(completion));
    let rate = &wire["view1_raw"]["throughput_verified_per_sec"];
    if let Some(expected) = throughput {
        assert!((rate.as_f64().unwrap() - expected).abs() < 1e-8);
    } else {
        assert!(rate.is_null());
        assert!(wire["view1_raw"]["harmonic_mean_rate_per_sec"].is_null());
    }
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::cold_exit(
    GuaranteeAxis::Matched,
    no_reply,
    19,
    19_000,
    18.19,
    Some(0.95),
    FeasibilityStatus::MeetsFloor
)]
#[case::cold_timeout(
    GuaranteeAxis::Matched,
    cold_timeout,
    19,
    19_000,
    18.19,
    Some(0.95),
    FeasibilityStatus::MeetsFloor
)]
#[case::cold_success(
    GuaranteeAxis::Matched,
    unchanged,
    20,
    20_000,
    18.19,
    Some(1.0),
    FeasibilityStatus::MeetsFloor
)]
#[case::failed_warmup(
    GuaranteeAxis::Default,
    failed_warmup,
    0,
    0,
    0.5,
    None,
    FeasibilityStatus::Unavailable
)]
#[case::unreported_warmup(
    GuaranteeAxis::Default,
    unreported_warmup,
    0,
    0,
    0.5,
    None,
    FeasibilityStatus::Unavailable
)]
#[case::measured_failure(
    GuaranteeAxis::Default,
    measured_failure,
    0,
    0,
    0.5,
    Some(0.0),
    FeasibilityStatus::BelowFloor
)]
#[case::valid_warmup(
    GuaranteeAxis::Default,
    unchanged,
    1,
    1_000,
    0.5,
    Some(1.0),
    FeasibilityStatus::MeetsFloor
)]
#[case::missing_job(
    GuaranteeAxis::Default,
    missing_job,
    0,
    0,
    0.5,
    None,
    FeasibilityStatus::Unavailable
)]
#[case::missing_provenance(
    GuaranteeAxis::Default,
    missing_provenance,
    0,
    0,
    0.5,
    None,
    FeasibilityStatus::Unavailable
)]
fn publication_preserves_http_attempts_and_charges_the_full_window(
    #[case] axis: GuaranteeAxis,
    #[case] outcome: fn(&mut Layer3TrialRecord),
    #[case] completed: usize,
    #[case] credit: u32,
    #[case] seconds: f64,
    #[case] completion: Option<f64>,
    #[case] feasibility: FeasibilityStatus,
) {
    let tmp = tempfile::tempdir().unwrap();
    let (mut request, git, report, mut trials) = http_campaign(tmp.path());
    let selection = git.selection(VERSION_COMMIT, &trials);
    let changed = http_attempt(&mut trials, axis, outcome).clone();
    write_campaign_with_selection(&request.run_dir, &report, &trials, &selection);

    request.version = Some("0.2.0".into());
    request.publish_date = Some(IsoDate::parse("2026-12-20").unwrap());
    let published = publish_run_with_git(&request, &git).unwrap();
    let (index, cell) = published
        .summary
        .cells
        .iter()
        .enumerate()
        .find(|(_, c)| c.allocator.as_deref() == Some("jemalloc") && c.guarantee_axis == axis)
        .unwrap();
    let view = cell.views.as_ref().unwrap();
    assert_eq!(view.blocks_completed, completed);
    assert_eq!(view.view1_raw.verified_results, u64::from(credit));
    assert!((view.view1_raw.true_window_seconds - seconds).abs() < 1e-10);
    assert_eq!(cell.completion_ci95.is_some(), completion.is_some());
    assert_eq!(view.invalidation.is_valid(), completion.is_some());
    let read =
        |file| serde_json::from_slice::<serde_json::Value>(&std::fs::read(file).unwrap()).unwrap();
    let summary = read(published.result_dir.join("summary.json"));
    let comparison = read(published.compare_dir.join("report.json"));
    let nutrition = read(published.result_dir.join("nutrition-label.json"));
    assert_eq!(summary["nutrition_label"], nutrition);
    let saved_cell = &summary["cells"][index];
    assert_eq!(saved_cell, &comparison["cells"][index]);
    assert_eq!(
        saved_cell["completion_ci95"].is_object(),
        completion.is_some()
    );
    assert_estimates(
        &saved_cell["views"],
        completion,
        completion.map(|_| f64::from(credit) / seconds),
        feasibility,
    );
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
        kept.provenance.as_ref().map(|p| &p.workload),
        changed.provenance.as_ref().map(|p| &p.workload)
    );
    if completion.is_none() {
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
#[case::cold_exit(GuaranteeAxis::Matched, no_reply, Some(("rival_trial_failure", false)))]
#[case::cold_timeout(GuaranteeAxis::Matched, cold_timeout, Some(("rival_delivery_failure", true)))]
#[case::cold_success(GuaranteeAxis::Matched, unchanged, None)]
#[case::failed_warmup(GuaranteeAxis::Default, failed_warmup, None)]
#[case::unreported_warmup(GuaranteeAxis::Default, unreported_warmup, None)]
#[case::measured_failure(GuaranteeAxis::Default, measured_failure, None)]
#[case::valid_warmup(GuaranteeAxis::Default, unchanged, None)]
fn release_distinguishes_unanswered_http_attempts_from_preparation(
    #[case] axis: GuaranteeAxis,
    #[case] outcome: fn(&mut Layer3TrialRecord),
    #[case] rival_failure: Option<(&str, bool)>,
) {
    let tmp = tempfile::tempdir().unwrap();
    let (_, _, report, mut trials) = http_campaign(tmp.path());
    http_attempt(&mut trials, axis, outcome);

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
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::failed(failed_warmup, None, None, FeasibilityStatus::Unavailable)]
#[case::unreported(unreported_warmup, None, None, FeasibilityStatus::Unavailable)]
#[case::partial(|r: &mut Layer3TrialRecord| {
    let job = recorded_workload(r.provenance.as_mut().unwrap());
    job.inputs.warmup_iterations = 2;
    job.verified_warmups = 1;
}, None, None, FeasibilityStatus::Unavailable)]
#[case::excess(|r: &mut Layer3TrialRecord| {
    let job = recorded_workload(r.provenance.as_mut().unwrap());
    job.verified_warmups = job.inputs.warmup_iterations + 1;
}, None, None, FeasibilityStatus::Unavailable)]
#[case::measured_failure(measured_failure, Some(0.0), Some(0.0), FeasibilityStatus::BelowFloor)]
#[case::valid(unchanged, Some(1.0), Some(2_000.0), FeasibilityStatus::MeetsFloor)]
fn direct_http_estimates_distinguish_invalid_preparation_from_failure(
    #[case] outcome: fn(&mut Layer3TrialRecord),
    #[case] completion: Option<f64>,
    #[case] throughput: Option<f64>,
    #[case] feasibility: FeasibilityStatus,
) {
    check_direct_http_estimates(outcome, completion, throughput, feasibility);
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::missing_job(missing_job, None, None, FeasibilityStatus::Unavailable)]
#[case::missing_provenance(missing_provenance, None, None, FeasibilityStatus::Unavailable)]
#[case::stale_equal_counts(stale_warmup_count, None, None, FeasibilityStatus::Unavailable)]
#[case::unprimed(unprimed, Some(1.0), Some(2_000.0), FeasibilityStatus::MeetsFloor)]
#[case::reason_only(|row: &mut Layer3TrialRecord| {
    row.key.settings_profile = Some("default".into());
    row.provenance.as_mut().unwrap().descriptive_reason = Some("supplementary build".into());
    missing_job(row);
}, None, None, FeasibilityStatus::Unavailable)]
#[case::scheduled_primary(|row: &mut Layer3TrialRecord| {
    row.key.task = "primary".into();
    row.key.settings_profile = Some("default".into());
    missing_provenance(row);
}, None, None, FeasibilityStatus::Unavailable)]
fn direct_http_estimates_require_the_assigned_workload(
    #[case] outcome: fn(&mut Layer3TrialRecord),
    #[case] completion: Option<f64>,
    #[case] throughput: Option<f64>,
    #[case] feasibility: FeasibilityStatus,
) {
    check_direct_http_estimates(outcome, completion, throughput, feasibility);
}

fn check_direct_http_estimates(
    outcome: fn(&mut Layer3TrialRecord),
    completion: Option<f64>,
    throughput: Option<f64>,
    feasibility: FeasibilityStatus,
) {
    let tmp = tempfile::tempdir().unwrap();
    let (_, _, _, mut trials) = http_campaign(tmp.path());
    let row = http_attempt(&mut trials, GuaranteeAxis::Default, outcome);

    let views = build_views(
        std::slice::from_ref(row),
        &ComputeRateCard::default_public(),
    )
    .unwrap();

    let [view] = views.as_slice() else {
        panic!("one warm HTTP view expected")
    };
    assert_eq!(view.invalidation.is_valid(), completion.is_some());
    assert_eq!(view.blocks_total, 1);
    assert!((view.view1_raw.true_window_seconds - 0.5).abs() < 1e-10);
    assert_estimates(
        &serde_json::to_value(view).unwrap(),
        completion,
        throughput,
        feasibility,
    );
}

/// Covers: story:2-20, story:2-22
#[test]
fn published_unprimed_job_uses_a_frozen_zero_warmup_plan() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut request, git, mut report, mut trials) = http_campaign(tmp.path());
    let row = http_attempt(&mut trials, GuaranteeAxis::Default, unprimed);
    report.claims_manifest = None;
    report.total_trial_records = 1;
    report.warmup_iterations_configured = 0;
    report.warmup_iterations_discarded = 0;
    let rows = std::slice::from_ref(row);
    let selection = git.selection(VERSION_COMMIT, rows);
    write_campaign_with_selection(&request.run_dir, &report, rows, &selection);
    request.version = Some("0.2.0".into());
    request.publish_date = Some(IsoDate::parse("2026-12-20").unwrap());

    let published = publish_run_with_git(&request, &git).unwrap();

    assert_eq!(published.summary.standings, []);
    let cell = &published.summary.cells[0];
    assert!(cell.completion_ci95.is_some());
    let view = cell.views.as_ref().unwrap();
    assert_eq!(view.view1_raw.verified_results, 1_000);
    assert_estimates(
        &serde_json::to_value(view).unwrap(),
        Some(1.0),
        Some(2_000.0),
        FeasibilityStatus::MeetsFloor,
    );
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::configured_warmup(stale_warmup_count)]
#[case::changed_slot(|row: &mut Layer3TrialRecord| {
    recorded_workload(row.provenance.as_mut().unwrap()).inputs.timeout_ms += 1;
    bind_inputs(row);
})]
fn published_diagnostics_keep_the_assigned_inputs(#[case] change: fn(&mut Layer3TrialRecord)) {
    let tmp = tempfile::tempdir().unwrap();
    let (mut request, git, report, mut trials) = http_campaign(tmp.path());
    let selection = git.selection(VERSION_COMMIT, &trials);
    http_attempt(&mut trials, GuaranteeAxis::Default, change);
    write_campaign_with_selection(&request.run_dir, &report, &trials, &selection);
    request.version = Some("0.2.0".into());
    request.publish_date = Some(IsoDate::parse("2026-12-20").unwrap());

    let result = publish_run_with_git(&request, &git);

    assert!(matches!(
        result,
        Err(super::PublishError::InvalidRunData { .. })
    ));
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::assigned(unchanged, Some(2_000.0))]
#[case::unassigned(|row: &mut Layer3TrialRecord| {
    let proof = row.provenance.as_mut().unwrap();
    proof.requested_executable_cache = None;
    proof.executable_cache_evidence = ExecutableCacheEvidence::NotRequired;
    recorded_workload(proof).inputs.controls.remove("executable_page_cache");
}, Some(2_000.0))]
#[case::unverified(|row: &mut Layer3TrialRecord| {
    row.provenance.as_mut().unwrap().executable_cache_evidence = ExecutableCacheEvidence::NotRequired;
}, None)]
#[case::wrong_method(|row: &mut Layer3TrialRecord| {
    row.provenance.as_mut().unwrap().executable_cache_evidence = ExecutableCacheEvidence::Verified {
        applied: PageCacheMode::Cold,
        method: "rendered_lifetime_probe".into(),
    };
}, None)]
#[case::wrong_mode(|row: &mut Layer3TrialRecord| {
    row.provenance.as_mut().unwrap().requested_executable_cache = Some(PageCacheMode::Warm);
}, None)]
#[case::primed_cold(|row: &mut Layer3TrialRecord| {
    let job = recorded_workload(row.provenance.as_mut().unwrap());
    job.inputs.warmup_iterations = 1;
    job.verified_warmups = 1;
}, None)]
fn cold_diagnostics_require_only_the_assigned_conditioning(
    #[case] prepare: fn(&mut Layer3TrialRecord),
    #[case] rate: Option<f64>,
) {
    let mut row = super::make_trial(
        VERSION_COMMIT,
        "raw",
        "spider",
        "2.53.9",
        0,
        500.0,
        1_000,
        true,
    );
    row.lifecycle = LifecycleKind::Cold;
    row.key.settings_profile = Some("descriptive/matched".into());
    assert!(capture_fixture_workload(&mut row));
    prepare(&mut row);
    bind_inputs(&mut row);

    let views = build_views(&[row], &ComputeRateCard::default_public()).unwrap();

    assert_eq!(views[0].invalidation.is_valid(), rate.is_some());
    assert_eq!(views[0].view1_raw.throughput_verified_per_sec, rate);
}

#[rstest::rstest]
#[case::component("ipc-runtime", "descriptive/matched", None)]
#[case::independent_open_loop("raw", "matched", Some(OpenLoopTimestamps {
    scheduled_at_ns: 0,
    started_at_ns: 0,
    finished_at_ns: 500_000_000,
    queue_depth: 0,
}))]
fn observations_outside_an_adapter_schedule_keep_their_rates(
    #[case] family: &str,
    #[case] profile: &str,
    #[case] timestamps: Option<OpenLoopTimestamps>,
) {
    let mut row = super::TrialBuilder::new(family, "foxhound", "foxhound", 0)
        .task("primary")
        .settings_profile(profile)
        .window_and_wall_ms(500.0, 500.0)
        .verified(1)
        .build();
    row.open_loop = timestamps;

    let views = build_views(&[row], &ComputeRateCard::default_public()).unwrap();

    assert_eq!(views[0].invalidation, InvalidationState::Valid);
    assert_eq!(views[0].view1_raw.throughput_verified_per_sec, Some(2.0));
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::invalid_first(0, unreported_warmup)]
#[case::invalid_last(1, unreported_warmup)]
#[case::missing_job(0, missing_job)]
#[case::missing_provenance(1, missing_provenance)]
fn invalid_mixed_cell_keeps_counts_and_windows_without_estimates(
    #[case] invalid: usize,
    #[case] corrupt: fn(&mut Layer3TrialRecord),
) {
    let tmp = tempfile::tempdir().unwrap();
    let (_, _, _, mut trials) = http_campaign(tmp.path());
    let row = http_attempt(&mut trials, GuaranteeAxis::Default, unchanged);
    let mut rows = [row.clone(), row.clone()];
    rows[0].external_service_charge_usd = Some(Metric::Measured(0.25));
    rows[1].external_service_charge_usd = Some(Metric::Measured(0.5));
    rows[1].key.block = rows[0].key.block + 1;
    rows[1].key.attempt_id = "next-block".into();
    corrupt(&mut rows[invalid]);

    let views = build_views(&rows, &ComputeRateCard::default_public()).unwrap();

    let [view] = views.as_slice() else {
        panic!("one mixed HTTP view expected")
    };
    assert!(matches!(
        view.invalidation,
        InvalidationState::InvalidatedOracle { .. }
    ));
    assert_eq!((view.blocks_completed, view.blocks_total), (1, 2));
    assert_eq!(view.view1_raw.verified_results, 1_000);
    assert!((view.view1_raw.true_window_seconds - 1.0).abs() < 1e-10);
    assert_estimates(
        &serde_json::to_value(view).unwrap(),
        None,
        None,
        FeasibilityStatus::Unavailable,
    );
    assert_eq!(view.view2_per_verified.wall_ms_per_verified, None);
    assert_eq!(view.external_service_charges.total_usd.as_usd(), Some(0.75));
    assert_eq!(view.view2_per_verified.cpu_seconds_per_verified, None);
    assert_eq!(view.view2_per_verified.ram_gb_seconds_per_verified, None);
    assert_eq!(view.view4_compute_density.cpu_seconds_per_1k_verified, None);
    assert_eq!(
        view.view4_compute_density.ram_gb_seconds_per_1k_verified,
        None
    );
    assert!(
        view.external_service_charges
            .usd_per_1k_verified
            .as_usd()
            .is_none()
    );
    assert!(
        view.view3_dedicated_host
            .usd_per_1k_verified
            .as_usd()
            .is_none()
    );
    assert!(
        view.view4_compute_density
            .usd_per_1k_verified
            .as_usd()
            .is_none()
    );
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
