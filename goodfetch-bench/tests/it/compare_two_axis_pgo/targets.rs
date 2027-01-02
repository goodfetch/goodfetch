//! The speed, startup and memory targets must have independent measurements.

use goodfetch_bench::compare::{
    ComparisonTarget, TargetsCell, TargetsSummary, compute_targets_summary,
};
use goodfetch_bench::competitor::LifecycleKind;
use goodfetch_bench::stats::{
    PairedStatsConfig, StandingVerdict, compare_campaign_claims, compare_paired_blocks,
};
use goodfetch_bench::trial_schema::Layer3TrialRecord;
use goodfetch_bench::types::{ExecutableCacheEvidence, Metric, PageCacheMode};
use goodfetch_bench::views::build_views;

use crate::common::{TrialBuilder, capture_fixture_workload, manifest_from_fixture_standings};

const LAUNCH: u64 = 1_800_000_000_000_000;

fn crawl_trials(pages: u64) -> Vec<Layer3TrialRecord> {
    let mut rows = Vec::new();
    for block in 0..12 {
        for (arm, allocator, start_us, steady_us) in [
            ("foxhound", "mimalloc", 5_000, 800_000),
            ("spider", "jemalloc", 2_500, 640_000),
            ("spider", "mimalloc", 100, 25_000),
            ("scrapy", "system", 7_000, 400_000),
        ] {
            let mut row = TrialBuilder::new("raw", arm, arm, block)
                .task("primary")
                .allocator(allocator)
                .workload_size(pages)
                .verified(pages)
                .window_and_wall_ms(2_000.0, 2_000.0)
                .sum_pss_bytes(if block == 11 {
                    99_999
                } else {
                    200 + 2 * u64::from(block)
                })
                .build();
            row.lifecycle = LifecycleKind::Cold;
            assert!(capture_fixture_workload(&mut row));
            let proof = row.provenance.as_mut().unwrap();
            let work = proof.workload.as_mut().unwrap();
            work.launch_unix_micros = Some(LAUNCH);
            let traffic = work.traffic.as_mut().unwrap();
            traffic.first_request_unix_micros = Some(LAUNCH + start_us);
            traffic.steady_span_micros = Some(steady_us);
            rows.push(row);
        }
    }
    rows
}

fn summary(rows: &[Layer3TrialRecord], size: u64) -> TargetsSummary {
    let cfg = PairedStatsConfig::confirmatory("foxhound");
    let plan = manifest_from_fixture_standings(&compare_paired_blocks(rows, &cfg), rows);
    let standings = compare_campaign_claims(rows, &plan, &cfg).unwrap();
    assert!(!standings.is_empty(), "no comparisons in {plan:?}");
    let views = build_views(rows, &cfg.rate_card).unwrap();
    let cell = TargetsCell {
        site_pages: size,
        concurrency: 16,
        lifecycle: LifecycleKind::Cold,
        ..TargetsCell::default()
    };
    compute_targets_summary(&views, &cell, rows, &standings)
}

/// Covers: story:2-20
#[test]
fn targets_follow_the_best_eligible_primary_for_each_measured_crawl_metric() {
    let mut rows = crawl_trials(1_000);
    let report = summary(&rows, 1_000);
    assert_eq!(
        report.steady_pages_per_sec,
        Metric::Measured(ComparisonTarget {
            foxhound: 1_000.0,
            rival: "scrapy".to_owned(),
            rival_allocator: "system".to_owned(),
            rival_value: 2_000.0,
        })
    );
    assert_eq!(
        report.first_request_ms,
        Metric::Measured(ComparisonTarget {
            foxhound: 5.0,
            rival: "spider".to_owned(),
            rival_allocator: "jemalloc".to_owned(),
            rival_value: 2.5,
        })
    );
    assert_eq!(
        report.spider_median_peak_sum_pss_bytes,
        Metric::Measured(211)
    );
    assert_ne!(
        report.spider_peak_memory_bytes,
        report.spider_median_peak_sum_pss_bytes
    );
    assert_eq!(
        report.spider_size_points[0].spider_median_peak_sum_pss_bytes,
        Metric::Measured(211)
    );
    rows.reverse();
    assert_eq!(summary(&rows, 1_000), report);
}

/// Covers: story:2-20
#[rstest::rstest]
#[case::small(100)]
#[case::large(10_000)]
fn targets_keep_size_specific_spider_peaks_independent_of_steady_timing(#[case] size: u64) {
    let report = summary(&crawl_trials(size), size);
    assert_eq!(
        report.spider_median_peak_sum_pss_bytes,
        Metric::Measured(211)
    );
    assert!(!report.steady_pages_per_sec.is_measured());
    assert!(!report.first_request_ms.is_measured());
}

/// Covers: story:2-20
#[rstest::rstest]
#[case::unobserved_start("origin", false, true, true)]
#[case::before_launch("before-launch", false, true, true)]
#[case::zero_start("at-launch", false, true, true)]
#[case::missing_steady("steady", true, false, true)]
#[case::contradictory_clocks("conflict", false, false, true)]
#[case::unmeasured_pss("partial", true, true, false)]
#[case::no_cache_evidence("cache", false, false, false)]
#[case::unrelated_method("wrong-method", false, false, false)]
#[case::fabricated_receipt("missing-control", false, false, false)]
#[case::ambiguous_timer("zero-launch", false, true, true)]
#[case::wrong_host("host", false, false, false)]
#[case::incomplete_server_coverage("coverage", false, false, false)]
fn target_measurements_do_not_survive_missing_or_conflicting_evidence(
    #[case] change: &str,
    #[case] start: bool,
    #[case] steady: bool,
    #[case] pss: bool,
) {
    let mut rows = crawl_trials(1_000);
    let primary = &mut rows[1];
    let proof = primary.provenance.as_mut().unwrap();
    let work = proof.workload.as_mut().unwrap();
    let traffic = work.traffic.as_mut().unwrap();
    match change {
        "origin" => work.launch_unix_micros = None,
        "before-launch" => traffic.first_request_unix_micros = Some(LAUNCH - 1),
        "at-launch" => traffic.first_request_unix_micros = Some(LAUNCH),
        "steady" => traffic.steady_span_micros = None,
        "conflict" => traffic.steady_span_micros = Some(2_000_000),
        "partial" => {
            primary.usage.memory_sample.sum_pss_bytes = Metric::partial(200, "late sampler");
        }
        "cache" => proof.executable_cache_evidence = ExecutableCacheEvidence::NotRequired,
        "wrong-method" => {
            proof.executable_cache_evidence = ExecutableCacheEvidence::Verified {
                applied: PageCacheMode::Cold,
                method: "rendered_lifetime_probe".to_owned(),
            };
        }
        "missing-control" => {
            // Even removing the control before pre-registration cannot make
            // an unconditioned campaign valid for the cold target.
            for row in &mut rows {
                let proof = row.provenance.as_mut().unwrap();
                let work = proof.workload.as_mut().unwrap();
                work.inputs.controls.remove("executable_page_cache");
                row.key.workload_digest = work.inputs.comparison_digest(
                    &row.family,
                    row.key.workload_size.unwrap(),
                    row.key.concurrency,
                    row.network_profile,
                    row.lifecycle,
                    row.key.guarantee_axis,
                );
            }
        }
        "zero-launch" => {
            work.launch_unix_micros = Some(0);
            traffic.first_request_unix_micros = Some(9);
        }
        "host" => {
            traffic.requests_by_host = [("other.localhost".to_owned(), 1_100)]
                .into_iter()
                .collect();
        }
        "coverage" => traffic.case_requests -= 1,
        _ => unreachable!(),
    }
    let report = summary(&rows, 1_000);
    assert_eq!(report.first_request_ms.is_measured(), start);
    assert_eq!(report.steady_pages_per_sec.is_measured(), steady);
    assert_eq!(report.spider_median_peak_sum_pss_bytes.is_measured(), pss);
}

/// Covers: story:2-20
#[test]
fn the_steady_target_uses_the_median_of_rates_and_all_eligible_blocks() {
    let mut rows = crawl_trials(1_000);
    for row in rows
        .iter_mut()
        .filter(|row| row.key.arm == "foxhound" && row.key.block < 6)
    {
        row.provenance
            .as_mut()
            .unwrap()
            .workload
            .as_mut()
            .unwrap()
            .traffic
            .as_mut()
            .unwrap()
            .steady_span_micros = Some(400_000);
    }
    let report = summary(&rows, 1_000);
    assert_eq!(
        report
            .steady_pages_per_sec
            .measured_value()
            .unwrap()
            .foxhound,
        1_500.0
    );
    let missing = rows[3]
        .provenance
        .as_mut()
        .unwrap()
        .workload
        .as_mut()
        .unwrap();
    missing.traffic.as_mut().unwrap().steady_span_micros = None;
    let report = summary(&rows, 1_000);
    assert!(!report.steady_pages_per_sec.is_measured());
    assert!(report.first_request_ms.is_measured());
}

/// Covers: story:2-20
#[rstest::rstest]
#[case::cold_candidate(LifecycleKind::Cold, "foxhound")]
#[case::cold_rival(LifecycleKind::Cold, "spider")]
#[case::warm_candidate(LifecycleKind::Warm, "foxhound")]
#[case::warm_rival(LifecycleKind::Warm, "spider")]
fn an_unproven_preparation_is_not_a_lost_block_for_either_arm(
    #[case] lifecycle: LifecycleKind,
    #[case] arm: &str,
) {
    let cfg = PairedStatsConfig::confirmatory("foxhound");
    let mut rows = Vec::new();
    for block in 0..12 {
        for name in ["foxhound", "spider"] {
            let mut row = TrialBuilder::new("raw", name, name, block)
                .task("primary")
                .verified(1_000)
                .window_and_wall_ms(2_000.0, 2_000.0)
                .build();
            row.lifecycle = lifecycle;
            assert!(capture_fixture_workload(&mut row));
            rows.push(row);
        }
    }
    let prepared = compare_paired_blocks(&rows, &cfg);
    let plan = manifest_from_fixture_standings(&prepared, &rows);
    assert!(compare_campaign_claims(&rows, &plan, &cfg).unwrap()[0].publishable);
    let row = rows.iter_mut().find(|row| row.key.arm == arm).unwrap();
    let provenance = row.provenance.as_mut().unwrap();
    match lifecycle {
        LifecycleKind::Cold => {
            provenance.executable_cache_evidence = ExecutableCacheEvidence::NotRequired;
        }
        LifecycleKind::Warm => {
            provenance.workload.as_mut().unwrap().verified_warmups = 0;
        }
    }

    let comparisons = compare_campaign_claims(&rows, &plan, &cfg).unwrap();
    let [pair] = comparisons.as_slice() else {
        panic!("one declared pair expected")
    };
    assert_eq!(pair.verdict, StandingVerdict::Invalidated);
    assert_eq!(pair.invalidation.label(), "invalidated_oracle");
    assert_eq!(pair.blocks_total, 12);
    assert!(!pair.publishable);
    assert!(pair.candidate_absolute.is_none());
    assert!(pair.rival_absolute.is_none());
    assert!(pair.raw_p_value.is_none());
    assert!(pair.adjusted_p_value.is_none());
    let json = serde_json::to_value(pair).unwrap();
    assert!(json.get("candidate_completion_rate").is_none());
    assert!(json.get("rival_completion_rate").is_none());
    assert!(json.get("candidate_completion_ci95").is_none());
    assert!(json.get("rival_completion_ci95").is_none());
    assert_eq!(json["candidate_feasibility"], "unavailable");
    assert_eq!(json["rival_feasibility"], "unavailable");
}

/// Covers: story:2-20
#[rstest::rstest]
#[case::candidate(0)]
#[case::fastest_start(1)]
#[case::fastest_steady(3)]
fn missing_preparation_cannot_select_a_different_winner(#[case] index: usize) {
    let mut rows = crawl_trials(1_000);
    rows[index].provenance.as_mut().unwrap().workload = None;
    let report = summary(&rows, 1_000);
    assert!(!report.first_request_ms.is_measured());
    assert!(!report.steady_pages_per_sec.is_measured());
    assert!(!report.spider_median_peak_sum_pss_bytes.is_measured());
    assert!(!report.foxhound_pages_per_sec.is_measured());
    assert!(!report.spider_pages_per_sec.is_measured());
}

/// Covers: story:2-20
#[test]
fn failed_crawls_cannot_win_with_fast_partial_results() {
    let mut rows = crawl_trials(1_000);
    rows[3].timed_out = true;
    rows[3].verified_results = 0;
    rows[3].failed_reason = Some("deadline".into());
    let report = summary(&rows, 1_000);
    assert_eq!(
        report.steady_pages_per_sec.measured_value().unwrap().rival,
        "spider"
    );
}

/// Covers: story:2-20
#[rstest::rstest]
#[case::unrelated_views("campaign")]
#[case::unrelated_host("host")]
#[case::other_digest("digest")]
#[case::other_build("commit")]
#[case::other_release("version")]
#[case::missing_rival_view("absent")]
#[case::unrelated_arm_and_build("mixed")]
#[case::different_block("block")]
fn target_rows_views_and_standings_must_share_one_measured_scope(#[case] change: &str) {
    let mut rows = crawl_trials(1_000);
    let cfg = PairedStatsConfig::confirmatory("foxhound");
    let plan = manifest_from_fixture_standings(&compare_paired_blocks(&rows, &cfg), &rows);
    let standings = compare_campaign_claims(&rows, &plan, &cfg).unwrap();
    let mut views = build_views(&rows, &cfg.rate_card).unwrap();
    match change {
        "campaign" => views.iter_mut().for_each(|v| v.campaign.push_str("-other")),
        "host" => views
            .iter_mut()
            .for_each(|v| v.host_hard_hash.push_str("-other")),
        "digest" => views
            .iter_mut()
            .for_each(|v| v.workload_digest.push_str("-other")),
        "commit" => rows[0].key.commit.push_str("-other"),
        "version" => rows[1].key.product_version = "99.99.99".to_owned(),
        "absent" => views.retain(|v| v.arm != "scrapy"),
        "mixed" => rows[3].key.commit.push_str("-other"),
        "block" => rows[1].key.block += 100,
        _ => unreachable!(),
    }
    let cell = TargetsCell {
        site_pages: 1_000,
        concurrency: 16,
        lifecycle: LifecycleKind::Cold,
        ..TargetsCell::default()
    };
    let report = compute_targets_summary(&views, &cell, &rows, &standings);
    assert!(!report.first_request_ms.is_measured());
    assert!(!report.steady_pages_per_sec.is_measured());
    assert!(!report.spider_median_peak_sum_pss_bytes.is_measured());
}
