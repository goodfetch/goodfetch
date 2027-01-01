//! Incomplete simultaneous PSS must withhold only rankings that depend on it.

use super::{
    CompileAxis, ExecutionClass, FakeGitInspector, IsoDate, PrimaryMetric, PublishRequest,
    PublishedSummary, VERSION_COMMIT, build_synthetic_run, make_trial, publish_run_with_git,
    sample_host, setup_repo_competitors, write_announced_spider_and_crawlee, write_campaign,
};
use crate::common::{TrialBuilder, capture_fixture_workload, fixture_warmups};
use goodfetch_bench::publish::{BestRivalConclusion, DependentConclusionStatus};
use goodfetch_bench::types::{Metric, MissingReason};
use goodfetch_bench::views::{ComputeRateCard, build_views};

fn publish_rivals(metric: PrimaryMetric, first_pss: Metric<u64>) -> PublishedSummary {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    write_announced_spider_and_crawlee(&root);
    let (mut report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let plan = report.claims_manifest.as_mut().unwrap();
    for claim in plan.claims.iter_mut().filter(|c| c.family == "raw") {
        claim.primary_metric = metric;
    }
    let mut crawlee = plan
        .claims
        .iter()
        .find(|c| c.family == "raw" && c.compile_axis == CompileAxis::Peak)
        .unwrap()
        .clone();
    "crawlee-js".clone_into(&mut crawlee.rival_arm);
    crawlee.rival_allocator = Some("v8".to_owned());
    plan.claims.push(crawlee);
    for row in &mut trials {
        row.usage.memory_sample.sum_pss_bytes = Metric::Measured(40_000);
    }
    let first = trials.len();
    for block in 0..12 {
        let mut row = make_trial(
            VERSION_COMMIT,
            "raw",
            "crawlee-js",
            "3.18.2",
            block,
            100.0,
            1000,
            true,
        );
        assert!(capture_fixture_workload(&mut row));
        row.usage.memory_sample.sum_pss_bytes = Metric::Measured(20_000);
        trials.push(row);
    }
    trials[first].usage.memory_sample.sum_pss_bytes = first_pss;
    report.total_trial_records = trials.len();
    report.warmup_iterations_discarded = fixture_warmups(&trials);
    write_campaign(&run, &report, &trials);
    let mut req = PublishRequest::new(run, root);
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-20").unwrap());
    publish_run_with_git(&req, &git).unwrap().summary
}

fn peak_raw(summary: &PublishedSummary) -> &BestRivalConclusion {
    summary
        .best_rival_conclusions
        .iter()
        .find(|rank| rank.family == "raw" && rank.compile_axis == CompileAxis::Peak)
        .unwrap()
}

/// Covers: story:2-1, story:2-20
#[test]
fn incomplete_pss_prevents_a_memory_rank_against_a_partially_observed_rival() {
    let summary = publish_rivals(
        PrimaryMetric::PeakMemoryBytes,
        Metric::partial(200, "late sampler"),
    );
    let rank = peak_raw(&summary);
    assert!(
        matches!(rank.status, DependentConclusionStatus::Unavailable { .. }),
        "{rank:?}"
    );
    assert!(rank.best_rival_arm.is_none());
    assert!(rank.best_rival_value.is_none());
    assert!(rank.best_rival_allocator.is_none());
}

/// Covers: story:2-1
#[rstest::rstest]
#[case::complete_memory(PrimaryMetric::PeakMemoryBytes, Metric::Measured(30_000))]
#[case::throughput(
    PrimaryMetric::ThroughputVerifiedPerSec,
    Metric::partial(200, "late sampler")
)]
fn memory_coverage_does_not_change_other_ranks(
    #[case] metric: PrimaryMetric,
    #[case] first_pss: Metric<u64>,
) {
    let summary = publish_rivals(metric, first_pss);
    let rank = peak_raw(&summary);
    assert_eq!(rank.status, DependentConclusionStatus::Published);
    assert_eq!(rank.best_rival_arm.as_deref(), Some("crawlee-js[v8]"));
    assert_eq!(rank.eligible_rivals.len(), 2);
}

/// Covers: story:2-1, story:2-20
#[test]
fn a_later_positive_peak_cannot_hide_a_zero_pss_sample() {
    let summary = publish_rivals(PrimaryMetric::PeakMemoryBytes, Metric::Measured(0));
    let rank = peak_raw(&summary);
    assert!(matches!(
        rank.status,
        DependentConclusionStatus::Unavailable { .. }
    ));
    let rival = summary
        .cells
        .iter()
        .find(|c| c.arm == "crawlee-js" && c.family == "raw")
        .and_then(|cell| cell.views.as_ref())
        .unwrap();
    assert!(matches!(
        rival.view2_per_verified.peak_sum_pss_bytes,
        Metric::Partial { value: 20_000, .. }
    ));
}

const MISSING: Metric<u64> = Metric::Missing(MissingReason::NoSamplesCollected {});

/// Covers: story:2-1
#[rstest::rstest]
#[case::initially_inapplicable(Metric::NotApplicable, MISSING, MISSING)]
#[case::finally_inapplicable(MISSING, Metric::NotApplicable, MISSING)]
#[case::denied(Metric::NotApplicable, Metric::Denied, Metric::Denied)]
#[case::both_inapplicable(Metric::NotApplicable, Metric::NotApplicable, Metric::NotApplicable)]
fn missing_pss_samples_remain_visible_across_blocks(
    #[case] first: Metric<u64>,
    #[case] second: Metric<u64>,
    #[case] expected: Metric<u64>,
) {
    let mut left = TrialBuilder::new("raw", "foxhound", "foxhound", 0).build();
    let mut right = TrialBuilder::new("raw", "foxhound", "foxhound", 1).build();
    left.usage.memory_sample.sum_pss_bytes = first;
    right.usage.memory_sample.sum_pss_bytes = second;
    let views = build_views(&[left, right], &ComputeRateCard::default_public()).unwrap();
    assert_eq!(views[0].view2_per_verified.peak_sum_pss_bytes, expected);
}

/// Covers: story:2-1
#[rstest::rstest]
#[case::client_only(Metric::NotApplicable, Metric::Measured(50), Some(50))]
#[case::engine_only(Metric::Measured(50), Metric::NotApplicable, Some(50))]
#[case::missing_client(Metric::NotApplicable, MISSING, None)]
#[case::denied_engine(Metric::Denied, Metric::NotApplicable, None)]
fn a_single_tree_cannot_make_pss_inapplicable_for_a_separate_client(
    #[case] primary: Metric<u64>,
    #[case] client: Metric<u64>,
    #[case] observed: Option<u64>,
) {
    let mut row = TrialBuilder::new("raw", "foxhound", "foxhound", 0).build();
    row.usage.memory_sample.sum_pss_bytes = primary;
    let mut other = row.usage.clone();
    other.memory_sample.sum_pss_bytes = client;
    row.client_usage = Some(other);
    let views = build_views(&[row], &ComputeRateCard::default_public()).unwrap();
    assert_eq!(
        views[0]
            .view2_per_verified
            .peak_sum_pss_bytes
            .copied_value(),
        observed
    );
    assert!(matches!(
        views[0].view2_per_verified.peak_sum_pss_bytes,
        Metric::Partial { .. } | Metric::Missing(_) | Metric::Denied
    ));
}
