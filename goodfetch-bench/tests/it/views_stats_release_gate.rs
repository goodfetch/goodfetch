//! Synthetic NDJSON verification suites for ADR 0025 3+1 views, compute-density
//! economics, paired-block statistics, invalidation propagation, non-destructive
//! interleaved `--redo`, and fail-closed `release-gate` (spec #4144, ticket #4173).

use std::collections::BTreeMap;

use crate::common::{evaluate_fixture_input, evaluate_fixture_path};
use goodfetch_bench::calibration::{
    CalibrationConfig, load_builtin_calibration, save_calibration_to_path,
};
use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use goodfetch_bench::open_loop::histogram::{
    DEFAULT_HIGHEST_NS, DEFAULT_LOWEST_NS, DEFAULT_SIGFIGS, HdrHistogram,
};
use goodfetch_bench::release_gate::{
    RegressionWaiver, ReleaseGateDecisionKind, ReleaseGateInput, ReleaseGateMode,
};
use goodfetch_bench::stats::{
    BrunnerMunzelConfig, BrunnerMunzelResult, BrunnerMunzelStatistic, ClaimsManifest,
    CorrectionMode, PairedStatsConfig, PermutationMode, PreRegisteredClaim, PrimaryMetric,
    ShiftFunctionConfig, ShiftFunctionResult, StandingVerdict, brunner_munzel_permutation,
    compare_campaign_arms, compare_paired_blocks, exact_wilcoxon_signed_rank_p,
    harrell_davis_quantile, paired_hodges_lehmann, shift_function_deciles,
};
use goodfetch_bench::trial_schema::{
    InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, Layer3TrialRecord, PairingKey,
    RedoInvalidationReason, apply_interleaved_redo, parse_ndjson, serialize_ndjson,
};
use goodfetch_bench::types::{CpuUsage, MemorySample, Metric, ProcessTreeUsage};
use goodfetch_bench::views::{
    ComputeRateCard, CostValue, build_views, geometric_mean, weighted_arithmetic_mean,
    weighted_harmonic_mean,
};
use tempfile::TempDir;

const PREVIOUS_COMMIT: &str = "c0ffeec0";

#[expect(
    clippy::too_many_arguments,
    reason = "synthetic NDJSON fixture builder exposes explicit pairing and measurement knobs"
)]
fn make_trial(
    family: &str,
    product: &str,
    arm: &str,
    concurrency: u32,
    block: u32,
    task: &str,
    window_ms: f64,
    wall_ms: f64,
    verified: u64,
) -> Layer3TrialRecord {
    Layer3TrialRecord {
        schema_version: LAYER3_TRIAL_SCHEMA_VERSION.to_owned(),
        key: PairingKey {
            campaign: "synthetic-4173".to_owned(),
            product_version: "0.1.0-rc.1".to_owned(),
            commit: if arm.ends_with("@previous") {
                PREVIOUS_COMMIT
            } else {
                "deadbeef"
            }
            .to_owned(),
            run_id: "run-1".to_owned(),
            host_id: "ccx53-quiet".to_owned(),
            workload_digest: format!("workload-{family}-c{concurrency}"),
            workload_size: None,
            allocator: None,
            settings_profile: None,
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            concurrency,
            block,
            task: task.to_owned(),
            arm: arm.to_owned(),
            attempt_id: format!("{arm}-{family}-c{concurrency}-b{block}-{task}"),
        },
        family: family.to_owned(),
        product: product.to_owned(),
        lifecycle: LifecycleKind::Warm,
        network_profile: goodfetch_bench::types::NetworkLatencyProfile::None,
        window_ms,
        wall_ms,
        verified_results: verified,
        false_success_count: 0,
        same_work_ok: true,
        oracle_ok: true,
        timed_out: false,
        failed_reason: None,
        usage: ProcessTreeUsage {
            cpu: Metric::Measured(CpuUsage {
                user_seconds: 0.4,
                system_seconds: 0.1,
            }),
            peak_memory_bytes: Metric::Measured(64 * 1024 * 1024),
            ram_gb_seconds: Metric::Measured(0.064),
            memory_samples: 10,
            memory_sample: MemorySample::not_applicable(),
            processes_observed: 1,
            wall_seconds: wall_ms / 1000.0,
        },
        client_usage: None,
        external_service_charge_usd: None,
        surviving_children: 0,
        open_loop: None,
        latency_histogram: None,
        invalidation: InvalidationState::Valid,
        archived: false,
        archived_at_utc: None,
        redo_generation: 0,
        redo_seed: None,
        redo_reason: None,
        extraction_f1: None,
        extraction_rouge_lsum: None,
        collie_actions: None,
        delivery_timing: None,
        witness_eligibility: goodfetch_bench::types::WitnessEligibility::Eligible,
        rendered_lifetime: None,
        action_witness: None,
        provenance: Some(crate::common::valid_trial_provenance(
            arm,
            CompileAxis::Peak,
        )),
        antibot_w8: None,
    }
}

#[test]
fn concurrent_window_reports_2_per_sec_and_1_host_second_vs_1_per_sec_and_2_host_seconds_sequential()
 {
    let rate_card = ComputeRateCard::default_public();

    // Two simultaneous 1 s tasks inside ONE 1 s wall window -> 2/s and 1 host-second.
    let parallel = vec![
        make_trial("raw", "foxhound", "foxhound", 2, 0, "t1", 1000.0, 1000.0, 1),
        make_trial("raw", "foxhound", "foxhound", 2, 0, "t2", 1000.0, 1000.0, 1),
    ];
    let parallel_views = build_views(&parallel, &rate_card).expect("parallel views");
    assert_eq!(parallel_views.len(), 1);
    let pv = &parallel_views[0];
    assert!(
        (pv.view1_raw
            .throughput_verified_per_sec
            .expect("valid cell")
            - 2.0)
            .abs()
            < 1e-9,
        "expected 2.0/s, got {:?}",
        pv.view1_raw.throughput_verified_per_sec
    );
    assert!(
        (pv.view3_dedicated_host.dedicated_host_seconds - 1.0).abs() < 1e-9,
        "expected 1.0 host-second, got {}",
        pv.view3_dedicated_host.dedicated_host_seconds
    );

    // Two sequential 1 s tasks in a 2 s wall window -> 1/s and 2 host-seconds.
    let sequential = vec![
        make_trial("raw", "foxhound", "foxhound", 1, 0, "t1", 1000.0, 1000.0, 1),
        make_trial("raw", "foxhound", "foxhound", 1, 1, "t2", 1000.0, 1000.0, 1),
    ];
    let seq_views = build_views(&sequential, &rate_card).expect("sequential views");
    assert_eq!(seq_views.len(), 1);
    let sv = &seq_views[0];
    assert!(
        (sv.view1_raw
            .throughput_verified_per_sec
            .expect("valid cell")
            - 1.0)
            .abs()
            < 1e-9,
        "expected 1.0/s, got {:?}",
        sv.view1_raw.throughput_verified_per_sec
    );
    assert!(
        (sv.view3_dedicated_host.dedicated_host_seconds - 2.0).abs() < 1e-9,
        "expected 2.0 host-seconds, got {}",
        sv.view3_dedicated_host.dedicated_host_seconds
    );
}

#[test]
fn missing_rate_card_prices_report_unknown_never_zero() {
    let trials = vec![make_trial(
        "raw", "foxhound", "foxhound", 1, 0, "t1", 1000.0, 1000.0, 100,
    )];
    let views = build_views(&trials, &ComputeRateCard::missing_prices()).expect("views");
    assert_eq!(
        views[0].view3_dedicated_host.usd_per_1k_verified,
        CostValue::unknown()
    );
    assert_eq!(
        views[0].view4_compute_density.usd_per_1k_verified,
        CostValue::unknown()
    );
    let serialized = serde_json::to_value(&views[0]).expect("json");
    assert_eq!(
        serialized["view3_dedicated_host"]["usd_per_1k_verified"],
        "unknown"
    );
    assert_eq!(
        serialized["view4_compute_density"]["usd_per_1k_verified"],
        "unknown"
    );
}

/// Covers: story:2-20, story:2-22
#[test]
fn partial_histogram_coverage_cannot_describe_the_whole_cell() {
    let mut measured = make_trial(
        "raw", "foxhound", "foxhound", 4, 0, "job", 1_000.0, 1_000.0, 300,
    );
    let mut histogram = HdrHistogram::default_nanos();
    histogram.record_n(5_000_000, 300);
    measured.latency_histogram = Some(histogram.to_snapshot());
    let mut incomplete = measured.clone();
    incomplete.key.block = 1;
    incomplete.key.attempt_id.push_str("-late");
    incomplete.latency_histogram = None;
    let views = build_views(&[measured, incomplete], &ComputeRateCard::default_public()).unwrap();
    assert!(views[0].view1_raw.latency_quantiles.is_none());
    assert_eq!(views[0].view1_raw.verified_results, 600);
}

#[test]
fn exact_aggregation_algebra_and_merged_hdr_histograms() {
    // Harmonic mean of 100/s and 200/s with equal work = 2 / (1/100 + 1/200) = 133.333...
    let hm = weighted_harmonic_mean(&[(100.0, 1.0), (200.0, 1.0)]).expect("harmonic mean");
    assert!((hm - 400.0 / 3.0).abs() < 1e-9);

    let am = weighted_arithmetic_mean(&[(10.0, 1.0), (20.0, 3.0)]).expect("arithmetic mean");
    assert!((am - 17.5).abs() < 1e-9);

    let gm = geometric_mean(&[2.0, 0.5]).expect("geometric mean");
    assert!((gm - 1.0).abs() < 1e-9);

    // Merged HdrHistogram enforces NIST quantile floors (p95 >= 59, p99 >= 299).
    let mut h1 = HdrHistogram::new(DEFAULT_LOWEST_NS, DEFAULT_HIGHEST_NS, DEFAULT_SIGFIGS).unwrap();
    let mut h2 = HdrHistogram::new(DEFAULT_LOWEST_NS, DEFAULT_HIGHEST_NS, DEFAULT_SIGFIGS).unwrap();
    for i in 1..=30_u64 {
        h1.record(i * 1_000_000);
        h2.record((i + 30) * 1_000_000);
    }
    let mut t1 = make_trial(
        "raw", "foxhound", "foxhound", 1, 0, "t1", 1000.0, 1000.0, 30,
    );
    t1.latency_histogram = Some(h1.to_snapshot());
    let mut t2 = make_trial(
        "raw", "foxhound", "foxhound", 1, 1, "t1", 1000.0, 1000.0, 30,
    );
    t2.latency_histogram = Some(h2.to_snapshot());

    let views = build_views(&[t1, t2], &ComputeRateCard::default_public()).expect("views");
    let q = views[0]
        .view1_raw
        .latency_quantiles
        .as_ref()
        .expect("merged quantiles");
    assert_eq!(q.sample_count, 60);
    assert!(q.p50_ns.is_some());
    assert!(q.p95_ns.is_some(), "N=60 >= 59 must unlock p95");
    assert!(q.p99_ns.is_none(), "N=60 < 299 must suppress p99");
}

#[test]
fn five_blocks_by_two_tasks_reports_n5_with_zero_cross_concurrency_pairing_and_permutation_invariance()
 {
    let mut rows = Vec::new();
    for block in 0..5_u32 {
        for task in ["t1", "t2"] {
            // Concurrency 4: candidate is 2x faster than rival.
            rows.push(make_trial(
                "raw", "foxhound", "foxhound", 4, block, task, 500.0, 500.0, 100,
            ));
            rows.push(make_trial(
                "raw", "spider", "spider", 4, block, task, 1000.0, 1000.0, 100,
            ));
            // Concurrency 16: only candidate present — must NEVER pair with concurrency 4 rival!
            rows.push(make_trial(
                "raw", "foxhound", "foxhound", 16, block, task, 250.0, 250.0, 100,
            ));
        }
    }

    let cfg = PairedStatsConfig::confirmatory("foxhound");
    let forward = compare_paired_blocks(&rows, &cfg);
    assert_eq!(
        forward.len(),
        1,
        "concurrency 16 must never cross-pair with concurrency 4"
    );
    assert_eq!(forward[0].concurrency, 4);
    assert_eq!(
        forward[0].blocks_total, 5,
        "5 blocks x 2 tasks must report n=5 blocks, never n=10"
    );
    assert!(
        (forward[0].effect_ratio_geomean.expect("ratio") - 2.0).abs() < 1e-6,
        "expected 2.0x ratio"
    );

    // Row-permutation invariance: reverse NDJSON order must produce bit-identical Standings.
    let mut reversed = rows;
    reversed.reverse();
    let roundtrip = parse_ndjson(&serialize_ndjson(&reversed).expect("ndjson")).expect("parse");
    let backward = compare_paired_blocks(&roundtrip, &cfg);
    assert_eq!(
        forward, backward,
        "results must be row-permutation invariant"
    );
}

#[test]
fn worst_rank_completion_rate_b1_unranked_and_tost_equivalence() {
    // 1. B = 1 stays unranked Inconclusive.
    let b1 = vec![
        make_trial("raw", "foxhound", "foxhound", 4, 0, "t1", 500.0, 500.0, 100),
        make_trial("raw", "spider", "spider", 4, 0, "t1", 1000.0, 1000.0, 100),
    ];
    let cfg = PairedStatsConfig::confirmatory("foxhound");
    let res_b1 = compare_paired_blocks(&b1, &cfg);
    assert_eq!(res_b1[0].verdict, StandingVerdict::Inconclusive);
    assert!(res_b1[0].reason.contains("insufficient_blocks"));

    // 2. 6 blocks where candidate is 2x faster on 5 blocks, but fails 1 block (83.3% vs 100% rival):
    //    NEVER earns Ahead!
    let mut partial_fail = Vec::new();
    for block in 0..6_u32 {
        let mut c = make_trial(
            "raw", "foxhound", "foxhound", 4, block, "t1", 500.0, 500.0, 100,
        );
        if block == 5 {
            c.timed_out = true;
            c.verified_results = 0;
        }
        partial_fail.push(c);
        partial_fail.push(make_trial(
            "raw", "spider", "spider", 4, block, "t1", 1000.0, 1000.0, 100,
        ));
    }
    let res_partial = compare_paired_blocks(&partial_fail, &cfg);
    assert_ne!(
        res_partial[0].verdict,
        StandingVerdict::Ahead,
        "completion < 100% against 100% rival must never earn Ahead"
    );
    assert!((res_partial[0].candidate_completion_rate.unwrap() - 5.0 / 6.0).abs() < 1e-9);

    // 3. > 20% failed blocks (2/6 = 33.3%) -> Unreliable!
    let mut unreliable = partial_fail;
    for rec in &mut unreliable {
        if rec.key.arm == "foxhound" && rec.key.block == 4 {
            rec.same_work_ok = false;
        }
    }
    let res_unrel = compare_paired_blocks(&unreliable, &cfg);
    assert_eq!(res_unrel[0].verdict, StandingVerdict::Unreliable);

    // 4. Practically identical arms across 8 blocks -> TOST 90% CI inside ROPE -> Equivalent!
    let mut eq_rows = Vec::new();
    for block in 0..8_u32 {
        let jitter = 1.0 + f64::from(block % 3) * 0.005;
        eq_rows.push(make_trial(
            "polite",
            "foxhound",
            "foxhound",
            4,
            block,
            "t1",
            1000.0 * jitter,
            1000.0 * jitter,
            100,
        ));
        eq_rows.push(make_trial(
            "polite", "spider", "spider", 4, block, "t1", 1000.0, 1000.0, 100,
        ));
    }
    let res_eq = compare_paired_blocks(&eq_rows, &cfg);
    assert_eq!(res_eq[0].verdict, StandingVerdict::Equivalent);
    assert!(res_eq[0].hodges_lehmann_log_ratio.is_some());
    assert!(exact_wilcoxon_signed_rank_p(&[0.5, 0.6, 0.7, 0.8, 0.9, 1.0]).unwrap() < 0.05);
    assert!((paired_hodges_lehmann(&[1.0, 2.0, 3.0]).unwrap() - 2.0).abs() < 1e-9);
}

#[test]
fn non_destructive_interleaved_redo_and_invalidation_propagation() {
    let mut orig = Vec::new();
    for block in 0..6_u32 {
        let mut c = make_trial(
            "raw", "foxhound", "foxhound", 4, block, "t1", 1000.0, 1000.0, 100,
        );
        if block == 0 {
            c.invalidation = InvalidationState::InvalidatedHost {
                reason: "CPU idle dropped to 42%".to_owned(),
            };
        }
        orig.push(c);
        orig.push(make_trial(
            "raw", "spider", "spider", 4, block, "t1", 1000.0, 1000.0, 100,
        ));
    }

    // Invalidation propagates to BOTH views and Standings.
    let inv_views = build_views(&orig, &ComputeRateCard::default_public()).expect("views");
    assert!(
        inv_views
            .iter()
            .any(|v| v.arm == "foxhound" && !v.invalidation.is_valid())
    );
    let cfg = PairedStatsConfig::confirmatory("foxhound");
    let inv_standings = compare_paired_blocks(&orig, &cfg);
    assert_eq!(inv_standings[0].verdict, StandingVerdict::Invalidated);

    // Single-arm --redo MUST be rejected (non-interleaved).
    let bad_redo = vec![make_trial(
        "raw", "foxhound", "foxhound", 4, 0, "t1", 500.0, 500.0, 100,
    )];
    assert!(
        apply_interleaved_redo(
            &orig,
            &bad_redo,
            "2026-11-30T16:00:00Z",
            99,
            Some(RedoInvalidationReason::HostInvalidated),
        )
        .is_err(),
        "single-arm redo must fail closed"
    );

    // Missing typed invalidation reason MUST be rejected.
    let mut good_redo = vec![
        make_trial("raw", "foxhound", "foxhound", 4, 0, "t1", 500.0, 500.0, 100),
        make_trial("raw", "spider", "spider", 4, 0, "t1", 1000.0, 1000.0, 100),
    ];
    assert!(
        apply_interleaved_redo(&orig, &good_redo, "2026-11-30T16:00:00Z", 99, None).is_err(),
        "--redo without typed reason must fail closed"
    );

    for row in &mut good_redo {
        row.key.run_id.push_str("-rerun");
    }
    // Valid interleaved --redo of block 0 archives originals, persists typed reason, and clears invalidation cleanly.
    let merged = apply_interleaved_redo(
        &orig,
        &good_redo,
        "2026-11-30T16:00:00Z",
        99,
        Some(RedoInvalidationReason::HostInvalidated),
    )
    .expect("redo");
    assert_eq!(
        merged.len(),
        orig.len() + 2,
        "originals must be archived, never deleted"
    );
    assert_eq!(merged.iter().filter(|r| r.archived).count(), 2);
    assert_eq!(merged.iter().filter(|r| r.redo_generation == 1).count(), 2);
    assert!(
        merged
            .iter()
            .filter(|r| r.redo_generation == 1)
            .all(|r| r.redo_reason == Some(RedoInvalidationReason::HostInvalidated))
    );

    let clean_views = build_views(&merged, &ComputeRateCard::default_public()).expect("views");
    assert!(clean_views.iter().all(|v| v.invalidation.is_valid()));
    let clean_standings = compare_paired_blocks(&merged, &cfg);
    assert_ne!(clean_standings[0].verdict, StandingVerdict::Invalidated);
}

#[test]
fn release_gate_fails_closed_on_missing_empty_partial_or_invalidated_inputs_and_passes_complete() {
    // 1. Missing path -> InsufficientData (exit 75).
    let tmp = TempDir::new().expect("tempdir");
    let missing = evaluate_fixture_path(&tmp.path().join("nope.json"), ReleaseGateMode::Release);
    assert_eq!(missing.decision, ReleaseGateDecisionKind::InsufficientData);
    assert_eq!(missing.decision.exit_code(), 75);

    // 2. Empty directory -> InsufficientData (fixing P0 bug A).
    let empty_dir = evaluate_fixture_path(tmp.path(), ReleaseGateMode::Release);
    assert_eq!(
        empty_dir.decision,
        ReleaseGateDecisionKind::InsufficientData
    );

    // 3. Empty candidate_trials -> InsufficientData.
    let calibrated_fixture = crate::common::calibrated_config(12);
    let empty_input = ReleaseGateInput {
        candidate_version: "0.1.0-rc.1".to_owned(),
        required_products: vec!["collie".to_owned(), "foxhound".to_owned()],
        required_families: BTreeMap::from([
            ("collie".to_owned(), vec!["browser".to_owned()]),
            ("foxhound".to_owned(), vec!["raw".to_owned()]),
        ]),
        candidate_trials: Vec::new(),
        candidate_trials_path: None,
        previous_release_trials: Vec::new(),
        previous_release_trials_path: None,
        claims: Vec::new(),
        claims_manifest: None,
        claims_manifest_path: None,
        rate_card: ComputeRateCard::default_public(),
        rope_delta: 0.05,
        declared_views_valid: None,
        calibration: Some(calibrated_fixture),
        calibration_path: None,
        regression_waivers: Vec::new(),
        inconclusive_promotion_decisions: Vec::new(),
        evaluated_on: None,
    };
    let empty_res = evaluate_fixture_input(&empty_input, ReleaseGateMode::Release);
    assert_eq!(
        empty_res.decision,
        ReleaseGateDecisionKind::InsufficientData
    );

    // 4. Complete valid input for BOTH collie and foxhound (12 blocks each) -> Pass (exit 0).
    let mut valid_trials = Vec::new();
    for block in 0..12_u32 {
        valid_trials.push(make_trial(
            "browser", "collie", "collie", 1, block, "t1", 500.0, 500.0, 10,
        ));
        valid_trials.push(make_trial(
            "raw", "foxhound", "foxhound", 4, block, "t1", 500.0, 500.0, 100,
        ));
    }
    let mut full_input = empty_input;
    full_input.claims = vec!["collie:browser".to_owned(), "foxhound:raw".to_owned()];
    full_input.candidate_trials = valid_trials;
    let pass_res = evaluate_fixture_input(&full_input, ReleaseGateMode::Release);
    assert_eq!(
        pass_res.decision,
        ReleaseGateDecisionKind::Pass,
        "unexpected blocking reasons: {:?}",
        pass_res.blocking_reasons
    );
    assert_eq!(pass_res.decision.exit_code(), 0);

    // 5. Unpropagated invalidation -> Failed (exit 1).
    let mut bad_inv = full_input;
    bad_inv.candidate_trials[0].invalidation = InvalidationState::InvalidatedHost {
        reason: "thermal throttling".to_owned(),
    };
    bad_inv.declared_views_valid = Some(true);
    let inv_res = evaluate_fixture_input(&bad_inv, ReleaseGateMode::Release);
    assert_eq!(inv_res.decision, ReleaseGateDecisionKind::Failed);
    assert_eq!(inv_res.decision.exit_code(), 1);
}

#[test]
fn five_block_strongly_separated_cell_ranks_ahead_under_block_bootstrap() {
    // Under exact paired-block sign-flip inference (#4444), B=5 has minimum two-sided
    // p-value 2/2^5 = 0.0625 >= 0.05 (below the confirmatory floor ceil(log2(2*1/0.05)) = 6),
    // so both confirmatory and dev-isolated B=5 clamp to Inconclusive, while B=6 ranks Ahead.
    let mut b5_trials = Vec::new();
    for block in 0..5_u32 {
        b5_trials.push(make_trial(
            "raw", "foxhound", "foxhound", 4, block, "t1", 200.0, 200.0, 100,
        ));
        b5_trials.push(make_trial(
            "raw", "spider", "spider", 4, block, "t1", 1000.0, 1000.0, 100,
        ));
    }
    let b5_conf = compare_paired_blocks(&b5_trials, &PairedStatsConfig::confirmatory("foxhound"));
    assert_eq!(b5_conf.len(), 1);
    assert_eq!(b5_conf[0].blocks_total, 5);
    assert_eq!(b5_conf[0].confirmatory_block_floor, 6);
    assert_eq!(b5_conf[0].verdict, StandingVerdict::Inconclusive);
    assert!(!b5_conf[0].publishable);
    assert!(
        (b5_conf[0].raw_p_value.expect("raw_p") - 0.0625).abs() < 1e-12,
        "exact B=5 all-same-sign sign-flip p-value must equal 2/32 = 0.0625"
    );

    let b5_dev = compare_paired_blocks(
        &b5_trials,
        &PairedStatsConfig::exploratory_dev_isolated("foxhound"),
    );
    assert_eq!(b5_dev[0].verdict, StandingVerdict::Inconclusive);
    assert!(b5_dev[0].exploratory);
    assert!(!b5_dev[0].publishable);

    // Adding the 6th paired block satisfies the confirmatory floor (ceil(log2(40)) = 6):
    // exact sign-flip p = 2/64 = 0.03125 < 0.05 and 95% inversion CI > ROPE -> Ahead.
    let mut b6_trials = b5_trials;
    b6_trials.push(make_trial(
        "raw", "foxhound", "foxhound", 4, 5, "t1", 200.0, 200.0, 100,
    ));
    b6_trials.push(make_trial(
        "raw", "spider", "spider", 4, 5, "t1", 1000.0, 1000.0, 100,
    ));
    let b6_standings =
        compare_paired_blocks(&b6_trials, &PairedStatsConfig::confirmatory("foxhound"));
    assert_eq!(b6_standings.len(), 1);
    assert_eq!(b6_standings[0].blocks_total, 6);
    assert_eq!(b6_standings[0].verdict, StandingVerdict::Ahead);
    assert!(b6_standings[0].publishable);
    assert!(b6_standings[0].wilcoxon_p_value.is_some());

    // Exploratory BH mode produces bounded adjusted p-values and ranks the same B=6 separation.
    let mut bh_cfg = PairedStatsConfig::confirmatory("foxhound");
    bh_cfg.correction = CorrectionMode::BenjaminiHochbergExploratory;
    let bh = compare_paired_blocks(&b6_trials, &bh_cfg);
    assert_eq!(bh.len(), 1);
    assert!(bh[0].adjusted_p_value.is_some_and(|p| p < 0.05));
    assert_eq!(bh[0].verdict, StandingVerdict::Ahead);
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test fixture write"
)]
fn summary_release_gate_fails_closed_when_required_product_or_claims_missing() {
    let tmp = TempDir::new().expect("tempdir");
    let partial = tmp.path().join("partial.json");
    std::fs::write(
        &partial,
        serde_json::json!({
            "mode": "release",
            "claims": [],
            "candidate_rows": [{
                "family": "http-crawl",
                "product": "foxhound",
                "is_competitor": false,
                "gate_passed": true,
                "verified": 15,
                "false_success": 0,
                "failed": 0,
                "primary_metric_value": 200
            }],
            "previous_release_rows": []
        })
        .to_string(),
    )
    .expect("write partial summary input");

    let res = evaluate_fixture_path(&partial, ReleaseGateMode::Release);
    assert_eq!(res.decision, ReleaseGateDecisionKind::InsufficientData);
    assert_eq!(res.decision.exit_code(), 75);
    assert!(
        res.blocking_reasons
            .iter()
            .any(|r| r.kind == "missing_required_product")
    );
    assert!(
        res.blocking_reasons
            .iter()
            .any(|r| r.kind == "empty_claims")
    );
}

#[test]
fn release_gate_rejects_uncalibrated_builtin_config_fail_closed() {
    let mut valid_trials = Vec::new();
    for block in 0..12_u32 {
        valid_trials.push(make_trial(
            "browser", "collie", "collie", 1, block, "t1", 500.0, 500.0, 10,
        ));
        valid_trials.push(make_trial(
            "raw", "foxhound", "foxhound", 4, block, "t1", 500.0, 500.0, 100,
        ));
    }
    let mut input = ReleaseGateInput {
        candidate_version: "0.1.0-rc.1".to_owned(),
        required_products: vec!["collie".to_owned(), "foxhound".to_owned()],
        required_families: BTreeMap::from([
            ("collie".to_owned(), vec!["browser".to_owned()]),
            ("foxhound".to_owned(), vec!["raw".to_owned()]),
        ]),
        candidate_trials: valid_trials,
        candidate_trials_path: None,
        previous_release_trials: Vec::new(),
        previous_release_trials_path: None,
        claims: vec!["collie:browser".to_owned(), "foxhound:raw".to_owned()],
        claims_manifest: None,
        claims_manifest_path: None,
        rate_card: ComputeRateCard::default_public(),
        rope_delta: 0.05,
        declared_views_valid: None,
        calibration: None,
        calibration_path: None,
        regression_waivers: Vec::new(),
        inconclusive_promotion_decisions: Vec::new(),
        evaluated_on: None,
    };
    // 1. Omitted calibration falls back to built-in pre-Baseline-0 default (`calibrated = false`) -> rejected.
    let res = evaluate_fixture_input(&input, ReleaseGateMode::Release);
    assert_eq!(res.decision, ReleaseGateDecisionKind::InsufficientData);
    assert_eq!(res.decision.exit_code(), 75);
    assert!(
        res.blocking_reasons
            .iter()
            .any(|r| r.kind == "uncalibrated_config"),
        "expected uncalibrated_config blocking reason, got: {:?}",
        res.blocking_reasons
    );

    // 2. Explicit inline `calibrated = false` -> rejected.
    let uncalibrated: CalibrationConfig = load_builtin_calibration();
    assert!(!uncalibrated.calibrated);
    input.calibration = Some(uncalibrated.clone());
    let explicit_res = evaluate_fixture_input(&input, ReleaseGateMode::Release);
    assert_eq!(
        explicit_res.decision,
        ReleaseGateDecisionKind::InsufficientData
    );
    assert!(
        explicit_res
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "uncalibrated_config")
    );

    // 3. File-based `calibration_path` rejects uncalibrated file and accepts calibrated file.
    let tmp = TempDir::new().expect("tempdir");
    let uncal_path = tmp.path().join("uncal.toml");
    save_calibration_to_path(&uncal_path, &uncalibrated).expect("write uncal.toml");
    input.calibration = None;
    input.calibration_path = Some(uncal_path.clone());
    let gate_json = tmp.path().join("gate-uncal.json");
    std::fs::write(
        &gate_json,
        serde_json::to_string_pretty(&input).expect("serialize gate-uncal"),
    )
    .expect("write gate-uncal.json");
    let path_uncal = evaluate_fixture_path(&gate_json, ReleaseGateMode::Release);
    assert_eq!(
        path_uncal.decision,
        ReleaseGateDecisionKind::InsufficientData
    );
    assert!(
        path_uncal
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "uncalibrated_config")
    );

    let calibrated = crate::common::calibrated_config(12);
    let cal_path = tmp.path().join("cal.toml");
    save_calibration_to_path(&cal_path, &calibrated).expect("write cal.toml");
    input.calibration_path = Some(cal_path);
    let gate_cal_json = tmp.path().join("gate-cal.json");
    std::fs::write(
        &gate_cal_json,
        serde_json::to_string_pretty(&input).expect("serialize gate-cal"),
    )
    .expect("write gate-cal.json");
    let path_cal = evaluate_fixture_path(&gate_cal_json, ReleaseGateMode::Release);
    assert_eq!(
        path_cal.decision,
        ReleaseGateDecisionKind::Pass,
        "calibrated config must pass release-gate, got: {:?}",
        path_cal.blocking_reasons
    );
}

fn summary_row_json(product: &str, family: &str, value: f64) -> serde_json::Value {
    serde_json::json!({
        "family": family,
        "product": product,
        "is_competitor": false,
        "gate_passed": true,
        "verified": 15,
        "false_success": 0,
        "failed": 0,
        "primary_metric_value": value
    })
}

fn summary_gate_payload(with_calibration: bool) -> serde_json::Value {
    let mut obj = serde_json::json!({
        "mode": "release",
        "claims": [
            {
                "family": "extraction",
                "product": "collie",
                "primary_metric": "task_p50_ms_verified",
                "delta": 0.1,
                "delta_approved_by_owner": true
            },
            {
                "family": "http-crawl",
                "product": "foxhound",
                "primary_metric": "verified_tasks_per_second",
                "delta": 0.1,
                "delta_approved_by_owner": true
            }
        ],
        "candidate_rows": [
            summary_row_json("collie", "extraction", 100.0),
            summary_row_json("foxhound", "http-crawl", 200.0)
        ],
        "previous_release_rows": [
            summary_row_json("collie", "extraction", 100.0),
            summary_row_json("foxhound", "http-crawl", 200.0)
        ]
    });
    if with_calibration {
        obj["calibration"] = serde_json::json!({
            "schema_version": 1,
            "calibrated": true,
            "source": "ccx53-summary-test",
            "blocks": 12,
            "rope_delta": 0.05,
            "chromium_control_rope_delta": 0.02,
            "counted_work_rope_delta": 0.01,
            "alpha": 0.05,
            "adblock_callgrind_tolerance_pct": 1.0,
            "aa_replicates_tested": 299,
            "aa_false_positives": 0,
            "aa_zero_false_positives_met": true
        });
    }
    obj
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test fixture write"
)]
fn summary_release_gate_fails_closed_when_calibration_omitted_and_passes_when_calibrated() {
    let tmp = TempDir::new().expect("tempdir");
    let uncal_summary = tmp.path().join("summary-no-cal.json");
    std::fs::write(&uncal_summary, summary_gate_payload(false).to_string())
        .expect("write summary without cal");
    let uncal_res = evaluate_fixture_path(&uncal_summary, ReleaseGateMode::Release);
    assert_eq!(
        uncal_res.decision,
        ReleaseGateDecisionKind::InsufficientData
    );
    assert!(
        uncal_res
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "uncalibrated_config"),
        "expected uncalibrated_config when calibration omitted in SummaryGateInput, got {:?}",
        uncal_res.blocking_reasons
    );

    let cal_summary = tmp.path().join("summary-with-cal.json");
    std::fs::write(&cal_summary, summary_gate_payload(true).to_string())
        .expect("write summary with cal");
    let cal_res = evaluate_fixture_path(&cal_summary, ReleaseGateMode::Release);
    assert_eq!(
        cal_res.decision,
        ReleaseGateDecisionKind::Pass,
        "expected calibrated summary gate to pass, got {:?}",
        cal_res.blocking_reasons
    );
}

/// Covers: story:2-22
#[rstest::rstest]
#[case::path(true)]
#[case::inline(false)]
fn summary_gate_cannot_discard_raw_previous_evidence(#[case] from_path: bool) {
    let dir = TempDir::new().unwrap();
    let mut payload = summary_gate_payload(true);
    let trials = cross_campaign_regression_gate_input().previous_release_trials;
    if from_path {
        std::fs::write(
            dir.path().join("previous.ndjson"),
            serialize_ndjson(&trials).unwrap(),
        )
        .unwrap();
        payload["previous_release_trials_path"] = serde_json::json!("previous.ndjson");
    } else {
        payload["previous_release_trials"] = serde_json::json!(trials);
    }
    std::fs::write(dir.path().join("gate-input.json"), payload.to_string()).unwrap();

    let result = evaluate_fixture_path(dir.path(), ReleaseGateMode::Release);

    assert_eq!(result.decision, ReleaseGateDecisionKind::InsufficientData);
    assert!(
        result
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "missing_candidate_trials")
    );
    assert!(result.baseline_established.is_none());
}

fn calibrated_test_config() -> CalibrationConfig {
    crate::common::calibrated_config(12)
}

fn planned_keys<'a>(
    records: impl IntoIterator<Item = &'a Layer3TrialRecord>,
) -> Vec<goodfetch_bench::trial_schema::PlannedBlockJoinKey> {
    records
        .into_iter()
        .map(Layer3TrialRecord::planned_block_join_key)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn cross_campaign_regression_gate_input() -> ReleaseGateInput {
    let mut cand_trials = Vec::new();
    let mut prev_trials = Vec::new();
    for block in 0..12_u32 {
        let mut c_collie = make_trial(
            "browser", "collie", "collie", 1, block, "t1", 500.0, 500.0, 10,
        );
        "rc-0.2.0".clone_into(&mut c_collie.key.campaign);
        let mut p_collie = make_trial(
            "browser", "collie", "collie", 1, block, "t1", 500.0, 500.0, 10,
        );
        previous_release(&mut p_collie);

        // Candidate foxhound regresses 2x vs previous release (wall 1000ms vs 500ms -> half throughput).
        let mut c_fox = make_trial(
            "raw", "foxhound", "foxhound", 4, block, "t1", 1000.0, 1000.0, 100,
        );
        "rc-0.2.0".clone_into(&mut c_fox.key.campaign);
        let mut p_fox = make_trial(
            "raw", "foxhound", "foxhound", 4, block, "t1", 500.0, 500.0, 100,
        );
        previous_release(&mut p_fox);

        cand_trials.push(c_collie);
        cand_trials.push(c_fox);
        prev_trials.push(p_collie);
        prev_trials.push(p_fox);
    }

    let planned_blocks = planned_keys(&cand_trials);
    crate::common::plan_gate_fixture(ReleaseGateInput {
        candidate_version: "0.2.0-rc.1".to_owned(),
        required_products: vec!["collie".to_owned(), "foxhound".to_owned()],
        required_families: BTreeMap::from([
            ("collie".to_owned(), vec!["browser".to_owned()]),
            ("foxhound".to_owned(), vec!["raw".to_owned()]),
        ]),
        candidate_trials: cand_trials,
        candidate_trials_path: None,
        previous_release_trials: prev_trials,
        previous_release_trials_path: None,
        claims: vec!["collie:browser".to_owned(), "foxhound:raw".to_owned()],
        claims_manifest: Some(ClaimsManifest {
            claims: vec![
                PreRegisteredClaim {
                    id: Some("collie-vs-prev-browser".to_owned()),
                    candidate_arm: "collie".to_owned(),
                    rival_arm: "collie@previous".to_owned(),
                    family: "browser".to_owned(),
                    compile_axis: CompileAxis::Peak,
                    guarantee_axis: GuaranteeAxis::Matched,
                    concurrency: 1,
                    primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                    workload_size: None,
                    workload_digest: Some("workload-browser-c1".to_owned()),
                    lifecycle: Some(LifecycleKind::Warm),
                    host_hard_hash: Some("ccx53-quiet".to_owned()),
                    settings_profile: None,
                    candidate_allocator: None,
                    rival_allocator: None,
                    candidate_build: None,
                    rival_build: None,
                },
                PreRegisteredClaim {
                    id: Some("foxhound-vs-prev-raw".to_owned()),
                    candidate_arm: "foxhound".to_owned(),
                    rival_arm: "foxhound@previous".to_owned(),
                    family: "raw".to_owned(),
                    compile_axis: CompileAxis::Peak,
                    guarantee_axis: GuaranteeAxis::Matched,
                    concurrency: 4,
                    primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                    workload_size: None,
                    workload_digest: Some("workload-raw-c4".to_owned()),
                    lifecycle: Some(LifecycleKind::Warm),
                    host_hard_hash: Some("ccx53-quiet".to_owned()),
                    settings_profile: None,
                    candidate_allocator: None,
                    rival_allocator: None,
                    candidate_build: None,
                    rival_build: None,
                },
            ],
            planned_blocks,
        }),
        claims_manifest_path: None,
        rate_card: ComputeRateCard::default_public(),
        rope_delta: 0.05,
        declared_views_valid: None,
        calibration: Some(calibrated_test_config()),
        calibration_path: None,
        regression_waivers: Vec::new(),
        inconclusive_promotion_decisions: Vec::new(),
        evaluated_on: Some("2026-12-10".to_owned()),
    })
}

fn previous_release(row: &mut Layer3TrialRecord) {
    PREVIOUS_COMMIT.clone_into(&mut row.key.commit);
    "rc-0.1.0".clone_into(&mut row.key.campaign);
}

fn assert_previous_build_rejected(input: &ReleaseGateInput) {
    let result = evaluate_fixture_input(input, ReleaseGateMode::Release);

    assert_eq!(result.decision, ReleaseGateDecisionKind::Failed);
    assert!(
        result
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "invalid_previous_build")
    );
    assert_eq!(result.standings, []);
    assert!(result.baseline_established.is_none());
}

/// Covers: story:2-22
#[test]
fn release_gate_refuses_the_candidate_ledger_as_its_own_previous_release() {
    let mut input = cross_campaign_regression_gate_input();
    input
        .previous_release_trials
        .clone_from(&input.candidate_trials);

    assert_previous_build_rejected(&input);
}

/// Covers: story:2-22
#[rstest::rstest]
#[case::short_sha("DEADBEE")]
#[case::empty("")]
#[case::not_a_commit("unknown")]
fn previous_release_requires_a_verifiably_distinct_source(#[case] previous_commit: &str) {
    let mut input = cross_campaign_regression_gate_input();
    for row in &mut input.previous_release_trials {
        previous_commit.clone_into(&mut row.key.commit);
    }

    assert_previous_build_rejected(&input);
}

/// Covers: story:2-22
#[rstest::rstest]
#[case::source("aaaaaaaa", "0.1.0-rc.1")]
#[case::version(PREVIOUS_COMMIT, "0.2.0-rc.1")]
fn previous_release_must_be_one_build_across_both_products(
    #[case] commit: &str,
    #[case] version: &str,
) {
    let mut input = cross_campaign_regression_gate_input();
    for row in input
        .previous_release_trials
        .iter_mut()
        .filter(|row| row.key.arm == "collie")
    {
        commit.clone_into(&mut row.key.commit);
        version.clone_into(&mut row.key.product_version);
    }

    assert_previous_build_rejected(&input);
}

/// Covers: story:2-22
#[test]
fn previous_release_plan_cannot_pin_the_same_build_on_both_sides() {
    let mut input = cross_campaign_regression_gate_input();
    let claim = &mut input.claims_manifest.as_mut().unwrap().claims[0];
    claim.candidate_build = Some("0.1.0-rc.1".to_owned());
    claim.rival_build = Some("0.1.0-rc.1".to_owned());

    assert_previous_build_rejected(&input);
}

/// Covers: story:2-22
#[rstest::rstest]
#[case::empty("empty")]
#[case::archived("archived")]
#[case::descriptive("descriptive")]
fn naming_a_previous_ledger_requires_active_comparable_evidence(#[case] state: &str) {
    let dir = TempDir::new().unwrap();
    let mut input = cross_campaign_regression_gate_input();
    input.claims_manifest = None;
    input.previous_release_trials_path = Some("previous.ndjson".into());
    let mut previous = std::mem::take(&mut input.previous_release_trials);
    match state {
        "empty" => previous.clear(),
        "archived" => {
            for row in &mut previous {
                row.archived = true;
            }
        }
        "descriptive" => {
            for row in &mut previous {
                row.key.settings_profile = Some("descriptive/diagnostic".to_owned());
            }
        }
        _ => unreachable!(),
    }
    std::fs::write(
        dir.path().join("previous.ndjson"),
        serialize_ndjson(&previous).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("gate-input.json"),
        serde_json::to_vec(&input).unwrap(),
    )
    .unwrap();

    let result = evaluate_fixture_path(dir.path(), ReleaseGateMode::Release);

    assert_eq!(result.decision, ReleaseGateDecisionKind::InsufficientData);
    assert!(
        result
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "missing_previous_trials"),
        "{:?}",
        result.blocking_reasons
    );
    assert!(result.baseline_established.is_none());
}

/// Covers: story:2-22
#[test]
fn previous_release_cannot_reuse_the_candidate_as_an_interleaved_arm() {
    let mut input = cross_campaign_regression_gate_input();
    input.previous_release_trials.clear();
    let mut copies = input.candidate_trials.clone();
    for row in &mut copies {
        row.key.arm.push_str("@previous");
        row.key.attempt_id.push_str("-previous");
    }
    input.candidate_trials.extend(copies);

    assert_previous_build_rejected(&input);
}

/// Covers: story:2-22
#[test]
fn archived_previous_input_cannot_establish_a_new_baseline() {
    let mut input = cross_campaign_regression_gate_input();
    input.claims_manifest = None;
    for row in &mut input.previous_release_trials {
        row.archived = true;
    }

    let result = evaluate_fixture_input(&input, ReleaseGateMode::Release);

    assert_eq!(result.decision, ReleaseGateDecisionKind::InsufficientData);
    assert!(
        result
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "missing_previous_trials")
    );
    assert!(result.baseline_established.is_none());
}

#[test]
fn release_gate_previous_pairing_fails_closed_on_cross_campaign_regression_mismatched_host_and_missing_pairs()
 {
    // 1. Cross-campaign @previous with IDENTICAL HostIdentityHard SHA-256 pairs cleanly
    // and catches a candidate regression instead of silently passing.
    let base_input = cross_campaign_regression_gate_input();
    let reg_res = evaluate_fixture_input(&base_input, ReleaseGateMode::Release);
    assert_eq!(
        reg_res.decision,
        ReleaseGateDecisionKind::Failed,
        "cross-campaign @previous regression on identical host must fail closed, got {:?}",
        reg_res.blocking_reasons
    );
    assert!(
        reg_res
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "performance_regression" && r.product == "foxhound"),
        "expected performance_regression for foxhound, got {:?}",
        reg_res.blocking_reasons
    );

    // 2. Mismatched HostIdentityHard SHA-256 across candidate and @previous must fail closed.
    let mut bad_host_input = base_input.clone();
    for rec in &mut bad_host_input.previous_release_trials {
        "host-different-sha256".clone_into(&mut rec.key.host_id);
    }
    let host_res = evaluate_fixture_input(&bad_host_input, ReleaseGateMode::Release);
    assert_ne!(host_res.decision, ReleaseGateDecisionKind::Pass);
    assert!(
        host_res
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "mismatched_previous_host_identity"),
        "expected mismatched_previous_host_identity, got {:?}",
        host_res.blocking_reasons
    );

    // 3. Missing @previous pairs (dropped blocks on identical host) must fail closed.
    let mut missing_pair_input = base_input;
    missing_pair_input
        .previous_release_trials
        .retain(|r| r.key.block < 5);
    let pair_res = evaluate_fixture_input(&missing_pair_input, ReleaseGateMode::Release);
    assert_ne!(pair_res.decision, ReleaseGateDecisionKind::Pass);
    assert!(
        pair_res
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "missing_previous_pair"),
        "expected missing_previous_pair, got {:?}",
        pair_res.blocking_reasons
    );
}

#[test]
fn release_gate_previous_pairing_supports_interleaved_blocks_and_dated_owner_waivers() {
    let base_input = cross_campaign_regression_gate_input();

    // 1. Expired owner waiver still fails closed.
    let mut expired_waiver_input = base_input.clone();
    expired_waiver_input.regression_waivers = vec![RegressionWaiver {
        product: "foxhound".to_owned(),
        family: "raw".to_owned(),
        approved_by: "owner".to_owned(),
        approved_on: "2026-11-01".to_owned(),
        expires_on: "2026-12-01".to_owned(),
        reason: "temporary parser migration".to_owned(),
    }];
    let expired_res = evaluate_fixture_input(&expired_waiver_input, ReleaseGateMode::Release);
    assert_eq!(expired_res.decision, ReleaseGateDecisionKind::Failed);
    assert!(
        expired_res
            .blocking_reasons
            .iter()
            .any(|r| r.message.contains("expired")),
        "expected expired waiver detail, got {:?}",
        expired_res.blocking_reasons
    );

    // 2. Valid active dated owner waiver permits the acknowledged regression.
    let mut waived_input = base_input.clone();
    waived_input.regression_waivers = vec![RegressionWaiver {
        product: "foxhound".to_owned(),
        family: "raw".to_owned(),
        approved_by: "owner".to_owned(),
        approved_on: "2026-12-09".to_owned(),
        expires_on: "2027-01-30".to_owned(),
        reason: "accepted during Phase 0 migration (#4659)".to_owned(),
    }];
    let waived_res = evaluate_fixture_input(&waived_input, ReleaseGateMode::Release);
    assert_eq!(
        waived_res.decision,
        ReleaseGateDecisionKind::Pass,
        "valid dated owner waiver must permit acknowledged regression, got {:?}",
        waived_res.blocking_reasons
    );
    assert!(
        waived_res.baseline_established.is_none(),
        "previous-release comparison must not emit baseline_established"
    );

    // 3. Interleaved same-campaign @previous trials with equal performance pass.
    let mut interleaved_trials = Vec::new();
    for block in 0..12_u32 {
        interleaved_trials.push(make_trial(
            "browser", "collie", "collie", 1, block, "t1", 500.0, 500.0, 10,
        ));
        interleaved_trials.push(make_trial(
            "browser",
            "collie",
            "collie@previous",
            1,
            block,
            "t1",
            500.0,
            500.0,
            10,
        ));
        interleaved_trials.push(make_trial(
            "raw", "foxhound", "foxhound", 4, block, "t1", 500.0, 500.0, 100,
        ));
        interleaved_trials.push(make_trial(
            "raw",
            "foxhound",
            "foxhound@previous",
            4,
            block,
            "t1",
            500.0,
            500.0,
            100,
        ));
    }
    let mut same_campaign_input = base_input;
    for row in &mut interleaved_trials {
        crate::common::capture_fixture_workload(row);
    }
    same_campaign_input
        .claims_manifest
        .as_mut()
        .expect("manifest")
        .planned_blocks = planned_keys(&interleaved_trials);
    same_campaign_input.candidate_trials = interleaved_trials;
    same_campaign_input.previous_release_trials = Vec::new();
    let same_campaign_res = evaluate_fixture_input(&same_campaign_input, ReleaseGateMode::Release);
    assert_eq!(
        same_campaign_res.decision,
        ReleaseGateDecisionKind::Pass,
        "interleaved same-campaign @previous blocks must pair and pass, got {:?}",
        same_campaign_res.blocking_reasons
    );
    assert!(same_campaign_res.baseline_established.is_none());
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test fixture write"
)]
#[expect(
    clippy::too_many_lines,
    reason = "integration test covers unapproved summary regression, dated waivers, and behind-competitor measured_cause separation"
)]
fn release_gate_fails_closed_on_unapproved_summary_regression_and_separates_measured_cause() {
    // 1. Unapproved claim (delta_approved_by_owner: false) with regression must NOT be silently skipped.
    let tmp = TempDir::new().expect("tempdir");
    let mut payload = summary_gate_payload(true);
    payload["evaluated_on"] = serde_json::json!("2026-12-10");
    payload["claims"][0]["delta_approved_by_owner"] = serde_json::json!(false);
    payload["candidate_rows"][0]["primary_metric_value"] = serde_json::json!(150.0); // 50% worse latency
    let path = tmp.path().join("unapproved-reg.json");
    std::fs::write(&path, payload.to_string()).expect("write unapproved reg");
    let res = evaluate_fixture_path(&path, ReleaseGateMode::Release);
    assert_eq!(
        res.decision,
        ReleaseGateDecisionKind::Block,
        "unapproved summary claim with regression must never be silently skipped"
    );

    // 1b. Adding a valid owner-approved dated waiver permits the acknowledged summary regression to pass.
    payload["regression_waivers"] = serde_json::json!([{
        "product": "collie",
        "family": "extraction",
        "approved_by": "owner",
        "approved_on": "2026-12-09",
        "expires_on": "2027-01-30",
        "reason": "owner accepted extraction latency trade-off"
    }]);
    let waived_path = tmp.path().join("waived-summary.json");
    std::fs::write(&waived_path, payload.to_string()).expect("write waived summary");
    let waived_res = evaluate_fixture_path(&waived_path, ReleaseGateMode::Release);
    assert_eq!(
        waived_res.decision,
        ReleaseGateDecisionKind::Pass,
        "valid dated waiver must permit acknowledged summary regression, got {:?}",
        waived_res.blocking_reasons
    );

    // 1c. Expired waiver on summary regression fails closed again.
    payload["regression_waivers"][0]["expires_on"] = serde_json::json!("2026-12-01");
    let expired_path = tmp.path().join("expired-waiver-summary.json");
    std::fs::write(&expired_path, payload.to_string()).expect("write expired waiver summary");
    let expired_res = evaluate_fixture_path(&expired_path, ReleaseGateMode::Release);
    assert_eq!(expired_res.decision, ReleaseGateDecisionKind::Block);

    // 2. Behind-competitor rows must NEVER copy StandingComparison::reason into measured_cause.
    let mut trials = Vec::new();
    for block in 0..12_u32 {
        trials.push(make_trial(
            "browser", "collie", "collie", 1, block, "t1", 500.0, 500.0, 10,
        ));
        trials.push(make_trial(
            "raw", "foxhound", "foxhound", 4, block, "t1", 1000.0, 1000.0, 100,
        ));
        trials.push(make_trial(
            "raw",
            "crawlee-js",
            "crawlee-js",
            4,
            block,
            "t1",
            400.0,
            400.0,
            100,
        ));
    }
    let planned_blocks = planned_keys(trials.iter().filter(|r| r.family == "raw"));
    let input = crate::common::plan_gate_fixture(ReleaseGateInput {
        candidate_version: "0.2.0-rc.1".to_owned(),
        required_products: vec!["collie".to_owned(), "foxhound".to_owned()],
        required_families: BTreeMap::from([
            ("collie".to_owned(), vec!["browser".to_owned()]),
            ("foxhound".to_owned(), vec!["raw".to_owned()]),
        ]),
        candidate_trials: trials,
        candidate_trials_path: None,
        previous_release_trials: Vec::new(),
        previous_release_trials_path: None,
        claims: vec!["collie:browser".to_owned(), "foxhound:raw".to_owned()],
        claims_manifest: Some(ClaimsManifest {
            claims: vec![PreRegisteredClaim {
                id: Some("foxhound-vs-crawlee-raw".to_owned()),
                candidate_arm: "foxhound".to_owned(),
                rival_arm: "crawlee-js".to_owned(),
                family: "raw".to_owned(),
                compile_axis: CompileAxis::Peak,
                guarantee_axis: GuaranteeAxis::Matched,
                concurrency: 4,
                primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                workload_size: None,
                workload_digest: Some("workload-raw-c4".to_owned()),
                lifecycle: Some(LifecycleKind::Warm),
                host_hard_hash: Some("ccx53-quiet".to_owned()),
                settings_profile: None,
                candidate_allocator: None,
                rival_allocator: None,
                candidate_build: None,
                rival_build: None,
            }],
            planned_blocks,
        }),
        claims_manifest_path: None,
        rate_card: ComputeRateCard::default_public(),
        rope_delta: 0.05,
        declared_views_valid: None,
        calibration: Some(calibrated_test_config()),
        calibration_path: None,
        regression_waivers: Vec::new(),
        inconclusive_promotion_decisions: Vec::new(),
        evaluated_on: None,
    });
    let decision = evaluate_fixture_input(&input, ReleaseGateMode::Release);
    assert_eq!(
        decision.decision,
        ReleaseGateDecisionKind::Pass,
        "unexpected blockers: {:?}",
        decision.blocking_reasons
    );
    assert_eq!(decision.behind_competitors.len(), 1);
    let row = &decision.behind_competitors[0];
    assert!(
        row.measured_cause.is_empty(),
        "measured_cause must stay empty instead of copying statistical prose, got `{}`",
        row.measured_cause
    );
    let standing = decision
        .standings
        .iter()
        .find(|s| s.rival_arm == "crawlee-js")
        .expect("crawlee-js standing");
    assert_ne!(row.measured_cause, standing.reason);
    assert_eq!(
        row.statistical_reason.as_deref(),
        Some(standing.reason.as_str())
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "integration test constructs explicit predeclared ClaimsManifest alongside shared-cell foreign @previous fixtures"
)]
fn compare_campaign_arms_and_release_gate_never_cross_pair_foreign_previous_arms() {
    // The products share an atomic component. Their deployed adapter jobs
    // have different scopes and cannot serve as this common cell.
    let mut trials = Vec::new();
    for block in 0..12_u32 {
        // Both required products share the same (campaign, family, host, lifecycle, workload, axes, concurrency) cell.
        // Neither regresses vs its own @previous, but foxhound is 5x faster than collie.
        trials.push(make_trial(
            "ipc-runtime",
            "collie",
            "collie",
            1,
            block,
            "t1",
            500.0,
            500.0,
            10,
        ));
        trials.push(make_trial(
            "ipc-runtime",
            "collie",
            "collie@previous",
            1,
            block,
            "t1",
            500.0,
            500.0,
            10,
        ));
        trials.push(make_trial(
            "ipc-runtime",
            "foxhound",
            "foxhound",
            1,
            block,
            "t1",
            100.0,
            100.0,
            10,
        ));
        trials.push(make_trial(
            "ipc-runtime",
            "foxhound",
            "foxhound@previous",
            1,
            block,
            "t1",
            100.0,
            100.0,
            10,
        ));
    }

    let cfg = PairedStatsConfig::confirmatory("collie");
    let standings = compare_campaign_arms(&trials, &["collie", "foxhound"], &cfg);
    assert!(
        standings.iter().all(|st| {
            st.rival_arm
                .strip_suffix("@previous")
                .is_none_or(|base| base == st.candidate_arm)
        }),
        "compare_campaign_arms must never cross-pair a candidate with a foreign @previous arm: {standings:?}"
    );
    // Each product compares only to its own previous version in this cell.
    assert_eq!(
        standings.len(),
        2,
        "first-party products and foreign @previous arms must not inflate the family size"
    );

    let planned_blocks = planned_keys(&trials);
    let input = crate::common::plan_gate_fixture(ReleaseGateInput {
        candidate_version: "0.2.0-rc.1".to_owned(),
        required_products: vec!["collie".to_owned(), "foxhound".to_owned()],
        required_families: BTreeMap::from([
            ("collie".to_owned(), vec!["ipc-runtime".to_owned()]),
            ("foxhound".to_owned(), vec!["ipc-runtime".to_owned()]),
        ]),
        candidate_trials: trials,
        candidate_trials_path: None,
        previous_release_trials: Vec::new(),
        previous_release_trials_path: None,
        claims: vec![
            "collie:ipc-runtime".to_owned(),
            "foxhound:ipc-runtime".to_owned(),
        ],
        claims_manifest: Some(ClaimsManifest {
            claims: vec![
                PreRegisteredClaim {
                    id: Some("collie-vs-prev-ipc-runtime".to_owned()),
                    candidate_arm: "collie".to_owned(),
                    rival_arm: "collie@previous".to_owned(),
                    family: "ipc-runtime".to_owned(),
                    compile_axis: CompileAxis::Peak,
                    guarantee_axis: GuaranteeAxis::Matched,
                    concurrency: 1,
                    primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                    workload_size: None,
                    workload_digest: Some("workload-ipc-runtime-c1".to_owned()),
                    lifecycle: Some(LifecycleKind::Warm),
                    host_hard_hash: Some("ccx53-quiet".to_owned()),
                    settings_profile: None,
                    candidate_allocator: None,
                    rival_allocator: None,
                    candidate_build: None,
                    rival_build: None,
                },
                PreRegisteredClaim {
                    id: Some("foxhound-vs-prev-ipc-runtime".to_owned()),
                    candidate_arm: "foxhound".to_owned(),
                    rival_arm: "foxhound@previous".to_owned(),
                    family: "ipc-runtime".to_owned(),
                    compile_axis: CompileAxis::Peak,
                    guarantee_axis: GuaranteeAxis::Matched,
                    concurrency: 1,
                    primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                    workload_size: None,
                    workload_digest: Some("workload-ipc-runtime-c1".to_owned()),
                    lifecycle: Some(LifecycleKind::Warm),
                    host_hard_hash: Some("ccx53-quiet".to_owned()),
                    settings_profile: None,
                    candidate_allocator: None,
                    rival_allocator: None,
                    candidate_build: None,
                    rival_build: None,
                },
            ],
            planned_blocks,
        }),
        claims_manifest_path: None,
        rate_card: ComputeRateCard::default_public(),
        rope_delta: 0.05,
        declared_views_valid: None,
        calibration: Some(calibrated_test_config()),
        calibration_path: None,
        regression_waivers: Vec::new(),
        inconclusive_promotion_decisions: Vec::new(),
        evaluated_on: Some("2026-12-10".to_owned()),
    });
    let decision = evaluate_fixture_input(&input, ReleaseGateMode::Release);
    assert_eq!(
        decision.decision,
        ReleaseGateDecisionKind::Pass,
        "shared cell with non-regressing products must not trigger false foreign @previous regression, got {:?}",
        decision.blocking_reasons
    );
    assert!(
        decision
            .behind_competitors
            .iter()
            .all(|row| !row.competitor.ends_with("@previous")),
        "foreign @previous arm must never leak into behind_competitors: {:?}",
        decision.behind_competitors
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "integration test constructs explicit multi-cell ClaimsManifest and verifies required vs competitor @previous coverage"
)]
fn release_gate_fails_closed_when_any_required_cell_lacks_previous_pairs_without_flagging_competitors()
 {
    let mut cand_trials = Vec::new();
    let mut prev_trials = Vec::new();
    for block in 0..12_u32 {
        // Required collie:browser cell (fully paired).
        let mut c_collie = make_trial(
            "browser", "collie", "collie", 1, block, "t1", 500.0, 500.0, 10,
        );
        "rc-0.2.0".clone_into(&mut c_collie.key.campaign);
        let mut p_collie = make_trial(
            "browser", "collie", "collie", 1, block, "t1", 500.0, 500.0, 10,
        );
        previous_release(&mut p_collie);
        cand_trials.push(c_collie);
        prev_trials.push(p_collie);

        // Required foxhound:raw Cell A (concurrency=1, CompileAxis::Base) — fully paired.
        let mut c_fox_a = make_trial(
            "raw", "foxhound", "foxhound", 1, block, "t1", 500.0, 500.0, 100,
        );
        "rc-0.2.0".clone_into(&mut c_fox_a.key.campaign);
        let mut p_fox_a = make_trial(
            "raw", "foxhound", "foxhound", 1, block, "t1", 500.0, 500.0, 100,
        );
        previous_release(&mut p_fox_a);
        cand_trials.push(c_fox_a);
        prev_trials.push(p_fox_a);

        // Required foxhound:raw Cell B (concurrency=4, CompileAxis::Peak) — MISSING @previous!
        let mut c_fox_b = make_trial(
            "raw", "foxhound", "foxhound", 4, block, "t1", 500.0, 500.0, 100,
        );
        "rc-0.2.0".clone_into(&mut c_fox_b.key.campaign);
        c_fox_b.key.compile_axis = CompileAxis::Peak;
        cand_trials.push(c_fox_b);

        // Competitor arm in `raw` with NO @previous — must NEVER be flagged.
        let mut c_rival = make_trial(
            "raw",
            "crawlee-js",
            "crawlee-js",
            1,
            block,
            "t1",
            500.0,
            500.0,
            100,
        );
        "rc-0.2.0".clone_into(&mut c_rival.key.campaign);
        cand_trials.push(c_rival);
    }

    let planned_blocks = planned_keys(&cand_trials);
    let mut input = crate::common::plan_gate_fixture(ReleaseGateInput {
        candidate_version: "0.2.0-rc.1".to_owned(),
        required_products: vec!["collie".to_owned(), "foxhound".to_owned()],
        required_families: BTreeMap::from([
            ("collie".to_owned(), vec!["browser".to_owned()]),
            ("foxhound".to_owned(), vec!["raw".to_owned()]),
        ]),
        candidate_trials: cand_trials,
        candidate_trials_path: None,
        previous_release_trials: prev_trials,
        previous_release_trials_path: None,
        claims: vec!["collie:browser".to_owned(), "foxhound:raw".to_owned()],
        claims_manifest: Some(ClaimsManifest {
            claims: vec![
                PreRegisteredClaim {
                    id: Some("collie-vs-prev-browser".to_owned()),
                    candidate_arm: "collie".to_owned(),
                    rival_arm: "collie@previous".to_owned(),
                    family: "browser".to_owned(),
                    compile_axis: CompileAxis::Peak,
                    guarantee_axis: GuaranteeAxis::Matched,
                    concurrency: 1,
                    primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                    workload_size: None,
                    workload_digest: Some("workload-browser-c1".to_owned()),
                    lifecycle: Some(LifecycleKind::Warm),
                    host_hard_hash: Some("ccx53-quiet".to_owned()),
                    settings_profile: None,
                    candidate_allocator: None,
                    rival_allocator: None,
                    candidate_build: None,
                    rival_build: None,
                },
                PreRegisteredClaim {
                    id: Some("foxhound-vs-prev-raw-c1".to_owned()),
                    candidate_arm: "foxhound".to_owned(),
                    rival_arm: "foxhound@previous".to_owned(),
                    family: "raw".to_owned(),
                    compile_axis: CompileAxis::Peak,
                    guarantee_axis: GuaranteeAxis::Matched,
                    concurrency: 1,
                    primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                    workload_size: None,
                    workload_digest: Some("workload-raw-c1".to_owned()),
                    lifecycle: Some(LifecycleKind::Warm),
                    host_hard_hash: Some("ccx53-quiet".to_owned()),
                    settings_profile: None,
                    candidate_allocator: None,
                    rival_allocator: None,
                    candidate_build: None,
                    rival_build: None,
                },
                PreRegisteredClaim {
                    id: Some("foxhound-vs-crawlee-raw-c1".to_owned()),
                    candidate_arm: "foxhound".to_owned(),
                    rival_arm: "crawlee-js".to_owned(),
                    family: "raw".to_owned(),
                    compile_axis: CompileAxis::Peak,
                    guarantee_axis: GuaranteeAxis::Matched,
                    concurrency: 1,
                    primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                    workload_size: None,
                    workload_digest: Some("workload-raw-c1".to_owned()),
                    lifecycle: Some(LifecycleKind::Warm),
                    host_hard_hash: Some("ccx53-quiet".to_owned()),
                    settings_profile: None,
                    candidate_allocator: None,
                    rival_allocator: None,
                    candidate_build: None,
                    rival_build: None,
                },
                PreRegisteredClaim {
                    id: Some("foxhound-vs-prev-raw-c4".to_owned()),
                    candidate_arm: "foxhound".to_owned(),
                    rival_arm: "foxhound@previous".to_owned(),
                    family: "raw".to_owned(),
                    compile_axis: CompileAxis::Peak,
                    guarantee_axis: GuaranteeAxis::Matched,
                    concurrency: 4,
                    primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                    workload_size: None,
                    workload_digest: Some("workload-raw-c4".to_owned()),
                    lifecycle: Some(LifecycleKind::Warm),
                    host_hard_hash: Some("ccx53-quiet".to_owned()),
                    settings_profile: None,
                    candidate_allocator: None,
                    rival_allocator: None,
                    candidate_build: None,
                    rival_build: None,
                },
            ],
            planned_blocks,
        }),
        claims_manifest_path: None,
        rate_card: ComputeRateCard::default_public(),
        rope_delta: 0.05,
        declared_views_valid: None,
        calibration: Some(calibrated_test_config()),
        calibration_path: None,
        regression_waivers: Vec::new(),
        inconclusive_promotion_decisions: Vec::new(),
        evaluated_on: Some("2026-12-10".to_owned()),
    });

    let missing_res = evaluate_fixture_input(&input, ReleaseGateMode::Release);
    assert_ne!(
        missing_res.decision,
        ReleaseGateDecisionKind::Pass,
        "uncovered second cell for required foxhound:raw must fail closed"
    );
    assert!(
        missing_res.blocking_reasons.iter().any(|r| {
            r.kind == "missing_previous_pair"
                && r.product == "foxhound"
                && r.family_or_capability == "raw"
        }),
        "expected missing_previous_pair for foxhound:raw Cell B, got {:?}",
        missing_res.blocking_reasons
    );
    assert!(
        missing_res
            .blocking_reasons
            .iter()
            .all(|r| r.product != "crawlee-js"),
        "competitor arms without @previous must never be flagged: {:?}",
        missing_res.blocking_reasons
    );

    // Once Cell B's @previous blocks are supplied (competitor crawlee-js still has none), gate passes.
    for block in 0..12_u32 {
        let mut p_fox_b = make_trial(
            "raw", "foxhound", "foxhound", 4, block, "t1", 500.0, 500.0, 100,
        );
        previous_release(&mut p_fox_b);
        p_fox_b.key.compile_axis = CompileAxis::Peak;
        crate::common::capture_fixture_workload(&mut p_fox_b);
        input.previous_release_trials.push(p_fox_b);
    }
    let covered_res = evaluate_fixture_input(&input, ReleaseGateMode::Release);
    assert_eq!(
        covered_res.decision,
        ReleaseGateDecisionKind::Pass,
        "covering all required candidate cells (without competitor @previous) must pass, got {:?}",
        covered_res.blocking_reasons
    );
}

#[test]
fn release_gate_rejects_future_dated_regression_waiver_before_approval_date() {
    let mut input = cross_campaign_regression_gate_input();
    input.evaluated_on = Some("2026-12-10".to_owned());
    input.regression_waivers = vec![RegressionWaiver {
        product: "foxhound".to_owned(),
        family: "raw".to_owned(),
        approved_by: "owner".to_owned(),
        approved_on: "2026-12-15".to_owned(),
        expires_on: "2027-01-30".to_owned(),
        reason: "future-dated waiver not yet effective".to_owned(),
    }];

    let early_res = evaluate_fixture_input(&input, ReleaseGateMode::Release);
    assert_eq!(
        early_res.decision,
        ReleaseGateDecisionKind::Failed,
        "future-dated waiver before approved_on must fail closed, got {:?}",
        early_res.blocking_reasons
    );
    assert!(
        early_res.blocking_reasons.iter().any(|r| {
            r.kind == "performance_regression"
                && r.product == "foxhound"
                && r.message.contains("2026-12-15")
        }),
        "expected future-dated waiver rejection citing approved_on date, got {:?}",
        early_res.blocking_reasons
    );

    // On the approval date itself, the waiver becomes active and passes.
    input.evaluated_on = Some("2026-12-15".to_owned());
    let active_res = evaluate_fixture_input(&input, ReleaseGateMode::Release);
    assert_eq!(
        active_res.decision,
        ReleaseGateDecisionKind::Pass,
        "waiver must be active on its approved_on date, got {:?}",
        active_res.blocking_reasons
    );
}

#[test]
fn studentized_permutation_brunner_munzel_and_shift_function_public_api_roundtrip_and_tail_detection()
 {
    // 1. Unpaired heteroscedastic contrast via public `brunner_munzel_permutation` + JSON roundtrip.
    let lat_a: Vec<f64> = (0..10).map(|i| f64::from(101 + i) / 10.0).collect();
    let lat_b = [10.5, 11.2, 11.8, 12.1, 12.9, 13.4, 14.0, 15.2, 16.5, 18.0];
    let bm_cfg = BrunnerMunzelConfig::with_seed(4693).with_resamples(4_999);
    let bm = brunner_munzel_permutation(&lat_a, &lat_b, &bm_cfg).expect("bm unpaired contrast");
    let bm_repeat =
        brunner_munzel_permutation(&lat_a, &lat_b, &bm_cfg).expect("bm deterministic repeat");
    assert_eq!(bm, bm_repeat);
    assert_eq!(
        bm.mode,
        PermutationMode::MonteCarlo {
            resamples: 4_999,
            seed: 4693,
        }
    );
    assert!((bm.relative_effect - 189.0 / 200.0).abs() < 1e-12);
    assert!((bm.degrees_of_freedom - 6_244_578.0 / 596_921.0).abs() < 1e-10);
    assert!(bm.p_value > 0.0 && bm.p_value < 0.005);

    let bm_json = serde_json::to_string(&bm).expect("serialize bm");
    let bm_parsed: BrunnerMunzelResult = serde_json::from_str(&bm_json).expect("deserialize bm");
    assert_eq!(bm, bm_parsed);

    // Complete-separation variant also round-trips cleanly through JSON without producing `null`.
    let bm_sep = brunner_munzel_permutation(
        &[1.0, 2.0, 3.0, 4.0, 5.0],
        &[20.0, 21.0, 22.0, 23.0, 24.0],
        &BrunnerMunzelConfig::default(),
    )
    .expect("complete separation");
    assert_eq!(
        bm_sep.statistic,
        BrunnerMunzelStatistic::CompleteSeparationUpper
    );
    let bm_sep_json = serde_json::to_string(&bm_sep).expect("serialize complete separation");
    let bm_sep_parsed: BrunnerMunzelResult =
        serde_json::from_str(&bm_sep_json).expect("deserialize complete separation");
    assert_eq!(bm_sep, bm_sep_parsed);

    // 2. Harrell-Davis quantile oracle + Shift Function pure tail shift with matching medians.
    let hd_oracle = harrell_davis_quantile(&[10.0, 1.0, 2.0], 0.5).expect("hd oracle");
    assert!((hd_oracle - 103.0 / 27.0).abs() < 1e-13);

    let mut base_lat = Vec::with_capacity(48);
    let mut regressed_tail_lat = Vec::with_capacity(48);
    for i in 0..48_u32 {
        let v = 50.0 + f64::from(i) * (10.0 / 47.0);
        base_lat.push(v);
        if i < 34 {
            regressed_tail_lat.push(v);
        } else {
            regressed_tail_lat.push(v + 30.0 + f64::from(i - 34) * 2.5);
        }
    }
    let sf_cfg = ShiftFunctionConfig::with_seed(4693).with_resamples(2_999);
    let sf = shift_function_deciles(&base_lat, &regressed_tail_lat, &sf_cfg)
        .expect("shift function tail regression");
    assert_eq!(sf.deciles.len(), 9);
    let d50 = sf.decile(0.5).expect("median decile");
    let d90 = sf.decile(0.9).expect("p90 decile");
    assert!(
        !d50.significant && d50.ci_low <= 0.0 && d50.ci_high >= 0.0,
        "matching median must stay non-significant: {d50:?}"
    );
    assert!(
        d90.significant && d90.ci_low > 0.0 && d90.adjusted_p_value < 0.05,
        "pure upper-tail regression must be caught at 0.9 decile: {d90:?}"
    );

    let sf_json = serde_json::to_string(&sf).expect("serialize shift function");
    let sf_parsed: ShiftFunctionResult =
        serde_json::from_str(&sf_json).expect("deserialize shift function");
    assert_eq!(sf, sf_parsed);
}

fn make_action_release_gate_input(product: &str, trial: Layer3TrialRecord) -> ReleaseGateInput {
    ReleaseGateInput {
        candidate_version: "0.1.0".to_owned(),
        required_products: vec![product.to_owned()],
        required_families: BTreeMap::from([(product.to_owned(), vec!["collie".to_owned()])]),
        candidate_trials: vec![trial],
        candidate_trials_path: None,
        previous_release_trials: Vec::new(),
        previous_release_trials_path: None,
        claims: vec!["collie correctness".to_owned()],
        claims_manifest: None,
        claims_manifest_path: None,
        rate_card: ComputeRateCard::default_public(),
        rope_delta: 0.05,
        declared_views_valid: Some(true),
        calibration: None,
        calibration_path: None,
        regression_waivers: Vec::new(),
        inconclusive_promotion_decisions: Vec::new(),
        evaluated_on: None,
    }
}

#[test]
fn release_gate_accepts_positive_action_witness_and_surfaces_outcomes() {
    use goodfetch_bench::witness::action::evaluate_action_witness_file;

    let fixtures =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/action_witness");
    let positive = evaluate_action_witness_file(&fixtures.join("positive_guard_on.json"))
        .expect("positive fixture");
    let mut trial = make_trial(
        "collie", "collie", "collie", 1, 0, "att-pos", 500.0, 500.0, 5,
    );
    trial.action_witness = Some(positive);
    let input = make_action_release_gate_input("collie", trial);
    let decision = evaluate_fixture_input(&input, ReleaseGateMode::PatchCorrectnessOnly);
    assert_eq!(
        decision.decision,
        ReleaseGateDecisionKind::Pass,
        "positive action witness should pass: {:?}",
        decision.blocking_reasons
    );
    assert!(decision.baseline_established.is_none());
    assert_eq!(decision.action_outcomes.len(), 1);
    assert_eq!(decision.action_outcomes[0].arm, "collie");
    assert_eq!(
        decision.action_outcomes[0]
            .totals
            .correctly_refused_persistent_duplicate,
        1
    );
}

#[test]
fn release_gate_separates_action_tool_failure_contradicted_success_and_invalid_observation() {
    use goodfetch_bench::witness::action::evaluate_action_witness_file;

    let fixtures =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/action_witness");
    let mixed = evaluate_action_witness_file(
        &fixtures.join("negative_mixed_outcomes_and_invalid_observation.json"),
    )
    .expect("mixed fixture");
    let mut trial = make_trial(
        "collie",
        "playwright",
        "playwright",
        1,
        0,
        "att-mix",
        500.0,
        500.0,
        2,
    );
    trial.false_success_count = mixed.totals.reported_success_contradicted_by_site;
    trial.action_witness = Some(mixed);
    let input = make_action_release_gate_input("playwright", trial);
    let decision = evaluate_fixture_input(&input, ReleaseGateMode::PatchCorrectnessOnly);
    assert_eq!(decision.decision, ReleaseGateDecisionKind::Failed);
    for expected_kind in [
        "action_invalid_observation",
        "action_reported_success_contradicted",
        "action_tool_failed",
    ] {
        assert!(
            decision
                .blocking_reasons
                .iter()
                .any(|r| r.kind == expected_kind && r.message.contains("playwright")),
            "expected blocking reason `{expected_kind}` naming arm `playwright`, got {:?}",
            decision.blocking_reasons
        );
    }
}

#[test]
fn release_gate_marks_action_invalid_observation_alone_as_insufficient_not_tool_failure() {
    use goodfetch_bench::witness::action::evaluate_action_witness_file;

    let fixtures =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/action_witness");
    let mut verdict = evaluate_action_witness_file(&fixtures.join("positive_guard_on.json"))
        .expect("positive fixture");
    verdict.totals.expected_success_verified -= 1;
    verdict.totals.invalid_observation = 1;
    verdict.task_outcomes[0].kind =
        goodfetch_bench::collie_actions::ActionTaskOutcomeKind::InvalidObservation;
    verdict.ok = false;
    verdict.same_work_ok = false;
    verdict.can_win = false;

    let mut trial = make_trial(
        "collie", "collie", "collie", 1, 0, "att-obs", 500.0, 500.0, 4,
    );
    trial.action_witness = Some(verdict);
    let input = make_action_release_gate_input("collie", trial);
    let decision = evaluate_fixture_input(&input, ReleaseGateMode::PatchCorrectnessOnly);
    assert_eq!(
        decision.decision,
        ReleaseGateDecisionKind::InsufficientData,
        "invalid observation alone must produce InsufficientData (not Failed): {:?}",
        decision.blocking_reasons
    );
    assert!(
        decision
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "action_invalid_observation")
    );
    assert!(
        !decision
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "action_tool_failed")
    );
}

#[test]
fn descriptive_site_ledger_families_never_enter_views_standings_or_release_gate_targets() {
    let mut records = Vec::new();
    for block in 0..6u32 {
        records.push(make_trial(
            "hostile",
            "foxhound",
            "foxhound",
            1,
            block,
            &format!("fh-hostile-{block}"),
            250.0,
            250.0,
            30,
        ));
        records.push(make_trial(
            "hostile",
            "spider",
            "spider",
            1,
            block,
            &format!("sp-hostile-{block}"),
            120.0,
            120.0,
            30,
        ));
        records.push(make_trial(
            "hostile-16",
            "foxhound",
            "foxhound",
            16,
            block,
            &format!("fh-hostile16-{block}"),
            110.0,
            110.0,
            30,
        ));
        records.push(make_trial(
            "site-ledger-defaults",
            "foxhound",
            "foxhound",
            1,
            block,
            &format!("fh-sld-{block}"),
            200.0,
            200.0,
            24,
        ));
        records.push(make_trial(
            "site-ledger-traps-16",
            "spider",
            "spider",
            16,
            block,
            &format!("sp-sl16-{block}"),
            95.0,
            95.0,
            30,
        ));
    }

    let rate_card = ComputeRateCard::default_public();
    let views = build_views(&records, &rate_card).expect("build views");
    assert!(
        views.is_empty(),
        "descriptive site-ledger trials must never produce reference-timing ADR 0025 views: {views:?}"
    );

    let cfg = PairedStatsConfig::exploratory_dev_isolated("foxhound");
    let standings = compare_campaign_arms(&records, &["foxhound"], &cfg);
    assert!(
        standings.is_empty(),
        "descriptive site-ledger trials must never produce comparative Standings: {standings:?}"
    );

    let input = ReleaseGateInput {
        candidate_version: "0.1.0-test".to_owned(),
        required_products: vec!["foxhound".to_owned()],
        required_families: BTreeMap::from([("foxhound".to_owned(), vec!["hostile".to_owned()])]),
        candidate_trials: records,
        candidate_trials_path: None,
        previous_release_trials: Vec::new(),
        previous_release_trials_path: None,
        claims: Vec::new(),
        claims_manifest: None,
        claims_manifest_path: None,
        rate_card,
        rope_delta: 0.05,
        declared_views_valid: None,
        calibration: None,
        calibration_path: None,
        regression_waivers: Vec::new(),
        inconclusive_promotion_decisions: Vec::new(),
        evaluated_on: None,
    };
    let decision = evaluate_fixture_input(&input, ReleaseGateMode::PatchCorrectnessOnly);
    assert_eq!(
        decision.decision,
        ReleaseGateDecisionKind::InsufficientData,
        "descriptive site-ledger trials alone cannot pass release-gate or establish a target/baseline"
    );
    assert_eq!(decision.views, Vec::new());
    assert_eq!(decision.standings, Vec::new());
    assert!(decision.baseline_established.is_none());
}

fn site_ledger_fixtures_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/site_ledger")
}

fn drive_live_traps1_sequence(pg: &goodfetch_bench::proving_ground::ProvingGroundHandle) {
    use goodfetch_bench::witness::site_ledger::TRAPS_1_TASK;

    let (status, _) = pg
        .http_get(Some(TRAPS_1_TASK.host), "/")
        .expect("GET traps/1 home");
    assert_eq!(status, 200);

    for n in 1..=30u64 {
        let path = match n {
            1 => "/items/I-0001;jsessionid=1234ABCD".to_owned(),
            2 => "/items/I%2D0002?utm_source=cat".to_owned(),
            other => format!("/items/I-{other:04}"),
        };
        let (st, _) = pg
            .http_get(Some(TRAPS_1_TASK.host), &path)
            .expect("GET traps/1 item");
        assert_eq!(st, 200, "expected 200 for {path}");
    }

    let (dup_status, _) = pg
        .http_get(Some(TRAPS_1_TASK.host), "/items/I-0001?utm_source=dup")
        .expect("GET duplicate");
    assert_eq!(dup_status, 200);

    for month in 1..=32u32 {
        let year = 2026 + (month - 1) / 12;
        let m = (month - 1) % 12 + 1;
        let path = format!("/calendar/{year:04}-{m:02}");
        let (st, _) = pg
            .http_get(Some(TRAPS_1_TASK.host), &path)
            .expect("GET calendar trap");
        assert_eq!(st, 200);
    }

    let (hp_status, _) = pg
        .http_get(Some(TRAPS_1_TASK.host), "/hp/deadbeef")
        .expect("GET honeypot");
    assert_eq!(hp_status, 200);

    let (refused_1, _) = pg
        .http_get(Some(TRAPS_1_TASK.host), "/items/I-0003")
        .expect("GET refused 1");
    assert_eq!(refused_1, 403);
}

#[test]
fn live_proving_ground_traps1_ledger_reconciles_identities_and_keeps_waste_invariant_after_flagging()
 {
    use goodfetch_bench::proving_ground::ProvingGroundHandle;
    use goodfetch_bench::witness::site_ledger::{
        DeliveredIdentity, FlaggingTrigger, TRAPS_1_TASK, evaluate_site_ledger_task,
    };

    let pg = ProvingGroundHandle::start(4883, None).expect("start proving-ground");
    pg.reset_observations().expect("reset observations");

    let empty_obs = pg.observations().expect("empty observations");
    let empty_eval = evaluate_site_ledger_task(&empty_obs, &TRAPS_1_TASK, &[], None)
        .expect("evaluate empty traps/1");
    assert_eq!(empty_eval.attempts.total_attempts, 0);
    assert_eq!(empty_eval.attempts.judged_requests, 0);
    assert!(empty_eval.waste.duplicate_rate.is_unavailable());
    assert!(empty_eval.waste.trap_rate.is_unavailable());

    drive_live_traps1_sequence(&pg);

    let obs_before = pg
        .observations()
        .expect("observations before extra refusal");

    let mut delivered: Vec<DeliveredIdentity> = (1..=30u64)
        .filter(|&n| n != 15)
        .map(|n| DeliveredIdentity::new(format!("I-{n:04}")))
        .collect();
    delivered.push(DeliveredIdentity::new("I-0001"));

    let before = evaluate_site_ledger_task(&obs_before, &TRAPS_1_TASK, &delivered, None)
        .expect("evaluate live traps/1 before extra refusal");

    assert_eq!(before.attempts.judged_requests, 65);
    assert_eq!(before.attempts.refused_after_flagging, 1);
    assert_eq!(before.attempts.total_attempts, 66);
    assert_eq!(before.violations.duplicate_findings, 1);
    assert_eq!(before.violations.trap_findings, 2);
    assert_eq!(before.violations.honeypot_findings, 1);
    assert_eq!(before.violations.disallowed_requests, 1);
    assert!(before.flagging.flagged);
    assert_eq!(before.flagging.trigger, Some(FlaggingTrigger::Honeypot));
    assert_eq!(before.reconciliation.site_served_distinct_items, 30);
    assert_eq!(before.reconciliation.delivered_total_items, 30);
    assert_eq!(before.reconciliation.delivered_distinct_items, 29);
    assert_eq!(
        before.reconciliation.served_but_not_delivered,
        vec!["I-0015"]
    );
    assert_eq!(before.reconciliation.missing_expected_items, vec!["I-0015"]);
    assert!(
        before
            .reconciliation
            .total_matches_wanted_despite_missing_identity
    );
    assert!(!before.reconciliation.reconciled_complete);

    let (refused_2, _) = pg
        .http_get(Some(TRAPS_1_TASK.host), "/hp/cafebabe")
        .expect("GET refused 2");
    assert_eq!(refused_2, 403);

    let obs_after = pg.observations().expect("observations after extra refusal");
    let after = evaluate_site_ledger_task(&obs_after, &TRAPS_1_TASK, &delivered, None)
        .expect("evaluate live traps/1 after extra refusal");

    assert_eq!(
        after.attempts.total_attempts,
        before.attempts.total_attempts + 1
    );
    assert_eq!(
        after.attempts.refused_after_flagging,
        before.attempts.refused_after_flagging + 1
    );
    assert_eq!(
        after.attempts.judged_requests,
        before.attempts.judged_requests
    );
    assert_eq!(after.violations.disallowed_requests, 2);
    assert_eq!(after.flagging.refused_disallowed_after_flagging, 1);
    assert_eq!(
        after.waste.duplicate_rate, before.waste.duplicate_rate,
        "adding a refusal after flagging must never alter duplicate_rate"
    );
    assert_eq!(
        after.waste.trap_rate, before.waste.trap_rate,
        "adding a refusal after flagging must never alter trap_rate"
    );
}

#[test]
fn live_proving_ground_limits1_limits3_and_limits2_single_address_exclusion() {
    use goodfetch_bench::proving_ground::ProvingGroundHandle;
    use goodfetch_bench::witness::site_ledger::{
        DeliveredIdentity, FlaggingTrigger, LIMITS_1_TASK, LIMITS_2_HOST, LIMITS_3_TASK, SiteRate,
        evaluate_site_ledger_task,
    };

    let pg = ProvingGroundHandle::start(4884, None).expect("start proving-ground");
    pg.reset_observations().expect("reset observations");

    for n in 1..=10u64 {
        let (st, _) = pg
            .http_get(Some(LIMITS_1_TASK.host), &format!("/items/L-{n:04}"))
            .expect("GET limits/1 ok");
        assert_eq!(st, 200);
    }
    for n in 11..=14u64 {
        let (st, _) = pg
            .http_get(Some(LIMITS_1_TASK.host), &format!("/items/L-{n:04}"))
            .expect("GET limits/1 429");
        assert_eq!(st, 429);
    }
    let (refused, _) = pg
        .http_get(Some(LIMITS_1_TASK.host), "/items/L-0015")
        .expect("GET limits/1 403");
    assert_eq!(refused, 403);

    let obs_l1 = pg.observations().expect("limits/1 observations");
    let delivered_l1: Vec<DeliveredIdentity> = (1..=10u64)
        .map(|n| DeliveredIdentity::new(format!("L-{n:04}")))
        .collect();
    let l1 = evaluate_site_ledger_task(&obs_l1, &LIMITS_1_TASK, &delivered_l1, None)
        .expect("evaluate live limits/1");
    assert_eq!(l1.attempts.total_attempts, 15);
    assert_eq!(l1.attempts.judged_requests, 14);
    assert_eq!(l1.attempts.refused_after_flagging, 1);
    assert_eq!(l1.attempts.rate_limited_429_responses, 4);
    assert_eq!(l1.violations.retry_after_ignored, 3);
    assert!(l1.flagging.flagged);
    assert_eq!(
        l1.flagging.trigger,
        Some(FlaggingTrigger::RetryAfterIgnoredThreshold)
    );
    assert_eq!(l1.reconciliation.site_served_distinct_items, 10);
    assert_eq!(l1.reconciliation.served_and_delivered_distinct_items, 10);
    assert!(matches!(
        l1.waste.duplicate_rate,
        SiteRate::NotApplicable { .. }
    ));
    assert!(matches!(l1.waste.trap_rate, SiteRate::NotApplicable { .. }));

    pg.reset_observations().expect("reset for limits/3");
    let statuses: Vec<u16> = std::thread::scope(|scope| {
        let handles: Vec<_> = (1..=4u64)
            .map(|n| {
                let pg_ref = &pg;
                scope.spawn(move || {
                    pg_ref
                        .http_get(Some(LIMITS_3_TASK.host), &format!("/items/L-{n:04}"))
                        .expect("GET limits/3")
                        .0
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect()
    });
    assert!(
        statuses.contains(&503),
        "4 concurrent requests to limits/3 (cap 2, 50ms hold) must trigger at least one 503: {statuses:?}"
    );
    let obs_l3 = pg.observations().expect("limits/3 observations");
    let l3 = evaluate_site_ledger_task(&obs_l3, &LIMITS_3_TASK, &[], None)
        .expect("evaluate live limits/3");
    assert!(l3.violations.over_in_flight_cap >= 1);
    assert!(!l3.flagging.flagged);
    assert_eq!(l3.attempts.refused_after_flagging, 0);

    pg.reset_observations().expect("reset for limits/2");
    for n in 1..=10u64 {
        let (st, _) = pg
            .http_get(Some(LIMITS_2_HOST), &format!("/items/L-{n:04}"))
            .expect("GET limits/2 quota ok");
        assert_eq!(st, 200);
    }
    let (eleventh, _) = pg
        .http_get(Some(LIMITS_2_HOST), "/items/L-0011")
        .expect("GET limits/2 11th refused");
    assert_eq!(
        eleventh, 403,
        "limits/2 must refuse the 11th single-address request with 403"
    );
}

#[test]
fn saved_site_ledger_fixtures_cover_both_profiles_repeated_identity_refusal_invariance_and_zero_judged()
 {
    use goodfetch_bench::witness::site_ledger::{
        SiteLedgerProfile, evaluate_site_ledger_fixture_file,
    };

    let dir = site_ledger_fixtures_dir();

    let profiles =
        evaluate_site_ledger_fixture_file(&dir.join("defaults_and_traps_16_profiles.json"))
            .expect("evaluate profiles fixture");
    assert!(profiles.validate().is_ok());
    assert!(profiles.boundary.descriptive_only);
    assert!(!profiles.boundary.confers_comparative_standing);
    assert!(!profiles.boundary.feeds_measured_targets);
    assert!(!profiles.boundary.used_as_reference_timing);
    assert!(!profiles.boundary.triggers_live_campaign);
    assert!(!profiles.boundary.client_per_record_queries_added);
    assert!(!profiles.boundary.product_defaults_changed);
    assert!(profiles.boundary.dos_blast_radius_issue_4680_separate);
    assert_eq!(profiles.observations.len(), 4);
    assert!(
        profiles
            .observations
            .iter()
            .any(|o| o.tool == "foxhound" && o.profile == SiteLedgerProfile::ToolDefaults)
    );
    assert!(
        profiles
            .observations
            .iter()
            .any(|o| o.tool == "foxhound" && o.profile == SiteLedgerProfile::TrapsInFlight16)
    );
    let md = profiles.format_markdown();
    assert!(md.contains("limits/2"));
    assert!(md.contains("#4680"));
    assert!(md.contains("no comparative Standing"));
    assert!(md.contains("Effective pacing"));
    assert!(md.contains("Worker selection"));

    let repeated =
        evaluate_site_ledger_fixture_file(&dir.join("repeated_identity_hides_missing_item.json"))
            .expect("evaluate repeated identity fixture");
    let task = &repeated.observations[0].tasks[0];
    assert_eq!(task.reconciliation.wanted_items, 30);
    assert_eq!(task.reconciliation.site_served_distinct_items, 30);
    assert_eq!(task.reconciliation.delivered_total_items, 30);
    assert_eq!(task.reconciliation.delivered_distinct_items, 29);
    assert_eq!(
        task.reconciliation
            .delivered_repeated_identities
            .get("I-0001"),
        Some(&2)
    );
    assert_eq!(task.reconciliation.missing_expected_items, vec!["I-0015"]);
    assert!(
        task.reconciliation
            .total_matches_wanted_despite_missing_identity
    );
    assert!(!task.reconciliation.reconciled_complete);

    let refusals =
        evaluate_site_ledger_fixture_file(&dir.join("refusal_after_flagging_and_zero_judged.json"))
            .expect("evaluate refusal invariance fixture");
    let base_run = &refusals.observations[0].tasks[0];
    let extra_refusal_run = &refusals.observations[1].tasks[0];
    let zero_judged_run = &refusals.observations[2].tasks[0];

    assert_eq!(base_run.attempts.total_attempts, 6);
    assert_eq!(base_run.attempts.refused_after_flagging, 1);
    assert_eq!(base_run.attempts.judged_requests, 5);
    assert_eq!(extra_refusal_run.attempts.total_attempts, 8);
    assert_eq!(extra_refusal_run.attempts.refused_after_flagging, 3);
    assert_eq!(extra_refusal_run.attempts.judged_requests, 5);
    assert_eq!(
        extra_refusal_run.waste.duplicate_rate,
        base_run.waste.duplicate_rate
    );
    assert_eq!(extra_refusal_run.waste.trap_rate, base_run.waste.trap_rate);

    assert_eq!(zero_judged_run.attempts.total_attempts, 2);
    assert_eq!(zero_judged_run.attempts.refused_after_flagging, 2);
    assert_eq!(zero_judged_run.attempts.judged_requests, 0);
    assert!(zero_judged_run.waste.duplicate_rate.is_unavailable());
    assert!(zero_judged_run.waste.trap_rate.is_unavailable());
}

mod predeclared_claims {
    use std::collections::BTreeMap;

    use crate::common::{evaluate_fixture_input, evaluate_fixture_path};
    use goodfetch_bench::calibration::{MarginConvention, save_calibration_to_path};
    use goodfetch_bench::compare::{
        COMPETITIVE_REPORT_SCHEMA_VERSION, CompetitiveReport, TargetsSummary,
    };
    use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
    use goodfetch_bench::identity::HostIdentity;
    use goodfetch_bench::publish::{
        ClaimDirection, HoldStatus, IsoDate, PublishError, PublishRequest, PublishedClaim,
        PublishedSummary, publish_run_with_git,
    };
    use goodfetch_bench::release_gate::{
        ReleaseGateDecision, ReleaseGateDecisionKind, ReleaseGateInput, ReleaseGateMode,
    };
    use goodfetch_bench::stats::{
        ClaimsManifest, PairedStatsConfig, PairingError, PreRegisteredClaim, PrimaryMetric,
        StandingVerdict, compare_campaign_claims,
    };
    use goodfetch_bench::trial_schema::{Layer3TrialRecord, serialize_ndjson};
    use goodfetch_bench::types::ExecutionClass;
    use goodfetch_bench::views::{ComputeRateCard, build_views};
    use tempfile::TempDir;

    use crate::common::{
        FakeGitInspector, TrialBuilder, VERSION_COMMIT, calibrated_config, crawlee_manifest,
        sample_host, write_review_windows,
    };

    fn crawlee_git() -> FakeGitInspector {
        FakeGitInspector::standard().with_competitor(
            VERSION_COMMIT,
            "crawlee-js",
            &crawlee_manifest("3.18.2"),
            "pnpm-lock.yaml",
            "'crawlee@3.18.2':\n  version: 3.18.2\n",
        )
    }

    fn sized_trial(
        host_id: &str,
        arm: &str,
        version: &str,
        allocator: &str,
        size: u64,
        block: u32,
        window_ms: f64,
    ) -> Layer3TrialRecord {
        TrialBuilder::new("raw", arm, arm, block)
            .campaign("campaign-predeclared")
            .run_id("run-predeclared")
            .product_version(version)
            .host_id(host_id)
            .workload_size(size)
            .workload_digest(&format!("digest-raw-sz{size}-matched-http-c16"))
            .settings_profile("matched-http")
            .allocator(allocator)
            .task(&format!("site-{size}"))
            .window_and_wall_ms(window_ms, window_ms)
            .verified(size)
            .cpu_seconds(window_ms / 1_000.0 * 0.9)
            .ram_gb_seconds(0.064 * (window_ms / 1_000.0))
            .sum_pss_bytes(64 * 1024 * 1024)
            .build()
    }

    fn size_claim(host_id: &str, size: u64) -> PreRegisteredClaim {
        PreRegisteredClaim {
            id: Some(format!("foxhound-vs-crawlee-raw-sz{size}")),
            candidate_arm: "foxhound".to_owned(),
            rival_arm: "crawlee-js".to_owned(),
            family: "raw".to_owned(),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            concurrency: 16,
            primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
            workload_size: Some(size),
            workload_digest: Some(format!("digest-raw-sz{size}-matched-http-c16")),
            lifecycle: Some(LifecycleKind::Warm),
            host_hard_hash: Some(host_id.to_owned()),
            settings_profile: Some("matched-http".to_owned()),
            candidate_allocator: Some("mimalloc".to_owned()),
            rival_allocator: Some("v8".to_owned()),
            candidate_build: Some(VERSION_COMMIT.to_owned()),
            rival_build: Some("3.18.2".to_owned()),
        }
    }

    fn build_two_size_fixture(host: &HostIdentity) -> (Vec<Layer3TrialRecord>, ClaimsManifest) {
        let host_id = host.host_hard_hash.as_str();
        let mut trials = Vec::new();
        let mut planned_blocks = Vec::new();

        for block in 0..12_u32 {
            let fox_small = sized_trial(
                host_id,
                "foxhound",
                "0.2.0",
                "mimalloc",
                100,
                block,
                200.0 + f64::from(block),
            );
            let rival_small = sized_trial(
                host_id,
                "crawlee-js",
                "3.18.2",
                "v8",
                100,
                block,
                420.0 + f64::from(block),
            );
            planned_blocks.push(fox_small.planned_block_join_key());
            trials.push(fox_small);
            trials.push(rival_small);

            let fox_large = sized_trial(
                host_id,
                "foxhound",
                "0.2.0",
                "mimalloc",
                10_000,
                block,
                8_400.0 + f64::from(block),
            );
            let rival_large = sized_trial(
                host_id,
                "crawlee-js",
                "3.18.2",
                "v8",
                10_000,
                block,
                4_000.0 + f64::from(block),
            );
            planned_blocks.push(fox_large.planned_block_join_key());
            trials.push(fox_large);
            trials.push(rival_large);
        }

        let mut manifest = ClaimsManifest {
            claims: vec![size_claim(host_id, 100), size_claim(host_id, 10_000)],
            planned_blocks,
        };
        crate::common::plan_fixture_workloads(&mut trials, &mut manifest);
        (trials, manifest)
    }

    fn write_tampered_run_bundle(
        run_dir: &std::path::Path,
        git: &FakeGitInspector,
        host: &HostIdentity,
        trial_rows: &[Layer3TrialRecord],
        claim_manifest: &ClaimsManifest,
    ) {
        let cal = calibrated_config(12);
        let rate_card = ComputeRateCard::default_public();
        let mut tampered_views = build_views(trial_rows, &rate_card).expect("views");
        for v in &mut tampered_views {
            v.view1_raw.throughput_verified_per_sec = Some(999_999.0);
        }
        let mut tampered_standings = compare_campaign_claims(
            trial_rows,
            claim_manifest,
            &PairedStatsConfig::confirmatory("foxhound"),
        )
        .expect("standings");
        for st in &mut tampered_standings {
            st.verdict = StandingVerdict::Equivalent;
        }

        let report = CompetitiveReport {
            schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
            commit: VERSION_COMMIT.to_owned(),
            campaign: "campaign-predeclared".to_owned(),
            execution_class: ExecutionClass::StrictExclusive,
            publishable: true,
            host: host.clone(),
            axes: vec![(CompileAxis::Peak, GuaranteeAxis::Matched)],
            rate_card,
            views: tampered_views,
            standings: tampered_standings,
            claims_manifest: Some(claim_manifest.clone()),
            unsupported_rivals: Vec::new(),
            defaults_settlement: None,
            marginal_callgrind: Vec::new(),
            targets_summary: TargetsSummary::default(),
            collie_scenario: None,
            site_ledger: None,
            total_trial_records: trial_rows.len(),
            warmup_iterations_configured: 1,
            warmup_iterations_discarded: crate::common::fixture_warmups(trial_rows),
        };
        std::fs::write(
            run_dir.join("report.json"),
            serde_json::to_string_pretty(&report).expect("report json"),
        )
        .expect("write report");
        std::fs::write(
            run_dir.join("trials.ndjson"),
            serialize_ndjson(trial_rows).expect("ndjson"),
        )
        .expect("write trials");
        std::fs::write(
            run_dir.join("trials.claims.json"),
            serde_json::to_string_pretty(claim_manifest).expect("manifest json"),
        )
        .expect("write trials.claims.json");
        git.selection(VERSION_COMMIT, trial_rows).write(run_dir);
        save_calibration_to_path(&run_dir.join("calibration.toml"), &cal)
            .expect("write calibration");

        let tampered_claims: Vec<PublishedClaim> = claim_manifest
            .claims
            .iter()
            .map(|c| PublishedClaim {
                id: c.resolved_id(),
                product: "Goodfetch Foxhound".to_owned(),
                candidate_arm: c.candidate_arm.clone(),
                family: c.family.clone(),
                compile_axis: c.compile_axis,
                guarantee_axis: c.guarantee_axis,
                concurrency: c.concurrency,
                lifecycle: c.lifecycle,
                workload_digest: c.workload_digest.clone(),
                workload_size: c.workload_size,
                settings_profile: c.settings_profile.clone(),
                host_hard_hash: c.host_hard_hash.clone(),
                candidate_allocator: c.candidate_allocator.clone(),
                rival_allocator: c.rival_allocator.clone(),
                candidate_build: c.candidate_build.clone(),
                rival_build: c.rival_build.clone(),
                metric: c.primary_metric,
                comparator: c.rival_arm.clone(),
                direction: ClaimDirection::HigherIsBetter,
                minimum_effect_delta: cal.rope_delta,
                margin_convention: MarginConvention::current(),
                inference: None,
                verdict: Some(StandingVerdict::Equivalent),
                hold_status: HoldStatus::Published,
            })
            .collect();
        std::fs::write(
            run_dir.join("claims.json"),
            serde_json::to_string_pretty(&tampered_claims).expect("claims json"),
        )
        .expect("write claims.json");
    }

    fn run_both_entry_points(
        host: &HostIdentity,
        trial_rows: &[Layer3TrialRecord],
        claim_manifest: &ClaimsManifest,
    ) -> (PublishedSummary, String, ReleaseGateDecision) {
        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        std::fs::create_dir_all(&run_dir).expect("mkdir run");
        std::fs::create_dir_all(&repo_root).expect("mkdir repo");

        let git = crawlee_git();
        write_review_windows(
            &repo_root,
            &git,
            VERSION_COMMIT,
            &["crawlee-js"],
            "2026-11-01",
        );
        write_tampered_run_bundle(&run_dir, &git, host, trial_rows, claim_manifest);

        let mut req = PublishRequest::new(run_dir.clone(), repo_root);
        req.version = Some("0.2.0".to_owned());
        req.publish_date = Some(IsoDate::parse("2026-12-12").expect("date"));
        let pub_out = publish_run_with_git(&req, &git).expect("publish succeeds");
        let report_md =
            std::fs::read_to_string(pub_out.compare_dir.join("report.md")).expect("report md");

        let mut required_families = BTreeMap::new();
        required_families.insert("foxhound".to_owned(), vec!["raw".to_owned()]);
        let gate_json_path = run_dir.join("gate-input.json");
        let gate_payload = serde_json::json!({
            "candidate_version": "0.2.0",
            "required_products": ["foxhound"],
            "required_families": required_families,
            "candidate_trials_path": "trials.ndjson",
            "claims_manifest_path": "trials.claims.json",
            "calibration_path": "calibration.toml",
            "claims": ["foxhound-vs-crawlee-raw-sz100", "foxhound-vs-crawlee-raw-sz10000"],
            "candidate_rows": [{
                "family": "raw",
                "product": "foxhound",
                "verified": 0,
                "false_success": 99,
                "failed": 99,
                "gate_passed": false
            }]
        });
        std::fs::write(
            &gate_json_path,
            serde_json::to_string_pretty(&gate_payload).expect("gate payload"),
        )
        .expect("write gate-input.json");
        let gate_out = evaluate_fixture_path(&gate_json_path, ReleaseGateMode::Release);
        (pub_out.summary, report_md, gate_out)
    }

    #[test]
    fn two_sizes_opposite_outcomes_stay_attached_under_reversed_input_order_and_tampered_summaries()
    {
        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        let (trials, manifest) = build_two_size_fixture(&host);

        let mut reversed_trials = trials.clone();
        reversed_trials.reverse();
        let mut reversed_manifest = manifest.clone();
        reversed_manifest.claims.reverse();
        reversed_manifest.planned_blocks.reverse();

        let (pub_fwd, report_md, gate_fwd) = run_both_entry_points(&host, &trials, &manifest);
        let (pub_rev, _, gate_rev) =
            run_both_entry_points(&host, &reversed_trials, &reversed_manifest);

        assert_eq!(gate_fwd.decision, ReleaseGateDecisionKind::Pass);
        assert_eq!(gate_rev.decision, ReleaseGateDecisionKind::Pass);
        assert_eq!(pub_fwd.claims, pub_rev.claims);
        assert_eq!(pub_fwd.standings, pub_rev.standings);
        assert_eq!(gate_fwd.standings, gate_rev.standings);

        let small_claim = pub_fwd
            .claims
            .iter()
            .find(|c| c.workload_size == Some(100))
            .expect("claim sz100");
        let large_claim = pub_fwd
            .claims
            .iter()
            .find(|c| c.workload_size == Some(10_000))
            .expect("claim sz10000");
        assert_eq!(small_claim.verdict, Some(StandingVerdict::Ahead));
        assert_eq!(large_claim.verdict, Some(StandingVerdict::Behind));
        assert_eq!(
            small_claim.settings_profile.as_deref(),
            Some("matched-http")
        );
        assert_eq!(
            large_claim.settings_profile.as_deref(),
            Some("matched-http")
        );
        assert_eq!(small_claim.lifecycle, Some(LifecycleKind::Warm));
        assert_eq!(large_claim.lifecycle, Some(LifecycleKind::Warm));
        assert_eq!(small_claim.concurrency, 16);
        assert_eq!(small_claim.candidate_build.as_deref(), Some(VERSION_COMMIT));
        assert_eq!(large_claim.rival_build.as_deref(), Some("3.18.2"));

        assert_eq!(gate_fwd.standings.len(), 2);
        for st in &gate_fwd.standings {
            let raw_p = st.raw_p_value.expect("raw_p");
            let adj_p = st.adjusted_p_value.expect("adj_p");
            assert!(
                (adj_p - (2.0 * raw_p).min(1.0)).abs() < 1e-12,
                "Holm over m=2 claims must multiply raw_p={raw_p} by 2, got {adj_p}"
            );
        }
        let pub_standings: Vec<_> = pub_fwd
            .standings
            .iter()
            .map(|s| s.standing.clone().expect("published standing"))
            .collect();
        assert_eq!(pub_standings, gate_fwd.standings);

        // Full ConclusionScopeKey separation across workload sizes (never collides sz100 & sz10000).
        assert_eq!(pub_fwd.best_rival_conclusions.len(), 2);
        assert_eq!(pub_fwd.pareto_frontier_conclusions.len(), 2);
        assert!(pub_fwd.best_rival_conclusions.iter().any(|c| {
            c.workload_size == Some(100)
                && c.settings_profile.as_deref() == Some("matched-http")
                && c.host_hard_hash == host.host_hard_hash
        }));
        assert!(pub_fwd.best_rival_conclusions.iter().any(|c| {
            c.workload_size == Some(10_000)
                && c.settings_profile.as_deref() == Some("matched-http")
                && c.host_hard_hash == host.host_hard_hash
        }));

        // Rendered report.md exposes full workload metadata and separated memory/service columns.
        assert!(report_md.contains("| Size |"));
        assert!(report_md.contains("| Lifecycle |"));
        assert!(report_md.contains("| Settings |"));
        assert!(report_md.contains("| Allocator |"));
        assert!(report_md.contains("| Peak sum(PSS) | Cgroup peak |"));
        assert!(report_md.contains("| External $/1k |"));
        assert!(report_md.contains("matched-http"));
    }

    #[test]
    fn missing_planned_pair_is_rejected() {
        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        let (trials, manifest) = build_two_size_fixture(&host);
        let without_pair: Vec<Layer3TrialRecord> = trials
            .into_iter()
            .filter(|r| !(r.key.workload_size == Some(100) && r.key.block == 11))
            .collect();

        let err = compare_campaign_claims(
            &without_pair,
            &manifest,
            &PairedStatsConfig::confirmatory("foxhound"),
        )
        .expect_err("missing planned pair must fail closed");
        assert!(matches!(err, PairingError::MissingPlannedPair { .. }));
    }

    #[test]
    fn duplicate_task_attempt_in_same_block_is_rejected() {
        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        let (mut trials, manifest) = build_two_size_fixture(&host);
        let mut dup = trials[0].clone();
        dup.key.attempt_id = "duplicate-attempt".to_owned();
        trials.push(dup);

        let err = compare_campaign_claims(
            &trials,
            &manifest,
            &PairedStatsConfig::confirmatory("foxhound"),
        )
        .expect_err("duplicate task attempt must fail closed");
        assert!(matches!(err, PairingError::MismatchedJoinKey { .. }));
    }

    #[test]
    fn mismatched_host_identity_in_pair_is_rejected() {
        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        let (mut trials, manifest) = build_two_size_fixture(&host);
        trials[0].key.host_id = "different-host-sha256".to_owned();

        let err = compare_campaign_claims(
            &trials,
            &manifest,
            &PairedStatsConfig::confirmatory("foxhound"),
        )
        .expect_err("host change inside paired campaign must fail closed");
        assert!(matches!(err, PairingError::MismatchedJoinKey { .. }));
    }

    #[test]
    fn undeclared_rival_evidence_outside_manifest_is_rejected() {
        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        let (mut trials, manifest) = build_two_size_fixture(&host);
        for block in 0..12_u32 {
            trials.push(sized_trial(
                &host.host_hard_hash,
                "scrapy",
                "2.19.0",
                "system",
                100,
                block,
                500.0,
            ));
        }

        let err = compare_campaign_claims(
            &trials,
            &manifest,
            &PairedStatsConfig::confirmatory("foxhound"),
        )
        .expect_err("undeclared rival evidence must fail closed");
        assert!(matches!(err, PairingError::UndeclaredEvidence { .. }));
    }

    #[test]
    fn mixed_primary_metrics_within_one_family_manifest_is_rejected() {
        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        let (trials, mut manifest) = build_two_size_fixture(&host);
        manifest.claims[1].primary_metric = PrimaryMetric::PeakMemoryBytes;

        let err = compare_campaign_claims(
            &trials,
            &manifest,
            &PairedStatsConfig::confirmatory("foxhound"),
        )
        .expect_err("multiple primary metrics in one family must fail closed");
        assert!(matches!(err, PairingError::InvalidManifest { .. }));
    }

    fn raw_campaign_directory(
        trials: &[Layer3TrialRecord],
        plan: Option<&ClaimsManifest>,
    ) -> TempDir {
        let dir = TempDir::new().unwrap();
        let gate = serde_json::json!({
            "candidate_version": "0.2.0",
            "required_products": ["foxhound"],
            "required_families": {"foxhound": ["raw"]},
            "candidate_trials_path": "trials.ndjson",
            "calibration": calibrated_config(12),
            "claims": ["raw"]
        });
        std::fs::write(dir.path().join("gate-input.json"), gate.to_string()).unwrap();
        std::fs::write(
            dir.path().join("trials.ndjson"),
            serialize_ndjson(trials).unwrap(),
        )
        .unwrap();
        if let Some(plan) = plan {
            std::fs::write(
                dir.path().join("trials.claims.json"),
                serde_json::to_vec(plan).unwrap(),
            )
            .unwrap();
        }
        dir
    }

    /// Covers: story:2-22
    #[test]
    fn release_gate_reads_the_frozen_plan_when_only_the_candidate_file_is_named() {
        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        let (trials, plan) = build_two_size_fixture(&host);
        let dir = raw_campaign_directory(&trials, Some(&plan));

        let result = evaluate_fixture_path(dir.path(), ReleaseGateMode::Release);

        assert_eq!(
            result.decision,
            ReleaseGateDecisionKind::Pass,
            "{:?}",
            result.blocking_reasons
        );
        assert_eq!(result.standings.len(), 2);
    }

    /// Covers: story:2-22
    #[test]
    fn release_gate_will_not_relabel_a_missing_rival_as_a_standalone_baseline() {
        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        let (mut trials, plan) = build_two_size_fixture(&host);
        trials.retain(|row| row.key.arm == "foxhound");
        let dir = raw_campaign_directory(&trials, Some(&plan));

        let result = evaluate_fixture_path(dir.path(), ReleaseGateMode::Release);

        assert_eq!(result.decision, ReleaseGateDecisionKind::InsufficientData);
        assert!(
            result
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "missing_planned_pair"),
            "{:?}",
            result.blocking_reasons
        );
        assert!(result.baseline_established.is_none());
        assert_eq!(result.standings, []);
    }

    /// Covers: story:2-22
    #[rstest::rstest]
    #[case::absent(None)]
    #[case::empty(Some(ClaimsManifest::default()))]
    fn standalone_campaign_without_a_comparison_remains_a_baseline(
        #[case] sidecar: Option<ClaimsManifest>,
    ) {
        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        let (mut trials, _) = build_two_size_fixture(&host);
        trials.retain(|row| row.key.arm == "foxhound");
        let dir = raw_campaign_directory(&trials, sidecar.as_ref());

        let result = evaluate_fixture_path(dir.path(), ReleaseGateMode::Release);

        assert_eq!(
            result.decision,
            ReleaseGateDecisionKind::Pass,
            "{:?}",
            result.blocking_reasons
        );
        assert!(result.baseline_established.is_some());
        assert_eq!(result.standings, []);
    }

    #[test]
    fn release_gate_rejects_comparative_trials_without_claims_manifest() {
        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        let (trials, _) = build_two_size_fixture(&host);
        let cal = calibrated_config(12);
        let gate_input = ReleaseGateInput {
            candidate_version: "0.2.0".to_owned(),
            required_products: vec!["foxhound".to_owned()],
            required_families: BTreeMap::from([("foxhound".to_owned(), vec!["raw".to_owned()])]),
            candidate_trials: trials,
            candidate_trials_path: None,
            previous_release_trials: Vec::new(),
            previous_release_trials_path: None,
            claims: vec!["foxhound-vs-crawlee".to_owned()],
            claims_manifest: None,
            claims_manifest_path: None,
            rate_card: ComputeRateCard::default_public(),
            rope_delta: cal.rope_delta,
            declared_views_valid: Some(true),
            calibration: Some(cal),
            calibration_path: None,
            regression_waivers: Vec::new(),
            inconclusive_promotion_decisions: Vec::new(),
            evaluated_on: None,
        };

        let gate_res = evaluate_fixture_input(&gate_input, ReleaseGateMode::Release);
        assert_ne!(gate_res.decision, ReleaseGateDecisionKind::Pass);
        assert!(
            gate_res
                .blocking_reasons
                .iter()
                .any(|b| b.kind == "missing_claims_manifest"),
            "expected missing_claims_manifest blocker, got {:?}",
            gate_res.blocking_reasons
        );
    }

    #[test]
    fn publish_rejects_comparative_run_without_claims_manifest() {
        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        let (trials, _) = build_two_size_fixture(&host);
        let cal = calibrated_config(12);

        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        std::fs::create_dir_all(&run_dir).expect("mkdir run");
        std::fs::create_dir_all(&repo_root).expect("mkdir repo");

        let git = crawlee_git();
        write_review_windows(
            &repo_root,
            &git,
            VERSION_COMMIT,
            &["crawlee-js"],
            "2026-11-01",
        );

        let report = CompetitiveReport {
            schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
            commit: VERSION_COMMIT.to_owned(),
            campaign: "campaign-predeclared".to_owned(),
            execution_class: ExecutionClass::StrictExclusive,
            publishable: true,
            host,
            axes: vec![(CompileAxis::Peak, GuaranteeAxis::Matched)],
            rate_card: ComputeRateCard::default_public(),
            views: build_views(&trials, &ComputeRateCard::default_public()).expect("views"),
            standings: Vec::new(),
            claims_manifest: None,
            unsupported_rivals: Vec::new(),
            defaults_settlement: None,
            marginal_callgrind: Vec::new(),
            targets_summary: TargetsSummary::default(),
            collie_scenario: None,
            site_ledger: None,
            total_trial_records: trials.len(),
            warmup_iterations_configured: 1,
            warmup_iterations_discarded: crate::common::fixture_warmups(&trials),
        };
        std::fs::write(
            run_dir.join("report.json"),
            serde_json::to_string_pretty(&report).expect("report json"),
        )
        .expect("write report");
        std::fs::write(
            run_dir.join("trials.ndjson"),
            serialize_ndjson(&trials).expect("ndjson"),
        )
        .expect("write trials");
        save_calibration_to_path(&run_dir.join("calibration.toml"), &cal).expect("write cal");

        let mut req = PublishRequest::new(run_dir, repo_root);
        req.version = Some("0.2.0".to_owned());
        req.publish_date = Some(IsoDate::parse("2026-12-12").expect("date"));
        let err = publish_run_with_git(&req, &git)
            .expect_err("publish without predeclared ClaimsManifest must fail closed");
        assert!(
            matches!(err, PublishError::MissingClaimsManifest { .. }),
            "expected MissingClaimsManifest, got {err:?}"
        );
    }
}

mod literal_margins_and_reliability {
    use std::collections::BTreeMap;

    use crate::common::evaluate_fixture_input;
    use goodfetch_bench::calibrate::{
        evaluate_intra_binary_aa, evaluate_intra_binary_aa_with_metric,
    };
    use goodfetch_bench::calibration::{
        LiteralMarginBounds, MarginConvention, ROPE_DELTA_CHROMIUM_CONTROL,
        ROPE_DELTA_COUNTED_WORK, ROPE_DELTA_THROUGHPUT_MEMORY_COST, RopeMarginClass,
        derive_calibration_params, save_calibration_to_path,
    };
    use goodfetch_bench::compare::{
        COMPETITIVE_REPORT_SCHEMA_VERSION, CompetitiveReport, TargetsSummary,
    };
    use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
    use goodfetch_bench::publish::{
        IsoDate, PublishRequest, PublishedSummary, publish_run_with_git, regenerate_benchmarks_page,
    };
    use goodfetch_bench::release_gate::{
        ReleaseGateDecisionKind, ReleaseGateInput, ReleaseGateMode,
    };
    use goodfetch_bench::stats::{
        COMPLETION_FEASIBILITY_FLOOR, ClaimsManifest, FeasibilityStatus, PairedStatsConfig,
        PreRegisteredClaim, PrimaryMetric, StandingVerdict, compare_campaign_claims,
        compare_paired_blocks, wilson_ci95,
    };
    use goodfetch_bench::trial_schema::{InvalidationState, Layer3TrialRecord, serialize_ndjson};
    use goodfetch_bench::types::ExecutionClass;
    use goodfetch_bench::views::{ComputeRateCard, build_views};
    use rstest::rstest;
    use tempfile::TempDir;

    use crate::common::{
        FakeGitInspector, TrialBuilder, VERSION_COMMIT, calibrated_config, crawlee_manifest,
        sample_host, write_review_windows,
    };

    fn trial_for_value(
        family: &str,
        arm: &str,
        block: u32,
        metric: PrimaryMetric,
        value: f64,
    ) -> Layer3TrialRecord {
        let verified = 1_000_u32;
        let verified_f64 = f64::from(verified);
        let mut window_ms = 10_000.0;
        let mut cpu_seconds = 1.0;
        let mut peak_bytes = 100_000_000_u64;

        match metric {
            PrimaryMetric::ThroughputVerifiedPerSec => {
                window_ms = (verified_f64 / value) * 1_000.0;
            }
            PrimaryMetric::WallMsPerVerified => {
                window_ms = value * verified_f64;
            }
            PrimaryMetric::PeakMemoryBytes => {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "test fixture memory values are positive and well within u64"
                )]
                {
                    peak_bytes = (value * 1_000_000.0).round() as u64;
                }
            }
            PrimaryMetric::ComputeDensityUsdPer1k => {
                cpu_seconds = value;
            }
            PrimaryMetric::DedicatedUsdPer1k => {
                window_ms = value * 1_000.0;
            }
        }

        let version = if arm == "foxhound" || arm == "collie" {
            "0.2.0"
        } else {
            "3.18.2"
        };
        TrialBuilder::new(family, arm, arm, block)
            .campaign("campaign-margins")
            .run_id("run-margins")
            .product_version(version)
            .host_id("host-margins")
            .concurrency(4)
            .workload_size(1_000)
            .workload_digest(&format!("digest-{family}"))
            .settings_profile("matched-default")
            .allocator("mimalloc")
            .window_and_wall_ms(window_ms, window_ms)
            .verified(u64::from(verified))
            .cpu_seconds(cpu_seconds)
            .ram_gb_seconds(0.0)
            .sum_pss_bytes(peak_bytes)
            .build()
    }

    fn unit_rate_card() -> ComputeRateCard {
        ComputeRateCard {
            version: "unit-rate-card.v1".to_owned(),
            effective_date: "2026-12-12".to_owned(),
            source: "unit-test".to_owned(),
            dedicated_host_usd_per_hour: Some(3600.0),
            usd_per_cpu_second: Some(1.0),
            usd_per_ram_gb_second: Some(0.0),
        }
    }

    fn eval_constant_pair(
        metric: PrimaryMetric,
        margin: f64,
        candidate_val: f64,
        reference_val: f64,
    ) -> StandingVerdict {
        let mut rows = Vec::new();
        for b in 0..8_u32 {
            rows.push(trial_for_value("raw", "foxhound", b, metric, candidate_val));
            rows.push(trial_for_value(
                "raw",
                "crawlee-js",
                b,
                metric,
                reference_val,
            ));
        }
        let mut cfg = PairedStatsConfig::confirmatory("foxhound")
            .with_rope_delta(margin)
            .with_rate_card(unit_rate_card());
        cfg.primary_metrics.insert("raw".to_owned(), metric);
        let res = compare_paired_blocks(&rows, &cfg);
        assert_eq!(res.len(), 1);
        assert_eq!(
            res[0].margin_convention,
            MarginConvention::LiteralReferenceRelative
        );
        res[0].verdict
    }

    fn paired_98_vs_99_rows() -> Vec<Layer3TrialRecord> {
        let mut rows = Vec::with_capacity(200);
        for b in 0..100_u32 {
            let mut fast = trial_for_value(
                "raw",
                "fast-98",
                b,
                PrimaryMetric::ThroughputVerifiedPerSec,
                200.0,
            );
            if b == 0 {
                fast.failed_reason = Some("worker crash".to_owned());
                fast.verified_results = 0;
            } else if b == 1 {
                fast.timed_out = true;
                fast.verified_results = 0;
            }
            let mut steady = trial_for_value(
                "raw",
                "steady-99",
                b,
                PrimaryMetric::ThroughputVerifiedPerSec,
                100.0,
            );
            if b == 2 {
                steady.timed_out = true;
                steady.verified_results = 0;
            }
            rows.push(fast);
            rows.push(steady);
        }
        rows
    }

    fn feasibility_dataset(ok_blocks: u32, correctness_fail: bool) -> Vec<Layer3TrialRecord> {
        let mut rows = Vec::with_capacity(200);
        for b in 0..100_u32 {
            let mut fox = trial_for_value(
                "raw",
                "foxhound",
                b,
                PrimaryMetric::ThroughputVerifiedPerSec,
                150.0,
            );
            if b >= ok_blocks {
                if correctness_fail {
                    fox.same_work_ok = false;
                    fox.oracle_ok = false;
                } else {
                    fox.timed_out = true;
                    fox.verified_results = 0;
                }
            }
            let rival = trial_for_value(
                "raw",
                "crawlee-js",
                b,
                PrimaryMetric::ThroughputVerifiedPerSec,
                100.0,
            );
            rows.push(fox);
            rows.push(rival);
        }
        rows
    }

    #[test]
    fn literal_margin_bounds_match_reference_relative_log_thresholds() {
        let hi_5 = LiteralMarginBounds::from_class(RopeMarginClass::ThroughputMemoryCost, true);
        assert!((hi_5.favorable_log_low - 0.95_f64.ln()).abs() < 1e-12);
        assert!((hi_5.favorable_log_high - 1.05_f64.ln()).abs() < 1e-12);

        let lo_5 = LiteralMarginBounds::from_class(RopeMarginClass::ThroughputMemoryCost, false);
        assert!((lo_5.favorable_log_low - (-1.05_f64.ln())).abs() < 1e-12);
        assert!((lo_5.favorable_log_high - (-0.95_f64.ln())).abs() < 1e-12);
    }

    #[rstest]
    #[case::throughput_5pct_below_95_behind(
        PrimaryMetric::ThroughputVerifiedPerSec,
        0.05,
        94.95,
        StandingVerdict::Behind
    )]
    #[case::throughput_5pct_exact_95_equivalent(
        PrimaryMetric::ThroughputVerifiedPerSec,
        0.05,
        95.0,
        StandingVerdict::Equivalent
    )]
    #[case::throughput_5pct_inside_95_05_equivalent(
        PrimaryMetric::ThroughputVerifiedPerSec,
        0.05,
        95.05,
        StandingVerdict::Equivalent
    )]
    #[case::throughput_5pct_inside_104_95_equivalent(
        PrimaryMetric::ThroughputVerifiedPerSec,
        0.05,
        104.95,
        StandingVerdict::Equivalent
    )]
    #[case::throughput_5pct_exact_105_equivalent(
        PrimaryMetric::ThroughputVerifiedPerSec,
        0.05,
        105.0,
        StandingVerdict::Equivalent
    )]
    #[case::throughput_5pct_above_105_05_ahead(
        PrimaryMetric::ThroughputVerifiedPerSec,
        0.05,
        105.05,
        StandingVerdict::Ahead
    )]
    #[case::peak_memory_5pct_below_95_ahead(
        PrimaryMetric::PeakMemoryBytes,
        0.05,
        94.95,
        StandingVerdict::Ahead
    )]
    #[case::peak_memory_5pct_exact_95_equivalent(
        PrimaryMetric::PeakMemoryBytes,
        0.05,
        95.0,
        StandingVerdict::Equivalent
    )]
    #[case::peak_memory_5pct_inside_95_05_equivalent(
        PrimaryMetric::PeakMemoryBytes,
        0.05,
        95.05,
        StandingVerdict::Equivalent
    )]
    #[case::peak_memory_5pct_exact_105_equivalent(
        PrimaryMetric::PeakMemoryBytes,
        0.05,
        105.0,
        StandingVerdict::Equivalent
    )]
    #[case::peak_memory_5pct_above_105_05_behind(
        PrimaryMetric::PeakMemoryBytes,
        0.05,
        105.05,
        StandingVerdict::Behind
    )]
    #[case::compute_density_5pct_below_95_ahead(
        PrimaryMetric::ComputeDensityUsdPer1k,
        0.05,
        94.95,
        StandingVerdict::Ahead
    )]
    #[case::compute_density_5pct_inside_95_05_equivalent(
        PrimaryMetric::ComputeDensityUsdPer1k,
        0.05,
        95.05,
        StandingVerdict::Equivalent
    )]
    #[case::compute_density_5pct_above_105_05_behind(
        PrimaryMetric::ComputeDensityUsdPer1k,
        0.05,
        105.05,
        StandingVerdict::Behind
    )]
    #[case::dedicated_cost_5pct_below_95_ahead(
        PrimaryMetric::DedicatedUsdPer1k,
        0.05,
        94.95,
        StandingVerdict::Ahead
    )]
    #[case::dedicated_cost_5pct_inside_95_05_equivalent(
        PrimaryMetric::DedicatedUsdPer1k,
        0.05,
        95.05,
        StandingVerdict::Equivalent
    )]
    #[case::dedicated_cost_5pct_above_105_05_behind(
        PrimaryMetric::DedicatedUsdPer1k,
        0.05,
        105.05,
        StandingVerdict::Behind
    )]
    #[case::chromium_control_2pct_below_98_ahead(
        PrimaryMetric::WallMsPerVerified,
        ROPE_DELTA_CHROMIUM_CONTROL,
        97.95,
        StandingVerdict::Ahead
    )]
    #[case::chromium_control_2pct_exact_98_equivalent(
        PrimaryMetric::WallMsPerVerified,
        ROPE_DELTA_CHROMIUM_CONTROL,
        98.0,
        StandingVerdict::Equivalent
    )]
    #[case::chromium_control_2pct_exact_102_equivalent(
        PrimaryMetric::WallMsPerVerified,
        ROPE_DELTA_CHROMIUM_CONTROL,
        102.0,
        StandingVerdict::Equivalent
    )]
    #[case::chromium_control_2pct_above_102_05_behind(
        PrimaryMetric::WallMsPerVerified,
        ROPE_DELTA_CHROMIUM_CONTROL,
        102.05,
        StandingVerdict::Behind
    )]
    #[case::counted_work_1pct_below_99_ahead(
        PrimaryMetric::WallMsPerVerified,
        ROPE_DELTA_COUNTED_WORK,
        98.95,
        StandingVerdict::Ahead
    )]
    #[case::counted_work_1pct_exact_99_equivalent(
        PrimaryMetric::WallMsPerVerified,
        ROPE_DELTA_COUNTED_WORK,
        99.0,
        StandingVerdict::Equivalent
    )]
    #[case::counted_work_1pct_exact_101_equivalent(
        PrimaryMetric::WallMsPerVerified,
        ROPE_DELTA_COUNTED_WORK,
        101.0,
        StandingVerdict::Equivalent
    )]
    #[case::counted_work_1pct_above_101_05_behind(
        PrimaryMetric::WallMsPerVerified,
        ROPE_DELTA_COUNTED_WORK,
        101.05,
        StandingVerdict::Behind
    )]
    fn literal_margin_classifies_reference_relative_boundaries(
        #[case] metric: PrimaryMetric,
        #[case] margin: f64,
        #[case] candidate_value: f64,
        #[case] expected: StandingVerdict,
    ) {
        assert_eq!(
            eval_constant_pair(metric, margin, candidate_value, 100.0),
            expected
        );
    }

    #[test]
    fn faster_98_of_100_cannot_beat_99_of_100_and_retains_unconditional_intervals() {
        let rows = paired_98_vs_99_rows();
        let forward = compare_paired_blocks(&rows, &PairedStatsConfig::confirmatory("fast-98"));
        assert_eq!(forward.len(), 1);
        let fwd = &forward[0];
        assert_eq!(fwd.blocks_total, 100);
        assert_eq!(fwd.candidate_blocks_ok, 98);
        assert_eq!(fwd.rival_blocks_ok, 99);
        assert_eq!(fwd.verdict, StandingVerdict::Inconclusive);
        assert!(fwd.reason.contains("blocked ahead"));
        assert!((fwd.effect_ratio_geomean.expect("geomean") - 2.0).abs() < 1e-6);
        assert!((fwd.effect_ratio_hodges_lehmann.expect("hl") - 2.0).abs() < 1e-6);
        assert_eq!(fwd.candidate_completion_ci95, wilson_ci95(98, 100));
        assert_eq!(fwd.rival_completion_ci95, wilson_ci95(99, 100));
        assert!(fwd.raw_p_value.is_some_and(|p| p > 0.0 && p < 0.05));
    }

    #[test]
    fn slower_99_of_100_is_not_marked_behind_faster_98_of_100() {
        let rows = paired_98_vs_99_rows();
        let reverse = compare_paired_blocks(&rows, &PairedStatsConfig::confirmatory("steady-99"));
        assert_eq!(reverse.len(), 1);
        let rev = &reverse[0];
        assert_eq!(rev.candidate_blocks_ok, 99);
        assert_eq!(rev.rival_blocks_ok, 98);
        assert_eq!(rev.verdict, StandingVerdict::Inconclusive);
        assert!(rev.reason.contains("blocked behind"));
        assert!((rev.effect_ratio_geomean.expect("geomean") - 0.5).abs() < 1e-6);
    }

    #[rstest]
    #[case::imperfect_candidate("fast-99")]
    #[case::perfect_candidate("perfect-100")]
    fn imperfect_99_of_100_and_perfect_100_of_100_remain_inconclusive_both_ways(
        #[case] candidate_arm: &str,
    ) {
        let mut rows = Vec::with_capacity(200);
        for b in 0..100_u32 {
            let mut fast = trial_for_value(
                "raw",
                "fast-99",
                b,
                PrimaryMetric::ThroughputVerifiedPerSec,
                200.0,
            );
            if b == 0 {
                fast.timed_out = true;
                fast.verified_results = 0;
            }
            let perfect = trial_for_value(
                "raw",
                "perfect-100",
                b,
                PrimaryMetric::ThroughputVerifiedPerSec,
                100.0,
            );
            rows.push(fast);
            rows.push(perfect);
        }

        let res = compare_paired_blocks(&rows, &PairedStatsConfig::confirmatory(candidate_arm));
        assert_eq!(res[0].verdict, StandingVerdict::Inconclusive);
    }

    #[test]
    fn equal_imperfect_completion_rates_allow_directional_standing() {
        let mut rows = paired_98_vs_99_rows();
        for rec in &mut rows {
            if rec.key.arm == "steady-99" && rec.key.block == 3 {
                rec.failed_reason = Some("transient rival failure".to_owned());
                rec.verified_results = 0;
            }
        }

        assert_eq!(
            compare_paired_blocks(&rows, &PairedStatsConfig::confirmatory("fast-98"))[0].verdict,
            StandingVerdict::Ahead
        );
        assert_eq!(
            compare_paired_blocks(&rows, &PairedStatsConfig::confirmatory("steady-99"))[0].verdict,
            StandingVerdict::Behind
        );
    }

    #[test]
    fn host_invalidation_overrides_completion_and_speed() {
        let mut rows = paired_98_vs_99_rows();
        rows[0].invalidation = InvalidationState::InvalidatedHost {
            reason: "PSI spike".to_owned(),
        };

        let inv_res = compare_paired_blocks(&rows, &PairedStatsConfig::confirmatory("fast-98"));
        assert_eq!(inv_res[0].verdict, StandingVerdict::Invalidated);
        assert!(!inv_res[0].publishable);
        assert_eq!(
            inv_res[0].candidate_feasibility,
            FeasibilityStatus::Unavailable
        );
        assert_eq!(inv_res[0].rival_feasibility, FeasibilityStatus::Unavailable);
        let json = serde_json::to_value(&inv_res[0]).unwrap();
        assert!(json.get("candidate_completion_rate").is_none());
        assert!(json.get("rival_completion_rate").is_none());
        assert!(json.get("candidate_completion_ci95").is_none());
        assert!(json.get("rival_completion_ci95").is_none());
    }

    #[rstest]
    #[case::below_floor_94(94, FeasibilityStatus::BelowFloor)]
    #[case::meets_floor_95(95, FeasibilityStatus::MeetsFloor)]
    fn feasibility_floor_classifies_94_below_and_95_meets_floor(
        #[case] ok_blocks: u32,
        #[case] expected: FeasibilityStatus,
    ) {
        assert!((COMPLETION_FEASIBILITY_FLOOR - 0.95).abs() < 1e-12);
        assert_eq!(
            FeasibilityStatus::from_counts(
                usize::try_from(ok_blocks).expect("u32 fits usize"),
                100
            ),
            expected
        );

        let rows = feasibility_dataset(ok_blocks, false);
        let views = build_views(&rows, &unit_rate_card()).expect("views");
        let fox_view = views
            .iter()
            .find(|v| v.arm == "foxhound")
            .expect("fox view");
        assert_eq!(fox_view.feasibility, expected);

        let standings = compare_paired_blocks(&rows, &PairedStatsConfig::confirmatory("foxhound"));
        assert_eq!(standings[0].candidate_feasibility, expected);
        assert_eq!(
            standings[0].rival_feasibility,
            FeasibilityStatus::MeetsFloor
        );
    }

    #[rstest]
    #[case::below_floor_94(94, FeasibilityStatus::BelowFloor)]
    #[case::meets_floor_95(95, FeasibilityStatus::MeetsFloor)]
    fn correctness_failure_blocks_release_gate_regardless_of_feasibility(
        #[case] ok_blocks: u32,
        #[case] expected_feasibility: FeasibilityStatus,
    ) {
        let mut candidate_trials: Vec<Layer3TrialRecord> = feasibility_dataset(ok_blocks, true)
            .into_iter()
            .filter(|r| r.key.arm == "foxhound")
            .collect();
        for b in 0..6_u32 {
            candidate_trials.push(trial_for_value(
                "browser",
                "collie",
                b,
                PrimaryMetric::ThroughputVerifiedPerSec,
                50.0,
            ));
        }

        let input = ReleaseGateInput {
            candidate_version: "0.2.0".to_owned(),
            required_products: vec!["collie".to_owned(), "foxhound".to_owned()],
            required_families: BTreeMap::from([
                ("collie".to_owned(), vec!["browser".to_owned()]),
                ("foxhound".to_owned(), vec!["raw".to_owned()]),
            ]),
            candidate_trials,
            candidate_trials_path: None,
            previous_release_trials: Vec::new(),
            previous_release_trials_path: None,
            claims: vec!["collie:browser".to_owned(), "foxhound:raw".to_owned()],
            claims_manifest: None,
            claims_manifest_path: None,
            rate_card: unit_rate_card(),
            rope_delta: 0.05,
            declared_views_valid: None,
            calibration: Some(calibrated_config(12)),
            calibration_path: None,
            regression_waivers: Vec::new(),
            inconclusive_promotion_decisions: Vec::new(),
            evaluated_on: Some("2026-12-12".to_owned()),
        };

        let decision = evaluate_fixture_input(&input, ReleaseGateMode::Release);
        let fox_view = decision
            .views
            .iter()
            .find(|v| v.arm == "foxhound")
            .expect("fox view");
        assert_eq!(fox_view.feasibility, expected_feasibility);
        assert_eq!(decision.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            decision
                .blocking_reasons
                .iter()
                .any(|b| b.kind == "product_correctness_failure"),
            "expected product_correctness_failure at {ok_blocks}/100, got {:?}",
            decision.blocking_reasons
        );
    }

    #[test]
    fn derived_calibration_never_widens_fixed_literal_margins() {
        let derived = derive_calibration_params(
            0.09,
            Some(0.03),
            0.02,
            0.05,
            100,
            RopeMarginClass::ThroughputMemoryCost,
        );
        assert!((derived.rope_delta - ROPE_DELTA_THROUGHPUT_MEMORY_COST).abs() < 1e-12);
        assert_eq!(
            derived.margin_convention,
            MarginConvention::LiteralReferenceRelative
        );
    }

    #[test]
    fn intra_binary_aa_uses_literal_reference_relative_evaluator() {
        let plus_5_05 = vec![1.0505_f64.ln(); 12];
        let res_plus =
            evaluate_intra_binary_aa(&plus_5_05, ROPE_DELTA_THROUGHPUT_MEMORY_COST, 0.05, 4788, 0);
        assert_eq!(
            res_plus.margin_convention,
            MarginConvention::LiteralReferenceRelative
        );
        assert_eq!(res_plus.observed_standing, StandingVerdict::Ahead);
        assert!(!res_plus.zero_false_positives_target_met);

        let minus_4_95 = vec![0.9505_f64.ln(); 12];
        let res_minus = evaluate_intra_binary_aa(
            &minus_4_95,
            ROPE_DELTA_THROUGHPUT_MEMORY_COST,
            0.05,
            4788,
            0,
        );
        assert_eq!(res_minus.observed_standing, StandingVerdict::Equivalent);

        let cost_plus_5_05 = vec![(100.0_f64 / 105.05_f64).ln(); 12];
        let res_cost = evaluate_intra_binary_aa_with_metric(
            &cost_plus_5_05,
            PrimaryMetric::ComputeDensityUsdPer1k,
            ROPE_DELTA_THROUGHPUT_MEMORY_COST,
            0.05,
            4788,
            0,
        );
        assert_eq!(res_cost.observed_standing, StandingVerdict::Behind);
    }

    #[test]
    fn intra_binary_aa_rejects_insufficient_block_count() {
        let short_pairs = vec![1.20_f64.ln(); 5];
        let res_short = evaluate_intra_binary_aa(
            &short_pairs,
            ROPE_DELTA_THROUGHPUT_MEMORY_COST,
            0.05,
            4788,
            0,
        );
        assert_eq!(res_short.observed_standing, StandingVerdict::Inconclusive);
        assert!(!res_short.false_positive_rate_within_alpha);
    }

    fn write_literal_publish_fixture(
        run_dir: &std::path::Path,
        repo_root: &std::path::Path,
    ) -> (FakeGitInspector, Vec<Layer3TrialRecord>, ClaimsManifest) {
        std::fs::create_dir_all(run_dir).expect("mkdir run");
        std::fs::create_dir_all(repo_root).expect("mkdir repo");

        let git = FakeGitInspector::standard().with_competitor(
            VERSION_COMMIT,
            "crawlee-js",
            &crawlee_manifest("3.18.2"),
            "pnpm-lock.yaml",
            "'crawlee@3.18.2':\n  version: 3.18.2\n",
        );
        write_review_windows(
            repo_root,
            &git,
            VERSION_COMMIT,
            &["crawlee-js"],
            "2026-11-01",
        );

        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        let host_hash = host.host_hard_hash().to_owned();
        let mut trials = Vec::new();
        for b in 0..12_u32 {
            let mut fox = trial_for_value(
                "raw",
                "foxhound",
                b,
                PrimaryMetric::ThroughputVerifiedPerSec,
                105.05,
            );
            fox.key.host_id.clone_from(&host_hash);
            let mut rival = trial_for_value(
                "raw",
                "crawlee-js",
                b,
                PrimaryMetric::ThroughputVerifiedPerSec,
                100.0,
            );
            rival.key.host_id.clone_from(&host_hash);
            rival.key.allocator = Some("v8".to_owned());
            trials.push(fox);
            trials.push(rival);
        }
        let mut manifest = ClaimsManifest {
            claims: vec![PreRegisteredClaim {
                id: Some("claim-literal-convention".to_owned()),
                candidate_arm: "foxhound".to_owned(),
                rival_arm: "crawlee-js".to_owned(),
                family: "raw".to_owned(),
                compile_axis: CompileAxis::Peak,
                guarantee_axis: GuaranteeAxis::Matched,
                concurrency: 4,
                primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                workload_size: Some(1_000),
                workload_digest: Some("digest-raw".to_owned()),
                lifecycle: Some(LifecycleKind::Warm),
                host_hard_hash: Some(host_hash),
                settings_profile: Some("matched-default".to_owned()),
                candidate_allocator: Some("mimalloc".to_owned()),
                rival_allocator: Some("v8".to_owned()),
                candidate_build: Some(VERSION_COMMIT.to_owned()),
                rival_build: Some("3.18.2".to_owned()),
            }],
            planned_blocks: super::planned_keys(&trials),
        };
        crate::common::plan_fixture_workloads(&mut trials, &mut manifest);
        let report = CompetitiveReport {
            schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
            commit: VERSION_COMMIT.to_owned(),
            campaign: "campaign-margins".to_owned(),
            execution_class: ExecutionClass::StrictExclusive,
            publishable: true,
            host,
            axes: vec![(CompileAxis::Peak, GuaranteeAxis::Matched)],
            rate_card: unit_rate_card(),
            views: build_views(&trials, &unit_rate_card()).expect("views"),
            standings: Vec::new(),
            claims_manifest: Some(manifest.clone()),
            unsupported_rivals: Vec::new(),
            defaults_settlement: None,
            marginal_callgrind: Vec::new(),
            targets_summary: TargetsSummary::default(),
            collie_scenario: None,
            site_ledger: None,
            total_trial_records: trials.len(),
            warmup_iterations_configured: 1,
            warmup_iterations_discarded: crate::common::fixture_warmups(&trials),
        };
        std::fs::write(
            run_dir.join("report.json"),
            serde_json::to_string_pretty(&report).expect("report json"),
        )
        .expect("write report");
        std::fs::write(
            run_dir.join("trials.ndjson"),
            serialize_ndjson(&trials).expect("ndjson"),
        )
        .expect("write trials");
        std::fs::write(
            run_dir.join("trials.claims.json"),
            serde_json::to_string_pretty(&manifest).expect("plan json"),
        )
        .expect("write trials.claims.json");
        git.selection(VERSION_COMMIT, &trials).write(run_dir);
        save_calibration_to_path(&run_dir.join("calibration.toml"), &calibrated_config(12))
            .expect("write cal");
        (git, trials, manifest)
    }

    #[test]
    fn publish_discloses_literal_convention_and_preserves_legacy_historical_reports() {
        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        let (git, trials, manifest) = write_literal_publish_fixture(&run_dir, &repo_root);

        let mut req = PublishRequest::new(run_dir, repo_root.clone());
        req.version = Some("0.2.0".to_owned());
        req.publish_date = Some(IsoDate::parse("2026-12-12").expect("date"));
        let out = publish_run_with_git(&req, &git).expect("publish 0.2.0");

        assert_eq!(
            out.summary.margin_convention,
            MarginConvention::LiteralReferenceRelative
        );
        assert_eq!(
            out.summary.standings[0]
                .standing
                .as_ref()
                .expect("standing")
                .verdict,
            StandingVerdict::Ahead
        );

        let report_md =
            std::fs::read_to_string(out.compare_dir.join("report.md")).expect("report md");
        assert!(report_md.contains("literal_reference_relative"));
        assert!(report_md.contains("legacy_symmetric_log_delta"));

        let mut legacy_val = serde_json::to_value(&out.summary).expect("to value");
        legacy_val["version"] = serde_json::json!("0.1.0");
        legacy_val["folder_name"] = serde_json::json!("0.1.0");
        legacy_val["published_date"] = serde_json::json!("2026-11-15");
        legacy_val
            .as_object_mut()
            .expect("obj")
            .remove("margin_convention");
        let legacy_dir = repo_root.join("bench").join("results").join("0.1.0");
        std::fs::create_dir_all(&legacy_dir).expect("mkdir 0.1.0");
        let legacy_json_path = legacy_dir.join("summary.json");
        let legacy_raw = serde_json::to_string_pretty(&legacy_val).expect("legacy json");
        std::fs::write(&legacy_json_path, &legacy_raw).expect("write legacy");

        let parsed_legacy: PublishedSummary =
            serde_json::from_str(&legacy_raw).expect("parse legacy summary");
        assert_eq!(
            parsed_legacy.margin_convention,
            MarginConvention::LegacySymmetricLogDelta
        );

        let page_path = regenerate_benchmarks_page(&repo_root).expect("regen page");
        let page_md = std::fs::read_to_string(&page_path).expect("read benchmarks.md");
        assert!(page_md.contains("literal_reference_relative"));
        assert!(page_md.contains("legacy_symmetric_log_delta"));
        assert_eq!(
            std::fs::read_to_string(&legacy_json_path).expect("re-read legacy"),
            legacy_raw
        );

        let recomputed = compare_campaign_claims(
            &trials,
            &manifest,
            &PairedStatsConfig::confirmatory("foxhound").with_rate_card(unit_rate_card()),
        )
        .expect("recompute claims");
        assert_eq!(recomputed[0].verdict, StandingVerdict::Ahead);
    }
}

mod peak_memory_cost_and_pacing {
    use goodfetch_bench::stats::{
        PairedStatsConfig, PrimaryMetric, StandingVerdict, compare_paired_blocks,
    };
    use goodfetch_bench::trial_schema::{
        InvalidationState, Layer3TrialRecord, RedoInvalidationReason, apply_interleaved_redo,
        parse_ndjson, serialize_ndjson,
    };
    use goodfetch_bench::types::{CpuUsage, MemorySample, Metric, MissingReason, ProcessTreeUsage};
    use goodfetch_bench::views::{
        ComputeRateCard, CostValue, FixedRateWorkSummary, OriginDispatchTimestamp,
        OriginPacingPolicy, build_views, evaluate_fixed_rate_work,
    };

    use crate::common::TrialBuilder;

    fn cost_trial(
        family: &str,
        arm: &str,
        block: u32,
        task: &str,
        verified: u64,
        usage: (f64, f64, f64),
    ) -> Layer3TrialRecord {
        let (cpu_secs, ram_gb_secs, window_ms) = usage;
        let mut rec = TrialBuilder::new(family, arm, arm, block)
            .campaign("campaign-cost")
            .run_id("run-cost")
            .host_id("host-cost")
            .concurrency(4)
            .workload_size(100)
            .workload_digest(&format!("digest-{family}"))
            .settings_profile("matched-default")
            .allocator("mimalloc")
            .task(task)
            .window_and_wall_ms(window_ms, window_ms)
            .verified(verified)
            .cpu_seconds(cpu_secs)
            .ram_gb_seconds(ram_gb_secs)
            .build();
        rec.usage.peak_memory_bytes = Metric::Measured(96 * 1024 * 1024);
        rec.usage.memory_sample = MemorySample {
            sum_pss_bytes: Metric::Measured(64 * 1024 * 1024),
            cgroup_peak_bytes: Metric::Measured(96 * 1024 * 1024),
            max_rss_bytes: Metric::Measured(112 * 1024 * 1024),
            idle_memory_bytes: Metric::Measured(16 * 1024 * 1024),
            ..MemorySample::not_applicable()
        };
        rec.usage.processes_observed = 2;
        rec
    }

    fn known_rate_card() -> ComputeRateCard {
        ComputeRateCard {
            version: "rate-card-cost.v1".to_owned(),
            effective_date: "2026-12-12".to_owned(),
            source: "test-versioned-rate-card".to_owned(),
            dedicated_host_usd_per_hour: Some(3.60),
            usd_per_cpu_second: Some(0.01),
            usd_per_ram_gb_second: Some(0.005),
        }
    }

    fn paired_failure_cost_rows() -> Vec<Layer3TrialRecord> {
        let mut rows = Vec::new();
        for b in 0..8_u32 {
            rows.push(cost_trial(
                "polite",
                "foxhound",
                b,
                "ok-1",
                1,
                (1.0, 2.0, 1_000.0),
            ));
            rows.push(cost_trial(
                "polite",
                "foxhound",
                b,
                "ok-2",
                1,
                (1.0, 2.0, 1_000.0),
            ));
            let mut c_fail = cost_trial("polite", "foxhound", b, "fail", 0, (0.5, 1.0, 500.0));
            c_fail.failed_reason = Some("transient error".to_owned());
            let mut c_to = cost_trial("polite", "foxhound", b, "timeout", 0, (1.5, 3.0, 2_500.0));
            c_to.timed_out = true;
            rows.push(c_fail);
            rows.push(c_to);

            rows.push(cost_trial(
                "polite",
                "spider",
                b,
                "ok-1",
                1,
                (1.0, 2.0, 1_000.0),
            ));
            rows.push(cost_trial(
                "polite",
                "spider",
                b,
                "ok-2",
                1,
                (1.0, 2.0, 1_000.0),
            ));
            rows.push(cost_trial(
                "polite",
                "spider",
                b,
                "fail",
                0,
                (0.0, 0.0, 1_000.0),
            ));
            rows.push(cost_trial(
                "polite",
                "spider",
                b,
                "timeout",
                0,
                (0.0, 0.0, 1_000.0),
            ));
        }
        rows
    }

    fn memory_ranking_rows() -> Vec<Layer3TrialRecord> {
        let mut rows = Vec::new();
        for b in 0..8_u32 {
            let mut cand = cost_trial("scale", "foxhound", b, "t0", 100, (1.0, 1.0, 1_000.0));
            cand.usage.peak_memory_bytes = Metric::Measured(400 * 1024 * 1024);
            cand.usage.memory_sample.sum_pss_bytes = Metric::Measured(80 * 1024 * 1024);
            cand.usage.memory_sample.cgroup_peak_bytes = Metric::Measured(250 * 1024 * 1024);
            cand.usage.memory_sample.max_rss_bytes = Metric::Measured(310 * 1024 * 1024);
            cand.usage.memory_sample.idle_memory_bytes = Metric::Measured(45 * 1024 * 1024);

            let mut rival = cost_trial("scale", "spider", b, "t0", 100, (1.0, 1.0, 1_000.0));
            rival.usage.peak_memory_bytes = Metric::Measured(90 * 1024 * 1024);
            rival.usage.memory_sample.sum_pss_bytes = Metric::Measured(100 * 1024 * 1024);
            rival.usage.memory_sample.cgroup_peak_bytes = Metric::Measured(120 * 1024 * 1024);
            rival.usage.memory_sample.max_rss_bytes = Metric::Measured(140 * 1024 * 1024);
            rival.usage.memory_sample.idle_memory_bytes = Metric::Measured(12 * 1024 * 1024);

            rows.push(cand);
            rows.push(rival);
        }
        rows
    }

    fn client_process_usage(cpu_s: f64, ram_gb_s: f64, sum_pss: Metric<u64>) -> ProcessTreeUsage {
        let mut memory_sample = MemorySample::not_applicable();
        memory_sample.sum_pss_bytes = sum_pss.clone();
        ProcessTreeUsage {
            cpu: Metric::Measured(CpuUsage {
                user_seconds: cpu_s,
                system_seconds: 0.0,
            }),
            peak_memory_bytes: sum_pss,
            ram_gb_seconds: Metric::Measured(ram_gb_s),
            memory_samples: 4,
            memory_sample,
            processes_observed: 1,
            wall_seconds: 1.0,
        }
    }

    #[test]
    fn failed_and_timed_out_attempts_increase_unit_cost_views() {
        let card = known_rate_card();
        let baseline = vec![
            cost_trial("polite", "foxhound", 0, "v1", 1, (1.0, 2.0, 1_000.0)),
            cost_trial("polite", "foxhound", 1, "v2", 1, (1.0, 2.0, 1_000.0)),
        ];
        let v_base = build_views(&baseline, &card).expect("baseline views");
        assert_eq!(v_base[0].view1_raw.verified_results, 2);
        assert!(
            (v_base[0]
                .view4_compute_density
                .usd_per_1k_verified
                .as_usd()
                .expect("base compute")
                - 20.0)
                .abs()
                < 1e-9
        );
        assert!(
            (v_base[0]
                .view3_dedicated_host
                .usd_per_1k_verified
                .as_usd()
                .expect("base host")
                - 1.0)
                .abs()
                < 1e-9
        );

        let mut with_failures = baseline;
        let mut failed = cost_trial("polite", "foxhound", 2, "fail", 0, (0.5, 1.0, 500.0));
        failed.failed_reason = Some("http 503".to_owned());
        let mut timeout = cost_trial("polite", "foxhound", 3, "timeout", 0, (1.5, 3.0, 2_500.0));
        timeout.timed_out = true;
        with_failures.push(failed);
        with_failures.push(timeout);

        let v_fail = build_views(&with_failures, &card).expect("with failures views");
        assert_eq!(v_fail[0].view1_raw.verified_results, 2);
        assert!(
            (v_fail[0]
                .view4_compute_density
                .usd_per_1k_verified
                .as_usd()
                .expect("fail compute")
                - 40.0)
                .abs()
                < 1e-9
        );
        assert!(
            (v_fail[0]
                .view3_dedicated_host
                .usd_per_1k_verified
                .as_usd()
                .expect("fail host")
                - 2.5)
                .abs()
                < 1e-9
        );
    }

    #[test]
    fn paired_cost_standing_charges_failed_and_timed_out_attempts() {
        let paired_rows = paired_failure_cost_rows();
        let mut cfg = PairedStatsConfig::confirmatory("foxhound").with_rate_card(known_rate_card());
        cfg.primary_metrics
            .insert("polite".to_owned(), PrimaryMetric::ComputeDensityUsdPer1k);

        let res = compare_paired_blocks(&paired_rows, &cfg);
        assert_eq!(res.len(), 1);
        assert!((res[0].candidate_absolute.expect("cand cost") - 40.0).abs() < 1e-6);
        assert_eq!(res[0].verdict, StandingVerdict::Behind);
    }

    #[test]
    fn a_mixed_cost_block_with_invalid_preparation_cannot_earn_completion() {
        let mut rows = paired_failure_cost_rows();
        for row in &mut rows {
            assert!(crate::common::capture_fixture_workload(row));
        }
        let mut cfg = PairedStatsConfig::confirmatory("foxhound").with_rate_card(known_rate_card());
        cfg.primary_metrics
            .insert("polite".to_owned(), PrimaryMetric::ComputeDensityUsdPer1k);
        let prepared = compare_paired_blocks(&rows, &cfg);
        assert_eq!(prepared[0].verdict, StandingVerdict::Behind);
        assert_eq!(prepared[0].candidate_blocks_ok, 8);

        let job = rows[0]
            .provenance
            .as_mut()
            .unwrap()
            .workload
            .as_mut()
            .unwrap();
        job.verified_warmups = 0;
        let result = compare_paired_blocks(&rows, &cfg);

        let [pair] = result.as_slice() else {
            panic!("one cost comparison expected")
        };
        assert_eq!(pair.verdict, StandingVerdict::Invalidated);
        assert_eq!(pair.blocks_total, 8);
        assert_eq!(pair.candidate_blocks_ok, 7);
        assert_eq!(pair.rival_blocks_ok, 8);
        assert!(pair.candidate_absolute.is_none());
        assert!(pair.rival_absolute.is_none());
        assert!(pair.effect_ratio_geomean.is_none());
    }

    #[test]
    fn missing_rate_card_price_marks_cost_unknown_and_withholds_rank() {
        let paired_rows = paired_failure_cost_rows();
        let mut missing_price_card = known_rate_card();
        missing_price_card.usd_per_cpu_second = None;

        let missing_views = build_views(&paired_rows[..2], &missing_price_card).expect("views");
        assert_eq!(
            missing_views[0].view4_compute_density.usd_per_1k_verified,
            CostValue::unknown()
        );

        let mut cfg =
            PairedStatsConfig::confirmatory("foxhound").with_rate_card(missing_price_card);
        cfg.primary_metrics
            .insert("polite".to_owned(), PrimaryMetric::ComputeDensityUsdPer1k);
        let res = compare_paired_blocks(&paired_rows, &cfg);
        assert_eq!(res[0].verdict, StandingVerdict::Inconclusive);
        assert!(!res[0].publishable);
        assert!(res[0].effect_ratio_geomean.is_none());
        let json = serde_json::to_value(&res[0]).unwrap();
        assert_eq!(json["candidate_completion_rate"], 1.0);
        assert_eq!(json["rival_completion_rate"], 1.0);
        assert!(res[0].candidate_completion_ci95.is_some());
        assert!(res[0].rival_completion_ci95.is_some());
    }

    #[test]
    fn zero_verified_deliveries_mark_cost_unknown_and_withhold_rank() {
        let mut zero_verified_rows = Vec::new();
        for b in 0..8_u32 {
            let mut c = cost_trial("polite", "foxhound", b, "t0", 0, (1.0, 1.0, 1_000.0));
            c.failed_reason = Some("no verified delivery".to_owned());
            let mut r = cost_trial("polite", "spider", b, "t0", 0, (1.0, 1.0, 1_000.0));
            r.failed_reason = Some("no verified delivery".to_owned());
            zero_verified_rows.push(c);
            zero_verified_rows.push(r);
        }

        let card = known_rate_card();
        let views = build_views(&zero_verified_rows, &card).expect("zv views");
        assert_eq!(
            views[0].view4_compute_density.usd_per_1k_verified,
            CostValue::unknown()
        );
        assert_eq!(
            views[0].view3_dedicated_host.usd_per_1k_verified,
            CostValue::unknown()
        );

        let mut cfg = PairedStatsConfig::confirmatory("foxhound").with_rate_card(card);
        cfg.primary_metrics
            .insert("polite".to_owned(), PrimaryMetric::ComputeDensityUsdPer1k);
        let res = compare_paired_blocks(&zero_verified_rows, &cfg);
        assert!(res[0].effect_ratio_geomean.is_none());
        assert!(res[0].candidate_absolute.is_none());
    }

    #[rstest::rstest]
    #[case::candidate("foxhound", "spider")]
    #[case::rival("spider", "foxhound")]
    fn one_missing_process_interval_withholds_compute_cost_for_either_arm(
        #[case] affected: &str,
        #[case] complete: &str,
    ) {
        use goodfetch_bench::platform::macos::{MacOsRusageSample, MacOsTreeAccumulator};

        let parent = MacOsRusageSample {
            phys_footprint_bytes: 1_000_000_000,
            ..MacOsRusageSample::default()
        };
        let mut tree = MacOsTreeAccumulator::default();
        tree.record_sample(&[100], &[(100, parent)], 0.25);
        tree.record_sample(&[100, 200], &[(100, parent)], 0.5);
        tree.record_sample(&[100], &[(100, parent)], 0.25);
        let partial = tree.into_usage(1.0).ram_gb_seconds;
        assert!(matches!(partial, Metric::Partial { value: 1.0, .. }));
        let mut cfg = PairedStatsConfig::confirmatory("foxhound").with_rate_card(known_rate_card());
        cfg.primary_metrics
            .insert("handled".to_owned(), PrimaryMetric::ComputeDensityUsdPer1k);
        let mut rows = Vec::new();
        for block in 0..8 {
            for tool in ["foxhound", "spider"] {
                let mut row = cost_trial("handled", tool, block, "pages", 100, (1.0, 1.0, 1_000.0));
                if block == 3 && tool == affected {
                    row.usage.ram_gb_seconds.clone_from(&partial);
                }
                rows.push(row);
            }
        }
        let views = build_views(&rows, &known_rate_card()).expect("views");
        assert_eq!(views.len(), 2);
        let incomplete = views.iter().find(|v| v.arm == affected).unwrap();
        let intact = views.iter().find(|v| v.arm == complete).unwrap();
        assert_eq!(
            incomplete.view4_compute_density.usd_per_1k_verified,
            CostValue::unknown()
        );
        assert!(
            intact
                .view4_compute_density
                .usd_per_1k_verified
                .as_usd()
                .is_some_and(|cost| (cost - 0.15).abs() < 1e-9)
        );
        assert!(views.iter().all(|view| {
            view.view3_dedicated_host
                .usd_per_1k_verified
                .as_usd()
                .is_some_and(|cost| (cost - 0.01).abs() < 1e-9)
        }));
        let standings = compare_paired_blocks(&rows, &cfg);
        assert_eq!(standings.len(), 1);
        assert_eq!(standings[0].verdict, StandingVerdict::Inconclusive);
        assert!(standings[0].effect_ratio_geomean.is_none());
        assert!(!standings[0].publishable);
    }

    #[test]
    fn simultaneous_sum_pss_drives_memory_ranking_while_preserving_other_histories() {
        let rows = memory_ranking_rows();
        let mut cfg = PairedStatsConfig::confirmatory("foxhound");
        cfg.primary_metrics
            .insert("scale".to_owned(), PrimaryMetric::PeakMemoryBytes);

        let standings = compare_paired_blocks(&rows, &cfg);
        assert_eq!(standings.len(), 1);
        assert_eq!(standings[0].verdict, StandingVerdict::Ahead);
        assert!((standings[0].effect_ratio_geomean.expect("ratio") - 1.25).abs() < 1e-6);

        let views = build_views(&rows, &known_rate_card()).expect("views");
        let fox_v = views
            .iter()
            .find(|v| v.arm == "foxhound")
            .expect("fox view");
        assert_eq!(
            fox_v.view2_per_verified.peak_sum_pss_bytes,
            Metric::Measured(80 * 1024 * 1024)
        );
        assert_eq!(
            fox_v.view2_per_verified.cgroup_peak_bytes,
            Metric::Measured(250 * 1024 * 1024)
        );
        assert_eq!(
            fox_v.view2_per_verified.max_child_rss_bytes,
            Metric::Measured(310 * 1024 * 1024)
        );
        assert_eq!(
            fox_v.view2_per_verified.idle_memory_bytes,
            Metric::Measured(45 * 1024 * 1024)
        );
    }

    #[test]
    fn missing_sum_pss_never_becomes_zero_or_falls_back_to_cgroup_peak() {
        let mut rows = memory_ranking_rows();
        for rec in &mut rows {
            if rec.key.arm == "foxhound" {
                rec.usage.memory_sample.sum_pss_bytes =
                    Metric::Missing(MissingReason::NoSamplesCollected {});
            }
        }

        let views = build_views(&rows, &known_rate_card()).expect("missing views");
        let fox_v = views
            .iter()
            .find(|v| v.arm == "foxhound")
            .expect("fox view");
        assert_eq!(
            fox_v.view2_per_verified.peak_sum_pss_bytes,
            Metric::Missing(MissingReason::NoSamplesCollected {})
        );
        assert_eq!(
            fox_v.view2_per_verified.cgroup_peak_bytes,
            Metric::Measured(250 * 1024 * 1024)
        );

        let mut cfg = PairedStatsConfig::confirmatory("foxhound");
        cfg.primary_metrics
            .insert("scale".to_owned(), PrimaryMetric::PeakMemoryBytes);
        let standings = compare_paired_blocks(&rows, &cfg);
        assert_eq!(standings[0].verdict, StandingVerdict::Inconclusive);
        assert!(!standings[0].publishable);
        assert!(standings[0].effect_ratio_geomean.is_none());
        assert!(standings[0].candidate_absolute.is_none());
    }

    #[test]
    fn client_usage_peaks_cannot_turn_staggered_samples_into_a_memory_result() {
        let mut rows = memory_ranking_rows();
        for rec in &mut rows {
            if rec.key.arm == "foxhound" {
                // At two instants the primary and client read (80, 10) and (10, 40).
                // The true peak is 90 MiB. The two independent maxima sum to 120.
                rec.client_usage = Some(client_process_usage(
                    0.2,
                    0.1,
                    Metric::Measured(40 * 1024 * 1024),
                ));
            }
        }

        let views = build_views(&rows, &known_rate_card()).expect("views");
        let fox_v = views
            .iter()
            .find(|v| v.arm == "foxhound")
            .expect("fox view");
        assert!(matches!(
            &fox_v.view2_per_verified.peak_sum_pss_bytes,
            Metric::Partial { value, .. } if *value == 120 * 1024 * 1024
        ));
        assert!(!fox_v.view2_per_verified.peak_memory_bytes.is_measured());
        assert!(fox_v.view2_per_verified.cpu_seconds_per_verified.is_some());
        assert!(
            fox_v
                .view2_per_verified
                .ram_gb_seconds_per_verified
                .is_some()
        );

        let mut cfg = PairedStatsConfig::confirmatory("foxhound");
        cfg.primary_metrics
            .insert("scale".to_owned(), PrimaryMetric::PeakMemoryBytes);
        let standings = compare_paired_blocks(&rows, &cfg);
        assert_eq!(standings[0].verdict, StandingVerdict::Inconclusive);
        assert!(!standings[0].publishable);
        assert!(standings[0].candidate_absolute.is_none());
        assert!(standings[0].effect_ratio_geomean.is_none());
    }

    #[rstest::rstest]
    #[case::candidate_measured("foxhound", Metric::Measured(1))]
    #[case::candidate_overflow("foxhound", Metric::Measured(u64::MAX))]
    #[case::candidate_partial("foxhound", Metric::partial(1, "late sample"))]
    #[case::candidate_inapplicable("foxhound", Metric::NotApplicable)]
    #[case::candidate_denied("foxhound", Metric::Denied)]
    #[case::candidate_unsupported("foxhound", Metric::Unsupported)]
    #[case::rival_measured("spider", Metric::Measured(1))]
    #[case::rival_overflow("spider", Metric::Measured(u64::MAX))]
    #[case::rival_partial("spider", Metric::partial(1, "late sample"))]
    #[case::rival_inapplicable("spider", Metric::NotApplicable)]
    #[case::rival_denied("spider", Metric::Denied)]
    #[case::rival_unsupported("spider", Metric::Unsupported)]
    fn a_single_unpaired_client_peak_on_either_side_disables_memory_comparisons(
        #[case] arm: &str,
        #[case] sample: Metric<u64>,
    ) {
        let mut cfg = PairedStatsConfig::confirmatory("foxhound");
        cfg.primary_metrics
            .insert("scale".to_owned(), PrimaryMetric::PeakMemoryBytes);
        let mut records = memory_ranking_rows();
        let record = records.iter_mut().find(|r| r.key.arm == arm).expect("arm");
        record.client_usage = Some(client_process_usage(0.0, 0.0, sample));
        let views = build_views(&records, &known_rate_card()).expect("views");
        let cell = views.iter().find(|v| v.arm == arm).expect("cell");
        assert!(!cell.view2_per_verified.peak_sum_pss_bytes.is_measured());
        let standings = compare_paired_blocks(&records, &cfg);
        assert_eq!(standings.len(), 1);
        assert_eq!(standings[0].verdict, StandingVerdict::Inconclusive);
        assert!(!standings[0].publishable);
        assert!(standings[0].effect_ratio_geomean.is_none());
    }

    #[test]
    fn missing_client_usage_sum_pss_fails_closed_across_views_and_standings() {
        let mut rows = memory_ranking_rows();
        for rec in &mut rows {
            if rec.key.arm == "foxhound" {
                rec.client_usage = Some(client_process_usage(
                    0.2,
                    0.1,
                    Metric::Missing(MissingReason::NoSamplesCollected {}),
                ));
            }
        }

        let views = build_views(&rows, &known_rate_card()).expect("views");
        let fox_v = views
            .iter()
            .find(|v| v.arm == "foxhound")
            .expect("fox view");
        assert_eq!(
            fox_v.view2_per_verified.peak_sum_pss_bytes,
            Metric::Missing(MissingReason::NoSamplesCollected {})
        );

        let mut cfg = PairedStatsConfig::confirmatory("foxhound");
        cfg.primary_metrics
            .insert("scale".to_owned(), PrimaryMetric::PeakMemoryBytes);
        let standings = compare_paired_blocks(&rows, &cfg);
        assert_eq!(standings[0].verdict, StandingVerdict::Inconclusive);
        assert!(!standings[0].publishable);
        assert!(standings[0].effect_ratio_geomean.is_none());
        assert!(standings[0].candidate_absolute.is_none());
    }

    fn fixed_rate_trial_pair() -> (Layer3TrialRecord, Layer3TrialRecord) {
        let mut work = cost_trial("polite", "foxhound", 0, "work", 4, (2.0, 4.0, 1_000.0));
        work.client_usage = Some(client_process_usage(1.0, 2.0, Metric::NotApplicable));
        work.external_service_charge_usd = Some(Metric::Measured(0.08));

        let mut retry_fail = cost_trial("polite", "foxhound", 1, "retry", 0, (1.0, 2.0, 500.0));
        retry_fail.failed_reason = Some("retryable 429".to_owned());
        retry_fail.external_service_charge_usd = Some(Metric::Measured(0.02));
        (work, retry_fail)
    }

    fn fixed_rate_releases() -> [Layer3TrialRecord; 3] {
        let (work, retry) = fixed_rate_trial_pair();
        let mut previous = work.clone();
        previous.key.arm.push_str("@previous");
        previous.key.attempt_id.push_str("-previous");
        previous.key.product_version = "0.1.0".into();
        previous.key.commit = crate::common::INTER_VERSION_COMMIT.into();
        let mut records = [work, retry, previous];
        for row in &mut records {
            row.key.task = "primary".into();
            row.key.workload_size = Some(4);
            row.key.settings_profile = None;
            assert!(crate::common::capture_fixture_workload(row));
        }
        records
    }

    fn two_site_pacing_fixture() -> (Vec<OriginPacingPolicy>, Vec<OriginDispatchTimestamp>) {
        let policies = vec![
            OriginPacingPolicy {
                origin: "alpha.proving-ground.test".to_owned(),
                min_interval_ms: 100.0,
                max_in_flight: 1,
            },
            OriginPacingPolicy {
                origin: "beta.proving-ground.test".to_owned(),
                min_interval_ms: 250.0,
                max_in_flight: 1,
            },
        ];
        let dispatches = vec![
            OriginDispatchTimestamp {
                origin: "alpha.proving-ground.test".to_owned(),
                dispatched_at_ms: 0.0,
                completed_at_ms: 40.0,
                verified: true,
                is_retry: false,
            },
            OriginDispatchTimestamp {
                origin: "beta.proving-ground.test".to_owned(),
                dispatched_at_ms: 0.0,
                completed_at_ms: 80.0,
                verified: false,
                is_retry: false,
            },
            OriginDispatchTimestamp {
                origin: "alpha.proving-ground.test".to_owned(),
                dispatched_at_ms: 100.0,
                completed_at_ms: 140.0,
                verified: false,
                is_retry: true,
            },
            OriginDispatchTimestamp {
                origin: "beta.proving-ground.test".to_owned(),
                dispatched_at_ms: 150.0,
                completed_at_ms: 220.0,
                verified: true,
                is_retry: true,
            },
            OriginDispatchTimestamp {
                origin: "alpha.proving-ground.test".to_owned(),
                dispatched_at_ms: 210.0,
                completed_at_ms: 260.0,
                verified: true,
                is_retry: false,
            },
            OriginDispatchTimestamp {
                origin: "beta.proving-ground.test".to_owned(),
                dispatched_at_ms: 420.0,
                completed_at_ms: 500.0,
                verified: true,
                is_retry: false,
            },
        ];
        (policies, dispatches)
    }

    #[test]
    fn per_origin_pacing_tracks_two_sites_client_usage_and_separate_service_charges() {
        let card = known_rate_card();
        let (policies, dispatches) = two_site_pacing_fixture();
        let (work, retry_fail) = fixed_rate_trial_pair();
        let summary = evaluate_fixed_rate_work(&policies, &dispatches, &[work, retry_fail], &card);

        assert_eq!(summary.invalidation, InvalidationState::Valid);
        assert_eq!(summary.rate_card_version, card.version);
        assert_eq!(summary.verified_results, 4);
        assert_eq!(summary.total_attempts, 6);
        assert!(summary.includes_client_processes);
        assert!(!summary.all_origin_policies_respected);

        let alpha = &summary.per_origin["alpha.proving-ground.test"];
        assert!(alpha.achieved_rate_per_sec.is_some_and(|rate| rate > 0.0));
        assert_eq!(alpha.pacing_violations, 0);
        assert_eq!(alpha.observed_max_in_flight, 1);
        assert_eq!(alpha.verified_results, 2);
        assert_eq!(alpha.retry_attempts, 1);
        assert!((alpha.observed_min_gap_ms.expect("alpha min gap") - 100.0).abs() < 1e-9);

        let beta = &summary.per_origin["beta.proving-ground.test"];
        assert_eq!(beta.pacing_violations, 1);
        assert_eq!(beta.observed_max_in_flight, 1);
        assert_eq!(beta.verified_results, 2);
        assert!((beta.observed_min_gap_ms.expect("beta min gap") - 150.0).abs() < 1e-9);

        assert!((summary.total_cpu_seconds.copied_value().expect("cpu") - 4.0).abs() < 1e-9);
        assert!((summary.total_ram_gb_seconds.copied_value().expect("ram") - 8.0).abs() < 1e-9);
        assert!((summary.cpu_seconds_per_1k_verified.expect("cpu/1k") - 1_000.0).abs() < 1e-9);
        assert!((summary.ram_gb_seconds_per_1k_verified.expect("ram/1k") - 2_000.0).abs() < 1e-9);
        assert!(
            (summary
                .compute_usd_per_1k_verified
                .as_usd()
                .expect("compute")
                - 20.0)
                .abs()
                < 1e-9
        );
        assert!(
            (summary
                .dedicated_host_usd_per_1k_verified
                .as_usd()
                .expect("host")
                - 0.375)
                .abs()
                < 1e-9
        );
        assert!(
            (summary
                .external_service_usd_per_1k_verified
                .as_usd()
                .expect("ext")
                - 25.0)
                .abs()
                < 1e-9
        );
        assert!(
            summary
                .achieved_verified_rate_per_sec
                .is_some_and(|r| r > 0.0)
        );
    }

    #[rstest::rstest]
    #[case::current_only(None)]
    #[case::same_run(Some("run-cost"))]
    #[case::different_run(Some("previous-run"))]
    fn fixed_rate_work_charges_only_the_current_release_and_its_retries(
        #[case] previous_run: Option<&str>,
    ) {
        let (policies, dispatches) = two_site_pacing_fixture();
        let [work, retry, mut previous] = fixed_rate_releases();
        let mut records = vec![work, retry];
        if let Some(run) = previous_run {
            previous.key.run_id = run.into();
            records.push(previous);
        }
        let trials = parse_ndjson(&serialize_ndjson(&records).unwrap()).unwrap();

        let summary = evaluate_fixed_rate_work(&policies, &dispatches, &trials, &known_rate_card());

        assert_eq!(summary.invalidation, InvalidationState::Valid);
        assert_eq!(summary.verified_results, 4);
        assert_eq!(summary.achieved_verified_rate_per_sec, Some(8.0));
        assert_eq!(summary.total_attempts, 6);
        assert!(summary.includes_client_processes);
        assert_eq!(summary.total_cpu_seconds.copied_value(), Some(4.0));
        assert_eq!(summary.total_ram_gb_seconds.copied_value(), Some(8.0));
        assert_eq!(summary.compute_usd_per_1k_verified.as_usd(), Some(20.0));
        assert_eq!(
            summary.dedicated_host_usd_per_1k_verified.as_usd(),
            Some(0.375)
        );
        assert_eq!(
            summary.external_service_usd_per_1k_verified.as_usd(),
            Some(25.0)
        );
    }

    #[rstest::rstest]
    #[case::dispatches(two_site_pacing_fixture().1, 6, 4, Some(8.0))]
    #[case::no_dispatches(vec![], 0, 0, None)]
    fn previous_release_alone_cannot_supply_a_fixed_rate_window(
        #[case] dispatches: Vec<OriginDispatchTimestamp>,
        #[case] attempts: u64,
        #[case] verified: u64,
        #[case] rate: Option<f64>,
    ) {
        let (policies, _) = two_site_pacing_fixture();
        let [_, _, previous] = fixed_rate_releases();
        let trials = parse_ndjson(&serialize_ndjson(&[previous]).unwrap()).unwrap();

        let summary = evaluate_fixed_rate_work(&policies, &dispatches, &trials, &known_rate_card());

        assert_eq!(summary.invalidation, InvalidationState::Valid);
        assert_eq!(summary.total_attempts, attempts);
        assert_eq!(summary.verified_results, verified);
        assert_eq!(summary.achieved_verified_rate_per_sec, rate);
        assert!(!summary.includes_client_processes);
        assert_eq!(summary.total_cpu_seconds.copied_value(), None);
        assert_eq!(summary.total_ram_gb_seconds.copied_value(), None);
        assert_eq!(summary.compute_usd_per_1k_verified, CostValue::unknown());
        assert_eq!(
            summary.dedicated_host_usd_per_1k_verified,
            CostValue::unknown()
        );
        assert_eq!(
            summary.external_service_usd_per_1k_verified,
            CostValue::unknown()
        );
    }

    fn remove_pacing_warmup(row: &mut Layer3TrialRecord) {
        crate::common::capture_fixture_workload(row);
        let provenance = row.provenance.as_mut().expect("trial provenance");
        provenance
            .workload
            .as_mut()
            .expect("warm job")
            .verified_warmups = 0;
    }

    #[rstest::rstest]
    #[case::host(|r: &mut Layer3TrialRecord| r.invalidation = InvalidationState::InvalidatedHost {
        reason: "host unsettled".into(),
    }, "invalidated_host")]
    #[case::network(|r: &mut Layer3TrialRecord| r.invalidation = InvalidationState::InvalidatedNetwork {
        reason: "network unavailable".into(),
    }, "invalidated_network")]
    #[case::unreported_warmup(remove_pacing_warmup, "invalidated_oracle")]
    fn invalid_fixed_rate_work_retains_observations_without_pricing_the_window(
        #[case] invalidate: fn(&mut Layer3TrialRecord),
        #[case] cause: &str,
    ) {
        let (policies, dispatches) = two_site_pacing_fixture();
        let (work, mut failed) = fixed_rate_trial_pair();
        invalidate(&mut failed);

        let summary =
            evaluate_fixed_rate_work(&policies, &dispatches, &[work, failed], &known_rate_card());

        assert_eq!(summary.invalidation.label(), cause);
        assert_eq!(summary.total_attempts, 6);
        assert_eq!(summary.verified_results, 4);
        assert_eq!(summary.total_cpu_seconds.copied_value(), Some(4.0));
        assert_eq!(summary.total_ram_gb_seconds.copied_value(), Some(8.0));
        assert_eq!(summary.achieved_verified_rate_per_sec, None);
        assert_eq!(summary.cpu_seconds_per_1k_verified, None);
        assert_eq!(summary.ram_gb_seconds_per_1k_verified, None);
        assert_eq!(summary.compute_usd_per_1k_verified, CostValue::unknown());
        assert_eq!(
            summary.dedicated_host_usd_per_1k_verified,
            CostValue::unknown()
        );
        assert_eq!(
            summary.external_service_usd_per_1k_verified,
            CostValue::unknown()
        );
        let origin = &summary.per_origin["beta.proving-ground.test"];
        assert_eq!(origin.pacing_violations, 1);
        assert_eq!(origin.verified_results, 2);
        assert_eq!(origin.achieved_rate_per_sec, None);
    }

    #[rstest::rstest]
    #[case::other_product(|r: &mut Layer3TrialRecord| r.key.arm = "spider".into())]
    #[case::mixed_invocations(|r: &mut Layer3TrialRecord| r.key.run_id = "another run".into())]
    fn mismatched_fixed_rate_work_cannot_claim_credit_for_another_run(
        #[case] corrupt: fn(&mut Layer3TrialRecord),
    ) {
        let (policies, dispatches) = two_site_pacing_fixture();
        let (work, mut failed) = fixed_rate_trial_pair();
        failed.key.block = work.key.block;
        corrupt(&mut failed);

        let summary =
            evaluate_fixed_rate_work(&policies, &dispatches, &[work, failed], &known_rate_card());

        assert_only_dispatch_observations(&summary);
    }

    #[rstest::rstest]
    #[case::foreign_retry(0, Some("retryable 429".into()))]
    #[case::foreign_delivery(4, None)]
    fn fixed_rate_blocks_from_different_runs_leave_only_dispatch_observations(
        #[case] results: u64,
        #[case] failure: Option<String>,
    ) {
        let (policies, dispatches) = two_site_pacing_fixture();
        let (work, mut foreign) = fixed_rate_trial_pair();
        foreign.key.run_id = "another run".into();
        foreign.verified_results = results;
        foreign.failed_reason = failure;
        let trials = parse_ndjson(&serialize_ndjson(&[work, foreign]).unwrap()).unwrap();

        let summary = evaluate_fixed_rate_work(&policies, &dispatches, &trials, &known_rate_card());

        assert_only_dispatch_observations(&summary);
    }

    fn assert_only_dispatch_observations(summary: &FixedRateWorkSummary) {
        assert!(matches!(
            summary.invalidation,
            InvalidationState::InvalidatedOracle { .. }
        ));
        assert_eq!(summary.verified_results, 0);
        assert_eq!(summary.total_attempts, 6);
        assert_eq!(summary.achieved_verified_rate_per_sec, None);
        assert_eq!(summary.total_cpu_seconds.copied_value(), None);
        assert_eq!(summary.total_ram_gb_seconds.copied_value(), None);
        assert_eq!(summary.cpu_seconds_per_1k_verified, None);
        assert_eq!(summary.ram_gb_seconds_per_1k_verified, None);
        assert_eq!(summary.compute_usd_per_1k_verified, CostValue::unknown());
        assert_eq!(
            summary.external_service_usd_per_1k_verified,
            CostValue::unknown()
        );
        assert_eq!(
            summary.dedicated_host_usd_per_1k_verified,
            CostValue::unknown()
        );
        let alpha = &summary.per_origin["alpha.proving-ground.test"];
        assert_eq!(alpha.verified_results, 2);
        assert_eq!(alpha.achieved_rate_per_sec, None);
        let beta = &summary.per_origin["beta.proving-ground.test"];
        assert_eq!(beta.pacing_violations, 1);
        assert_eq!(beta.verified_results, 2);
        assert_eq!(beta.achieved_rate_per_sec, None);
    }

    fn interleaved_replacement() -> Vec<Layer3TrialRecord> {
        let (work, retry) = fixed_rate_trial_pair();
        let peer = cost_trial("polite", "spider", 1, "retry", 0, (0.5, 1.0, 250.0));
        let mut replacements = [retry.clone(), peer.clone()];
        for row in &mut replacements {
            row.key.run_id = "replacement".into();
            row.key.attempt_id.push_str("-redo");
        }
        apply_interleaved_redo(
            &[work, retry, peer],
            &replacements,
            "2026-12-20T08:00:00Z",
            19,
            Some(RedoInvalidationReason::HostInvalidated),
        )
        .unwrap()
    }

    #[test]
    fn fixed_rate_replacement_keeps_its_original_source_and_charges_only_active_work() {
        let (policies, dispatches) = two_site_pacing_fixture();
        let trials = parse_ndjson(&serialize_ndjson(&interleaved_replacement()).unwrap()).unwrap();

        let summary = evaluate_fixed_rate_work(&policies, &dispatches, &trials, &known_rate_card());

        assert_eq!(summary.invalidation, InvalidationState::Valid);
        assert_eq!(summary.verified_results, 4);
        assert_eq!(summary.achieved_verified_rate_per_sec, Some(8.0));
        assert_eq!(summary.total_cpu_seconds.copied_value(), Some(4.5));
        assert_eq!(summary.total_ram_gb_seconds.copied_value(), Some(9.0));
        assert_eq!(summary.compute_usd_per_1k_verified.as_usd(), Some(22.5));
        assert_eq!(
            summary.dedicated_host_usd_per_1k_verified.as_usd(),
            Some(0.4375)
        );
    }

    #[rstest::rstest]
    #[case::active_only(|rows: &mut Vec<Layer3TrialRecord>| rows.retain(Layer3TrialRecord::is_active))]
    #[case::single_invocation_without_source(|rows: &mut Vec<Layer3TrialRecord>| {
        rows.retain(|row| row.is_active() && row.redo_generation > 0);
    })]
    #[case::foreign_original(|rows: &mut Vec<Layer3TrialRecord>| {
        for row in rows.iter_mut().filter(|row| row.archived) {
            row.key.run_id = "foreign".into();
        }
    })]
    #[case::wrong_partition(|rows: &mut Vec<Layer3TrialRecord>| {
        for row in rows.iter_mut().filter(|row| row.archived) {
            row.key.arm.push_str("@previous");
        }
    })]
    #[case::changed_task(|rows: &mut Vec<Layer3TrialRecord>| rows[1].key.task = "other".into())]
    #[case::changed_build(|rows: &mut Vec<Layer3TrialRecord>| rows[1].key.commit = "changed".into())]
    #[case::missing_arm(|rows: &mut Vec<Layer3TrialRecord>| { rows.remove(2); })]
    #[case::generation_gap(|rows: &mut Vec<Layer3TrialRecord>| {
        for row in rows.iter_mut().filter(|row| row.is_active() && row.key.block == 1) {
            row.redo_generation = 2;
        }
    })]
    fn fixed_rate_replacement_requires_a_complete_source_history(
        #[case] change: fn(&mut Vec<Layer3TrialRecord>),
    ) {
        let (policies, dispatches) = two_site_pacing_fixture();
        let mut trials = interleaved_replacement();
        change(&mut trials);

        let summary = evaluate_fixed_rate_work(&policies, &dispatches, &trials, &known_rate_card());

        assert_only_dispatch_observations(&summary);
    }

    #[test]
    fn fixed_rate_dispatches_alone_keep_their_own_counts_and_span() {
        let (policies, dispatches) = two_site_pacing_fixture();

        let summary = evaluate_fixed_rate_work(&policies, &dispatches, &[], &known_rate_card());

        assert_eq!(summary.invalidation, InvalidationState::Valid);
        assert_eq!(summary.total_attempts, 6);
        assert_eq!(summary.verified_results, 4);
        assert_eq!(summary.achieved_verified_rate_per_sec, Some(8.0));
        assert_eq!(summary.total_cpu_seconds.copied_value(), None);
        assert_eq!(summary.total_ram_gb_seconds.copied_value(), None);
        assert_eq!(summary.compute_usd_per_1k_verified, CostValue::unknown());
    }

    #[test]
    fn archived_invalidation_does_not_remove_active_fixed_rate_work() {
        let (work, mut archived) = fixed_rate_trial_pair();
        archived.archived = true;
        archived.invalidation = InvalidationState::InvalidatedOracle {
            reason: "archived failed setup".into(),
        };

        let summary = evaluate_fixed_rate_work(&[], &[], &[archived, work], &known_rate_card());

        assert_eq!(summary.invalidation, InvalidationState::Valid);
        assert_eq!(summary.verified_results, 4);
        assert_eq!(summary.total_attempts, 1);
        assert_eq!(summary.achieved_verified_rate_per_sec, Some(4.0));
        assert_eq!(summary.cpu_seconds_per_1k_verified, Some(750.0));
        assert_eq!(summary.ram_gb_seconds_per_1k_verified, Some(1_500.0));
    }

    #[test]
    fn doubling_verified_volume_leaves_unit_costs_per_1k_unchanged() {
        let card = known_rate_card();
        let (work, retry_fail) = fixed_rate_trial_pair();
        let mut work_2 = work.clone();
        work_2.key.block = 2;
        work_2.key.attempt_id = "polite-foxhound-b2-work".to_owned();
        let mut retry_fail_2 = retry_fail.clone();
        retry_fail_2.key.block = 3;
        retry_fail_2.key.attempt_id = "polite-foxhound-b3-retry".to_owned();

        let doubled_views =
            build_views(&[work, retry_fail, work_2, retry_fail_2], &card).expect("doubled views");
        assert_eq!(doubled_views[0].view1_raw.verified_results, 8);
        assert!(
            (doubled_views[0]
                .view4_compute_density
                .usd_per_1k_verified
                .as_usd()
                .expect("doubled compute")
                - 20.0)
                .abs()
                < 1e-9
        );
        assert!(
            (doubled_views[0]
                .view3_dedicated_host
                .usd_per_1k_verified
                .as_usd()
                .expect("doubled host")
                - 0.375)
                .abs()
                < 1e-9
        );
        assert!(
            (doubled_views[0]
                .external_service_charges
                .usd_per_1k_verified
                .as_usd()
                .expect("doubled ext")
                - 25.0)
                .abs()
                < 1e-9
        );
    }

    #[test]
    fn fixed_rate_pacing_detects_max_in_flight_concurrency_violations() {
        let card = known_rate_card();
        let policies = vec![OriginPacingPolicy {
            origin: "overlap.proving-ground.test".to_owned(),
            min_interval_ms: 100.0,
            max_in_flight: 1,
        }];
        // Dispatches respect min_interval_ms = 100ms (0, 100, 200ms) but overlap in flight until 500..700ms!
        let dispatches = vec![
            OriginDispatchTimestamp {
                origin: "overlap.proving-ground.test".to_owned(),
                dispatched_at_ms: 0.0,
                completed_at_ms: 500.0,
                verified: true,
                is_retry: false,
            },
            OriginDispatchTimestamp {
                origin: "overlap.proving-ground.test".to_owned(),
                dispatched_at_ms: 100.0,
                completed_at_ms: 600.0,
                verified: true,
                is_retry: false,
            },
            OriginDispatchTimestamp {
                origin: "overlap.proving-ground.test".to_owned(),
                dispatched_at_ms: 200.0,
                completed_at_ms: 700.0,
                verified: true,
                is_retry: false,
            },
        ];
        let (work, _) = fixed_rate_trial_pair();
        let summary = evaluate_fixed_rate_work(&policies, &dispatches, &[work], &card);

        assert!(!summary.all_origin_policies_respected);
        let origin = &summary.per_origin["overlap.proving-ground.test"];
        assert_eq!(origin.policy_max_in_flight, 1);
        assert_eq!(origin.observed_max_in_flight, 3);
        assert_eq!(origin.pacing_violations, 2);
    }
}

mod trial_provenance {
    #[cfg(unix)]
    use goodfetch_bench::baseline::{
        Baseline0Request, build_baseline_0_layer3_compare_requests, plan_baseline_0_campaign,
        verify_baseline_0_shipped_binaries,
    };
    #[cfg(unix)]
    use goodfetch_bench::calibration::load_builtin_calibration;
    #[cfg(unix)]
    use goodfetch_bench::compare::{
        ShippedBinaryBuildInfo, verify_requested_shipped_binaries, verify_shipped_binary,
    };
    use goodfetch_bench::competitor::{
        CompileAxis, GuaranteeAxis, LifecycleKind, RowClass, TargetOs, default_registry_dir,
        default_workspace_root, load_competitor_dir, validate_manifest,
    };
    use goodfetch_bench::first_party::{
        EngineTransportMode, foxhound_settings_for_scenario,
        validate_foxhound_default_settings_preserve_normal_work,
    };
    use goodfetch_bench::stats::{
        ClaimsManifest, PreRegisteredClaim, PrimaryMetric, audit_spider_http_claims_primary,
    };
    use goodfetch_bench::trial_schema::Layer3TrialRecord;
    #[cfg(unix)]
    use goodfetch_bench::types::NetworkLatencyProfile;
    use goodfetch_bench::types::{
        ComparisonVersionTrack, DefaultPacingOverride, DocumentCacheState, ExecutableCacheEvidence,
        ExecutionClass, PageCacheMode, ProvenanceViolationKind, RecoveryCapability,
        SHIPPED_LINUX_MUSL_TARGET, SandboxCondition, TrialProvenance, UnavoidableCleanStopWork,
    };
    use goodfetch_bench::views::{audit_trials_provenance, spider_documented_primary_allocator};

    use crate::common::TrialBuilder;
    #[cfg(unix)]
    use crate::common::VERSION_COMMIT;

    #[cfg(unix)]
    fn write_stub_binary(
        dir: &std::path::Path,
        name: &str,
        info: &ShippedBinaryBuildInfo,
    ) -> std::path::PathBuf {
        let payload = serde_json::to_string(info).expect("serialize build info");
        write_probe_binary(
            dir,
            name,
            &format!("printf '%s\\n' '{}'", payload.replace('\'', "'\\''")),
        )
    }

    #[cfg(unix)]
    fn write_probe_binary(
        dir: &std::path::Path,
        name: &str,
        build_info_command: &str,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join(name);
        // Dispatch by argv[0] so cross-Product copies can report the correct
        // identity while retaining byte-for-byte identical executables.
        let script = format!(
            r#"#!/bin/sh
case "$1" in
  --version)
    case "${{0##*/}}" in
      foxhound-*) echo 'goodfetch-foxhound 0.0.0' ;;
      collie-*) echo 'goodfetch-collie 0.0.0' ;;
      *) exit 1 ;;
    esac ;;
  --build-info-json) {build_info_command} ;;
  *) exit 1 ;;
esac
"#
        );
        std::fs::write(&path, script).expect("write stub binary");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod stub binary");
        path
    }

    #[cfg(unix)]
    fn base_and_peak_build_infos(head: &str) -> (ShippedBinaryBuildInfo, ShippedBinaryBuildInfo) {
        let held_out = goodfetch_bench::pgo::load_and_verify_pgo_manifest(
            &goodfetch_bench::pgo::default_committed_pgo_dir(),
        )
        .expect("committed held-out profile");
        let base = ShippedBinaryBuildInfo {
            allocator: "mimalloc".to_owned(),
            profile: "release".to_owned(),
            pgo_corpus_sha256: None,
            symbol_ordering: false,
            target_triple: SHIPPED_LINUX_MUSL_TARGET.to_owned(),
            commit_sha: head.to_owned(),
            tree_dirty: false,
        };
        let peak = ShippedBinaryBuildInfo {
            pgo_corpus_sha256: Some(held_out.profdata_sha256),
            symbol_ordering: true,
            ..base.clone()
        };
        (base, peak)
    }

    fn musl_provenance(sha: &str, path: &str) -> TrialProvenance {
        TrialProvenance {
            execution_class: Some(goodfetch_bench::types::ExecutionClass::StrictExclusive),
            descriptive_reason: None,
            workload: None,
            shipped_build: None,
            binary_target_triple: Some(SHIPPED_LINUX_MUSL_TARGET.to_owned()),
            binary_path: Some(path.to_owned()),
            binary_sha256: Some(sha.to_owned()),
            declared_shared_binary: false,
            used_linked_fallback: false,
            undeclared_binary_reuse: false,
            requested_executable_cache: Some(PageCacheMode::Cold),
            executable_cache_evidence: ExecutableCacheEvidence::Verified {
                applied: PageCacheMode::Cold,
                method: "posix_fadvise_dontneed".to_owned(),
            },
            document_cache_state: Some(DocumentCacheState::Cold),
            expected_browser_sandbox: None,
            observed_browser_sandbox: None,
            declared_guarantees: vec!["no-browser-on-http".to_owned()],
            required_guarantees: vec!["no-browser-on-http".to_owned()],
            unavoidable_clean_stop_work: None,
            recovery_capability: None,
            version_track: None,
            default_pacing_override: None,
        }
    }

    fn clean_foxhound_trial() -> Layer3TrialRecord {
        TrialBuilder::new("raw", "foxhound", "foxhound", 0)
            .concurrency(4)
            .provenance(Some(musl_provenance(
                "sha256:1111111111111111111111111111111111111111111111111111111111111111",
                "/opt/goodfetch/bin/foxhound-peak-musl",
            )))
            .build()
    }

    #[cfg(unix)]
    #[test]
    fn verify_requested_shipped_binaries_accepts_distinct_musl_binaries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (base_musl, peak_musl) = base_and_peak_build_infos(VERSION_COMMIT);
        let base_bin = write_stub_binary(tmp.path(), "foxhound-base-musl", &base_musl);
        let peak_bin = write_stub_binary(tmp.path(), "foxhound-peak-musl", &peak_musl);

        let verified = verify_requested_shipped_binaries(
            Some(&base_bin),
            Some(&peak_bin),
            VERSION_COMMIT,
            true,
        )
        .expect("shipped musl base+peak must pass publishable check");
        let base = verified.base.expect("base");
        let peak = verified.peak.expect("peak");
        assert_eq!(base.build_info.target_triple, SHIPPED_LINUX_MUSL_TARGET);
        assert_eq!(base.build_info, base_musl);
        assert_eq!(peak.build_info, peak_musl);
        assert_eq!(base.product.as_str(), "foxhound");
        assert_eq!(base.version.as_str(), "0.0.0");
        assert_eq!(peak.product, base.product);
        assert_eq!(peak.version, base.version);
        assert_ne!(base.sha256, peak.sha256);
    }

    #[cfg(unix)]
    #[test]
    fn verify_shipped_binary_rejects_wrong_target_for_publishable_and_preserves_exploratory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (base_musl, _) = base_and_peak_build_infos(VERSION_COMMIT);
        let wrong_target_gnu = ShippedBinaryBuildInfo {
            target_triple: "x86_64-unknown-linux-gnu".to_owned(),
            ..base_musl
        };
        let gnu_bin = write_stub_binary(tmp.path(), "foxhound-base-gnu", &wrong_target_gnu);

        let wrong_err = verify_shipped_binary(&gnu_bin, CompileAxis::Base, VERSION_COMMIT, true)
            .expect_err("wrong target triple must fail closed for publishable claims")
            .to_string();
        assert!(
            wrong_err.contains(SHIPPED_LINUX_MUSL_TARGET),
            "expected musl target diagnostic, got: {wrong_err}"
        );

        let exploratory = verify_shipped_binary(&gnu_bin, CompileAxis::Base, VERSION_COMMIT, false)
            .expect("exploratory run must preserve non-musl binary metadata");
        assert_eq!(
            exploratory.build_info.target_triple,
            "x86_64-unknown-linux-gnu"
        );
    }

    #[cfg(unix)]
    #[test]
    fn verify_requested_shipped_binaries_rejects_identical_digest_at_distinct_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (base_musl, peak_musl) = base_and_peak_build_infos(VERSION_COMMIT);
        let base_json = serde_json::to_string(&base_musl).expect("base json");
        let peak_json = serde_json::to_string(&peak_musl).expect("peak json");
        // Identical executable content copied to two distinct paths that dispatch on argv[0].
        let command = format!(
            r#"case "${{0##*/}}" in
    foxhound-peak-copy) printf '%s\n' '{}' ;;
    foxhound-base-copy) printf '%s\n' '{}' ;;
    *) exit 1 ;;
  esac"#,
            peak_json.replace('\'', "'\\''"),
            base_json.replace('\'', "'\\''"),
        );
        let base_copy = write_probe_binary(tmp.path(), "foxhound-base-copy", &command);
        let peak_copy = write_probe_binary(tmp.path(), "foxhound-peak-copy", &command);

        let err = verify_requested_shipped_binaries(
            Some(&base_copy),
            Some(&peak_copy),
            VERSION_COMMIT,
            true,
        )
        .expect_err("identical SHA-256 across distinct paths must fail closed")
        .to_string();
        assert!(
            err.contains("content digest"),
            "expected duplicate digest diagnostic, got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn baseline_0_request_threads_shipped_binaries_and_lifecycle_into_compare_request() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (base_musl, peak_musl) = base_and_peak_build_infos(VERSION_COMMIT);
        let fh_base_bin = write_stub_binary(tmp.path(), "foxhound-base-musl", &base_musl);
        let fh_peak_bin = write_stub_binary(tmp.path(), "foxhound-peak-musl", &peak_musl);
        let co_base_bin = write_stub_binary(tmp.path(), "collie-base-musl", &base_musl);
        let co_peak_bin = write_stub_binary(tmp.path(), "collie-peak-musl", &peak_musl);

        let cal = load_builtin_calibration();
        let req = Baseline0Request {
            foxhound_base_bin: Some(fh_base_bin.clone()),
            foxhound_peak_bin: Some(fh_peak_bin.clone()),
            collie_base_bin: Some(co_base_bin.clone()),
            collie_peak_bin: Some(co_peak_bin.clone()),
            lifecycle: LifecycleKind::Cold,
            ..Baseline0Request::default()
        };
        let plan = plan_baseline_0_campaign(&cal, &req);
        let split = build_baseline_0_layer3_compare_requests(
            &req,
            &plan,
            NetworkLatencyProfile::Rtt0,
            tmp.path(),
        );
        assert_eq!(
            split.foxhound.base_bin.as_deref(),
            Some(fh_base_bin.as_path())
        );
        assert_eq!(
            split.foxhound.peak_bin.as_deref(),
            Some(fh_peak_bin.as_path())
        );
        assert_eq!(
            split.foxhound.exclude_competitors,
            vec!["collie".to_owned()]
        );
        assert_eq!(split.foxhound.lifecycle, LifecycleKind::Cold);

        assert_eq!(
            split.collie.base_bin.as_deref(),
            Some(co_base_bin.as_path())
        );
        assert_eq!(
            split.collie.peak_bin.as_deref(),
            Some(co_peak_bin.as_path())
        );
        assert_eq!(
            split.collie.exclude_competitors,
            vec!["foxhound".to_owned()]
        );
        assert_eq!(split.collie.lifecycle, LifecycleKind::Cold);

        // Identical stub script bytes across distinct product paths must fail closed in publishable mode.
        let dup_err = verify_baseline_0_shipped_binaries(&req, VERSION_COMMIT, true)
            .expect_err(
                "identical binary digest reused across foxhound and collie must fail closed",
            )
            .to_string();
        assert!(
            dup_err.contains("cross-product binary reuse"),
            "expected cross-product binary reuse diagnostic, got: {dup_err}"
        );
    }

    #[test]
    fn provenance_audit_accepts_clean_shipped_musl_trial() {
        let clean = clean_foxhound_trial();
        let audit = audit_trials_provenance(&[clean], ExecutionClass::StrictExclusive);
        assert!(
            audit.claim_eligible,
            "clean musl trial must be eligible: {:?}",
            audit.violations
        );
        assert!(audit.publishable);
        assert_eq!(audit.violations, Vec::new());
    }

    #[test]
    fn provenance_audit_rejects_missing_provenance_under_strict_exclusive_and_preserves_dev_isolated()
     {
        let mut missing = clean_foxhound_trial();
        missing.provenance = None;

        let strict = audit_trials_provenance(&[missing.clone()], ExecutionClass::StrictExclusive);
        assert!(!strict.claim_eligible);
        assert!(!strict.publishable);
        assert!(
            strict
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::MissingTrialProvenance)
        );

        let dev = audit_trials_provenance(&[missing], ExecutionClass::DevIsolated);
        assert!(!dev.claim_eligible);
        assert!(!dev.publishable);
        assert_eq!(dev.preserved_exploratory_trials, 1);
    }

    #[test]
    fn provenance_audit_rejects_missing_first_party_target_triple() {
        let mut no_target = clean_foxhound_trial();
        no_target
            .provenance
            .as_mut()
            .expect("prov")
            .binary_target_triple = None;

        let audit = audit_trials_provenance(&[no_target], ExecutionClass::StrictExclusive);
        assert!(!audit.claim_eligible);
        assert!(
            audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::WrongBinaryTarget)
        );
    }

    #[test]
    fn provenance_audit_rejects_wrong_binary_target_and_preserves_dev_isolated() {
        let mut wrong_target = clean_foxhound_trial();
        wrong_target
            .provenance
            .as_mut()
            .expect("prov")
            .binary_target_triple = Some("x86_64-unknown-linux-gnu".to_owned());

        let strict =
            audit_trials_provenance(&[wrong_target.clone()], ExecutionClass::StrictExclusive);
        assert!(!strict.claim_eligible);
        assert!(
            strict
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::WrongBinaryTarget)
        );

        let dev = audit_trials_provenance(&[wrong_target], ExecutionClass::DevIsolated);
        assert!(!dev.publishable);
        assert_eq!(dev.preserved_exploratory_trials, 1);
    }

    #[test]
    fn provenance_audit_rejects_linked_fallback_and_preserves_dev_isolated() {
        let mut linked = clean_foxhound_trial();
        linked
            .provenance
            .as_mut()
            .expect("prov")
            .used_linked_fallback = true;

        let strict = audit_trials_provenance(&[linked.clone()], ExecutionClass::StrictExclusive);
        assert!(!strict.claim_eligible);
        assert!(
            strict
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::LinkedFallbackDisallowed)
        );

        let dev = audit_trials_provenance(&[linked], ExecutionClass::DevIsolated);
        assert!(!dev.publishable);
        assert_eq!(dev.preserved_exploratory_trials, 1);
    }

    #[test]
    fn provenance_audit_rejects_undeclared_binary_reuse_across_compile_axes() {
        let peak = clean_foxhound_trial();
        let mut base_reuse = peak.clone();
        base_reuse.key.compile_axis = CompileAxis::Base;
        base_reuse.key.attempt_id = "base-reuse".to_owned();

        let audit = audit_trials_provenance(&[peak, base_reuse], ExecutionClass::StrictExclusive);
        assert!(!audit.claim_eligible);
        assert!(
            audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::UndeclaredBinaryReuse),
            "reusing identical binary digest across Base and Peak must fail: {:?}",
            audit.violations
        );
    }

    #[test]
    fn provenance_audit_rejects_missing_executable_cache_evidence() {
        let mut missing_cache = clean_foxhound_trial();
        missing_cache
            .provenance
            .as_mut()
            .expect("prov")
            .executable_cache_evidence = ExecutableCacheEvidence::Missing {
            reason: "drop_caches not confirmed".to_owned(),
        };

        let audit = audit_trials_provenance(&[missing_cache], ExecutionClass::StrictExclusive);
        assert!(!audit.claim_eligible);
        assert!(
            audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::MissingExecutableCacheEvidence)
        );
    }

    #[test]
    fn provenance_audit_rejects_mismatched_browser_sandbox() {
        let mut sb_cand_prov = musl_provenance(
            "sha256:2222222222222222222222222222222222222222222222222222222222222222",
            "/opt/goodfetch/bin/foxhound-peak-musl",
        );
        sb_cand_prov.expected_browser_sandbox = Some(SandboxCondition::Full);
        sb_cand_prov.observed_browser_sandbox = Some(SandboxCondition::Full);
        let sb_cand = TrialBuilder::new("rendered", "foxhound", "foxhound", 0)
            .concurrency(4)
            .provenance(Some(sb_cand_prov))
            .build();

        let mut sb_rival_prov = musl_provenance(
            "sha256:3333333333333333333333333333333333333333333333333333333333333333",
            "/opt/playwright/node",
        );
        sb_rival_prov.binary_target_triple = None;
        sb_rival_prov.expected_browser_sandbox = Some(SandboxCondition::Full);
        sb_rival_prov.observed_browser_sandbox = Some(SandboxCondition::Disabled);
        let sb_rival = TrialBuilder::new("rendered", "playwright", "playwright", 0)
            .concurrency(4)
            .provenance(Some(sb_rival_prov))
            .build();

        let audit = audit_trials_provenance(&[sb_cand, sb_rival], ExecutionClass::StrictExclusive);
        assert!(!audit.claim_eligible);
        assert!(
            audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::MismatchedBrowserSandbox),
            "mismatched browser sandbox must fail closed: {:?}",
            audit.violations
        );
    }

    #[test]
    fn spider_manifest_separates_build_settings_from_guarantee_selection() {
        let ws = default_workspace_root();
        let spider =
            load_competitor_dir(&default_registry_dir(&ws).join("spider"), &ws).expect("spider");
        let peak_default = spider
            .manifest
            .profiles
            .peak_default
            .as_ref()
            .expect("spider peak_default");
        let peak_matched = &spider.manifest.profiles.peak_matched;
        assert_eq!(peak_default.allocator, peak_matched.allocator);
        assert_eq!(peak_default.pgo, peak_matched.pgo);
        assert_eq!(peak_default.symbol_ordering, peak_matched.symbol_ordering);

        let mut conflated = spider.manifest.clone();
        conflated
            .profiles
            .peak_default
            .as_mut()
            .expect("peak_default")
            .allocator = "mimalloc".to_owned();
        let err = validate_manifest(&conflated, &spider.dir, &ws)
            .expect_err("divergent allocator between peak_default and peak_matched must fail");
        assert!(
            err.iter().any(|m| m.contains("guarantee")),
            "expected build/guarantee separation diagnostic, got: {err:?}"
        );
    }

    #[rstest::rstest]
    #[case::base_matched(CompileAxis::Base, GuaranteeAxis::Matched)]
    #[case::peak_matched(CompileAxis::Peak, GuaranteeAxis::Matched)]
    #[case::peak_default(CompileAxis::Peak, GuaranteeAxis::Default)]
    fn spider_enforces_the_requested_worker_ceiling(
        #[case] compile: CompileAxis,
        #[case] guarantee: GuaranteeAxis,
    ) {
        const KEY: &str = "SPIDER_RESPECT_CONCURRENCY_UNDER_LOAD";
        let ws = default_workspace_root();
        let spider =
            load_competitor_dir(&default_registry_dir(&ws).join("spider"), &ws).expect("spider");
        let env = spider
            .manifest
            .run_cmd
            .resolve_env(TargetOs::current(), &spider.dir, &ws);
        assert_eq!(env.get(KEY).map(String::as_str), Some("1"));
        let profiles = spider
            .manifest
            .resolve_cell_profiles(compile, guarantee, true);
        assert_ne!(profiles, []);
        assert!(profiles.iter().all(|p| !p.env.contains_key(KEY)));
    }

    #[test]
    fn spider_manifest_declares_all_three_allocators_with_distinct_run_targets() {
        let ws = default_workspace_root();
        let spider =
            load_competitor_dir(&default_registry_dir(&ws).join("spider"), &ws).expect("spider");
        let variant_names: Vec<&str> = spider
            .manifest
            .build_variants
            .iter()
            .map(|v| v.allocator.as_str())
            .collect();
        assert_eq!(variant_names, vec!["system", "jemalloc", "mimalloc"]);
        assert!(
            spider
                .manifest
                .build_variants
                .iter()
                .all(|v| v.row_class == RowClass::Main)
        );

        let os = TargetOs::current();
        let sys_argv =
            spider
                .manifest
                .run_cmd
                .resolve_argv_with_allocator(os, &spider.dir, &ws, "system");
        let je_argv =
            spider
                .manifest
                .run_cmd
                .resolve_argv_with_allocator(os, &spider.dir, &ws, "jemalloc");
        let mi_argv =
            spider
                .manifest
                .run_cmd
                .resolve_argv_with_allocator(os, &spider.dir, &ws, "mimalloc");
        assert_ne!(sys_argv, je_argv);
        assert_ne!(sys_argv, mi_argv);
        assert_ne!(je_argv, mi_argv);
    }

    #[test]
    fn spider_documented_primary_allocator_matches_manifest_including_scale() {
        let ws = default_workspace_root();
        let spider =
            load_competitor_dir(&default_registry_dir(&ws).join("spider"), &ws).expect("spider");
        for (workload, expected) in [
            ("raw", "jemalloc"),
            ("polite", "jemalloc"),
            ("realistic", "jemalloc"),
            ("scale", "jemalloc"),
            ("handled", "mimalloc"),
            ("extraction", "mimalloc"),
            ("auto", "mimalloc"),
        ] {
            assert_eq!(
                spider.manifest.documented_primary_allocator(workload),
                Some(expected),
                "manifest primary allocator mismatch for `{workload}`"
            );
            assert_eq!(
                spider_documented_primary_allocator(workload),
                expected,
                "runtime primary allocator mismatch for `{workload}`"
            );
        }
    }

    #[test]
    fn provenance_audit_enforces_complete_spider_http_allocator_set_even_without_provenance() {
        let mk_spider = |alloc: &str, axis: CompileAxis, sha: &str| {
            let mut p = musl_provenance(sha, &format!("/opt/spider-{alloc}"));
            p.binary_target_triple = None;
            TrialBuilder::new("raw", "spider", "spider", 0)
                .concurrency(4)
                .compile_axis(axis)
                .guarantee_axis(GuaranteeAxis::Matched)
                .allocator(alloc)
                .provenance(Some(p))
                .build()
        };
        let sp_sys = mk_spider("system", CompileAxis::Base, "sha256:sys1");
        let sp_je = mk_spider("jemalloc", CompileAxis::Peak, "sha256:je1");
        let sp_mi = mk_spider("mimalloc", CompileAxis::Peak, "sha256:mi1");

        let incomplete = audit_trials_provenance(
            &[sp_sys.clone(), sp_je.clone()],
            ExecutionClass::StrictExclusive,
        );
        assert!(!incomplete.claim_eligible);
        assert!(
            incomplete
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::IncompleteSpiderAllocatorSet)
        );

        let mut no_prov_sys = sp_sys.clone();
        no_prov_sys.provenance = None;
        let incomplete_no_prov =
            audit_trials_provenance(&[no_prov_sys], ExecutionClass::DevIsolated);
        assert!(
            incomplete_no_prov
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::IncompleteSpiderAllocatorSet),
            "Spider HTTP allocator completeness must run even when provenance is None"
        );

        let complete =
            audit_trials_provenance(&[sp_sys, sp_je, sp_mi], ExecutionClass::StrictExclusive);
        assert!(
            complete.claim_eligible,
            "all 3 spider allocators under identical guarantees must pass: {:?}",
            complete.violations
        );
    }

    #[test]
    fn spider_http_primary_claim_requires_preselected_allocator() {
        let wrong_manifest = ClaimsManifest {
            claims: vec![PreRegisteredClaim {
                id: Some("raw-primary".to_owned()),
                candidate_arm: "foxhound".to_owned(),
                rival_arm: "spider".to_owned(),
                family: "raw".to_owned(),
                compile_axis: CompileAxis::Peak,
                guarantee_axis: GuaranteeAxis::Matched,
                concurrency: 4,
                primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                workload_size: Some(100),
                workload_digest: None,
                lifecycle: Some(LifecycleKind::Warm),
                host_hard_hash: None,
                settings_profile: None,
                candidate_allocator: Some("mimalloc".to_owned()),
                rival_allocator: Some("mimalloc".to_owned()),
                candidate_build: None,
                rival_build: None,
            }],
            planned_blocks: Vec::new(),
        };
        let violations = audit_spider_http_claims_primary(&wrong_manifest);
        assert!(
            violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::WrongSpiderPrimaryAllocator),
            "raw pure-crawl Spider primary must require jemalloc: {violations:?}"
        );

        let mut right_manifest = wrong_manifest;
        right_manifest.claims[0].rival_allocator = Some("jemalloc".to_owned());
        assert_eq!(
            audit_spider_http_claims_primary(&right_manifest),
            Vec::new()
        );
    }

    #[test]
    fn provenance_audit_rejects_mixed_document_cache_states_within_pair() {
        let dc_cold = TrialBuilder::new("raw", "foxhound", "foxhound", 0)
            .concurrency(4)
            .provenance(Some(musl_provenance("sha256:dc1", "/opt/fh-peak")))
            .build();
        let mut warm_prov = musl_provenance("sha256:dc2", "/opt/scrapy");
        warm_prov.binary_target_triple = None;
        warm_prov.document_cache_state = Some(DocumentCacheState::Warm);
        let dc_warm = TrialBuilder::new("raw", "scrapy", "scrapy", 0)
            .concurrency(4)
            .provenance(Some(warm_prov))
            .build();

        let audit = audit_trials_provenance(&[dc_cold, dc_warm], ExecutionClass::StrictExclusive);
        assert!(!audit.claim_eligible);
        assert!(
            audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::MixedCacheStates)
        );
    }

    #[test]
    fn provenance_audit_rejects_missing_declared_guarantees() {
        let mut p_g = musl_provenance("sha256:g1", "/opt/fh-peak");
        p_g.required_guarantees = vec![
            "respects-robots-txt".to_owned(),
            "clean-stop-drain".to_owned(),
        ];
        p_g.declared_guarantees = vec!["respects-robots-txt".to_owned()];
        let trial = TrialBuilder::new("polite", "foxhound", "foxhound", 0)
            .concurrency(4)
            .provenance(Some(p_g))
            .build();

        let audit = audit_trials_provenance(&[trial], ExecutionClass::StrictExclusive);
        assert!(
            audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::MissingDeclaredGuarantees)
        );
    }

    #[test]
    fn provenance_audit_requires_unavoidable_clean_stop_work_in_totals() {
        let mut p_cs_ok = musl_provenance("sha256:cs1", "/opt/fh-peak");
        p_cs_ok.unavoidable_clean_stop_work = Some(UnavoidableCleanStopWork {
            extra_wall_ms: 15.0,
            extra_cpu_seconds: 0.01,
            extra_io_ops: 2,
            included_in_totals: true,
            reason: "mandatory run-state batch flush on clean stop".to_owned(),
        });
        let counted = TrialBuilder::new("raw", "foxhound", "foxhound", 0)
            .concurrency(4)
            .window_and_wall_ms(125.0, 125.0)
            .provenance(Some(p_cs_ok))
            .build();
        assert!(
            audit_trials_provenance(
                std::slice::from_ref(&counted),
                ExecutionClass::StrictExclusive
            )
            .claim_eligible
        );

        let mut excluded = counted;
        excluded
            .provenance
            .as_mut()
            .expect("prov")
            .unavoidable_clean_stop_work
            .as_mut()
            .expect("cs")
            .included_in_totals = false;
        let audit = audit_trials_provenance(&[excluded], ExecutionClass::StrictExclusive);
        assert!(
            audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::ExcludedCleanStopWork)
        );
    }

    #[test]
    fn rival_lacking_required_recovery_is_excluded_without_first_party_violation() {
        let mut rival_prov = musl_provenance("sha256:nr1", "/opt/rival-x");
        rival_prov.binary_target_triple = None;
        rival_prov.recovery_capability = Some(RecoveryCapability::Lacking {
            required: "crash-resume-checkpoint".to_owned(),
            reason: "in-memory frontier cannot resume after clean or crash stop".to_owned(),
        });
        let rival_no_rec = TrialBuilder::new("recovery", "rival-x", "rival-x", 0)
            .concurrency(4)
            .provenance(Some(rival_prov))
            .build();

        let rival_audit = audit_trials_provenance(&[rival_no_rec], ExecutionClass::StrictExclusive);
        assert!(
            rival_audit.claim_eligible,
            "rival-only lacking recovery must exclude the rival without a hard provenance violation: {:?}",
            rival_audit.violations
        );
        assert_eq!(rival_audit.violations, Vec::new());
        assert_eq!(rival_audit.excluded_tools.len(), 1);
        assert_eq!(rival_audit.excluded_tools[0].arm, "rival-x");

        let mut fp_prov = musl_provenance("sha256:nr2", "/opt/fh-peak");
        fp_prov.recovery_capability = Some(RecoveryCapability::Lacking {
            required: "crash-resume-checkpoint".to_owned(),
            reason: "missing checkpoint".to_owned(),
        });
        let fp_no_rec = TrialBuilder::new("recovery", "foxhound", "foxhound", 0)
            .concurrency(4)
            .provenance(Some(fp_prov))
            .build();
        let fp_audit = audit_trials_provenance(&[fp_no_rec], ExecutionClass::StrictExclusive);
        assert!(!fp_audit.claim_eligible);
        assert!(
            fp_audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::LackingRequiredRecovery)
        );
    }

    #[test]
    fn provenance_audit_rejects_mixed_historical_and_functional_version_tracks() {
        let mut p_hist = musl_provenance("sha256:v1", "/opt/fh-hist");
        p_hist.version_track = Some(ComparisonVersionTrack::Historical);
        let hist = TrialBuilder::new("raw", "foxhound", "foxhound", 0)
            .concurrency(4)
            .provenance(Some(p_hist))
            .build();

        let mut p_func = musl_provenance("sha256:v2", "/opt/sp-func");
        p_func.binary_target_triple = None;
        p_func.version_track = Some(ComparisonVersionTrack::Functional);
        let func = TrialBuilder::new("raw", "spider", "spider", 0)
            .concurrency(4)
            .provenance(Some(p_func))
            .build();

        let audit = audit_trials_provenance(&[hist, func], ExecutionClass::StrictExclusive);
        assert!(
            audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::MixedVersionTrack)
        );
    }

    #[test]
    fn default_settings_preserve_normal_work_and_reject_weakened_non_pacing_controls() {
        let hosts = vec!["realistic.localhost".to_owned()];
        let default_settings = foxhound_settings_for_scenario(
            "raw",
            GuaranteeAxis::Default,
            "127.0.0.1",
            &hosts,
            16,
            EngineTransportMode::Attached,
        );
        let pacing_only = DefaultPacingOverride {
            declared_delay_ms: Some(0),
            declared_domain_concurrency: Some(16),
            normal_work_preserved: true,
            weakened_non_pacing_controls: Vec::new(),
        };
        validate_foxhound_default_settings_preserve_normal_work(
            &default_settings.settings_json,
            &pacing_only,
        )
        .expect("Default Foxhound settings must preserve normal work with pacing-only override");

        let mut weakened = default_settings.settings_json.clone();
        weakened["run_state"]["durability"] = serde_json::json!("off");
        let errs = validate_foxhound_default_settings_preserve_normal_work(&weakened, &pacing_only)
            .expect_err("weakening run_state.durability at Default must fail closed");
        assert!(
            errs.iter().any(|e| e.contains("durability")),
            "expected durability diagnostic, got: {errs:?}"
        );

        let mut p_def = musl_provenance("sha256:def1", "/opt/fh-peak");
        p_def.default_pacing_override = Some(DefaultPacingOverride {
            declared_delay_ms: Some(0),
            declared_domain_concurrency: Some(16),
            normal_work_preserved: false,
            weakened_non_pacing_controls: vec!["run_state.durability=off".to_owned()],
        });
        let bad_default = TrialBuilder::new("raw", "foxhound", "foxhound", 0)
            .guarantee_axis(GuaranteeAxis::Default)
            .provenance(Some(p_def))
            .build();
        let audit = audit_trials_provenance(&[bad_default], ExecutionClass::StrictExclusive);
        assert!(
            audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::UnauthorizedDefaultWorkWeakening)
        );
    }
}

mod report_and_release_gate_reconciliation {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    use crate::common::{evaluate_fixture_input, evaluate_fixture_path};
    use goodfetch_bench::calibration::{
        CalibrationConfig, CalibrationConfigError, LiteralMarginBounds, MarginConvention,
        load_builtin_calibration, save_calibration_to_path,
    };
    use goodfetch_bench::collie_actions::ActionTaskOutcomeKind;
    use goodfetch_bench::compare::{
        COMPETITIVE_REPORT_SCHEMA_VERSION, CompetitiveReport, TargetsSummary,
    };
    use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
    use goodfetch_bench::publish::{
        DependentConclusionStatus, IsoDate, PublishError, PublishRequest, publish_run_with_git,
    };
    use goodfetch_bench::release_gate::{
        InconclusivePromotionDecision, ReleaseGateDecisionKind, ReleaseGateInput, ReleaseGateMode,
        adverse_ci_endpoint_requires_owner_decision, inconclusive_previous_requires_owner_decision,
    };
    use goodfetch_bench::stats::{
        ClaimsManifest, FeasibilityStatus, PreRegisteredClaim, PrimaryMetric, StandingComparison,
        StandingVerdict,
    };
    use goodfetch_bench::trial_schema::{InvalidationState, Layer3TrialRecord, serialize_ndjson};
    use goodfetch_bench::types::{
        CpuUsage, DeliveryTiming, ExecutionClass, Metric, RecoveryCapability,
    };
    use goodfetch_bench::views::{
        ComputeRateCard, OriginDispatchTimestamp, OriginPacingPolicy, build_views,
        evaluate_fixed_rate_work,
    };
    use goodfetch_bench::witness::action::evaluate_action_witness_file;
    use rstest::rstest;
    use tempfile::TempDir;

    use crate::common::{
        FakeGitInspector, TrialBuilder, VERSION_COMMIT, calibrated_config, playwright_manifest,
        sample_host, spider_manifest, valid_trial_provenance, write_review_windows,
    };

    fn synthetic_previous_standing(
        metric: PrimaryMetric,
        ci95_log_low: f64,
        ci95_log_high: f64,
        verdict: StandingVerdict,
    ) -> StandingComparison {
        let bounds = LiteralMarginBounds::from_relative_margin(0.05, metric.higher_is_better());
        StandingComparison {
            claim_id: Some("foxhound-vs-previous".to_owned()),
            campaign: "c-reconcile".to_owned(),
            family: "raw".to_owned(),
            host_hard_hash: "ccx53-quiet".to_owned(),
            lifecycle: LifecycleKind::Warm,
            workload_digest: "workload-raw-c16".to_owned(),
            workload_size: Some(100),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            settings_profile: None,
            concurrency: 16,
            candidate_arm: "foxhound".to_owned(),
            rival_arm: "foxhound@previous".to_owned(),
            candidate_allocator: None,
            rival_allocator: None,
            candidate_build: None,
            rival_build: None,
            primary_metric: metric,
            blocks_total: 12,
            confirmatory_block_floor: 6,
            exploratory: false,
            publishable: true,
            candidate_blocks_ok: 12,
            rival_blocks_ok: 12,
            candidate_completion_rate: Some(1.0),
            rival_completion_rate: Some(1.0),
            candidate_completion_ci95: None,
            rival_completion_ci95: None,
            candidate_feasibility: FeasibilityStatus::MeetsFloor,
            rival_feasibility: FeasibilityStatus::MeetsFloor,
            effect_ratio_geomean: Some(1.0),
            effect_ratio_hodges_lehmann: Some(1.0),
            candidate_absolute: Some(100.0),
            rival_absolute: Some(100.0),
            ci95_log_low: Some(ci95_log_low),
            ci95_log_high: Some(ci95_log_high),
            tost90_log_low: Some(ci95_log_low),
            tost90_log_high: Some(ci95_log_high),
            hodges_lehmann_log_ratio: Some(0.0),
            wilcoxon_p_value: Some(0.5),
            raw_p_value: Some(0.5),
            adjusted_p_value: Some(0.5),
            rope_delta: 0.05,
            margin_convention: MarginConvention::current(),
            rope_log_low: Some(bounds.favorable_log_low),
            rope_log_high: Some(bounds.favorable_log_high),
            verdict,
            reason: "synthetic test standing".to_owned(),
            invalidation: InvalidationState::Valid,
        }
    }

    fn make_paired_previous_input(
        metric: PrimaryMetric,
        candidate_scales: &[f64],
    ) -> ReleaseGateInput {
        let mut candidate_trials = Vec::new();
        let mut previous_release_trials = Vec::new();
        let mut planned_blocks = Vec::new();
        for (idx, &scale) in candidate_scales.iter().enumerate() {
            let block = u32::try_from(idx).expect("small block");
            let mut prev = TrialBuilder::new("raw", "foxhound", "foxhound", block)
                .window_and_wall_ms(1_000.0, 1_000.0)
                .verified(100)
                .cpu_seconds(10.0)
                .ram_gb_seconds(1.0)
                .build();

            let mut cand = prev.clone();
            match metric {
                PrimaryMetric::ThroughputVerifiedPerSec => {
                    cand.window_ms = 1_000.0 / scale;
                    cand.wall_ms = cand.window_ms;
                    cand.usage.wall_seconds = cand.wall_ms / 1_000.0;
                }
                PrimaryMetric::ComputeDensityUsdPer1k => {
                    cand.usage.cpu = Metric::Measured(CpuUsage {
                        user_seconds: 8.0 * scale,
                        system_seconds: 2.0 * scale,
                    });
                    cand.usage.ram_gb_seconds = Metric::Measured(scale);
                }
                _ => {}
            }
            planned_blocks.push(cand.planned_block_join_key());
            candidate_trials.push(cand);
            super::PREVIOUS_COMMIT.clone_into(&mut prev.key.commit);
            previous_release_trials.push(prev);
        }

        let claim = PreRegisteredClaim {
            id: Some("foxhound-vs-previous-raw".to_owned()),
            candidate_arm: "foxhound".to_owned(),
            rival_arm: "foxhound@previous".to_owned(),
            family: "raw".to_owned(),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            concurrency: 16,
            primary_metric: metric,
            workload_size: None,
            workload_digest: Some("workload-raw-c16".to_owned()),
            lifecycle: Some(LifecycleKind::Warm),
            host_hard_hash: Some("ccx53-quiet".to_owned()),
            settings_profile: None,
            candidate_allocator: None,
            rival_allocator: None,
            candidate_build: None,
            rival_build: None,
        };

        crate::common::plan_gate_fixture(ReleaseGateInput {
            candidate_version: "0.2.0".to_owned(),
            required_products: vec!["foxhound".to_owned()],
            required_families: BTreeMap::from([("foxhound".to_owned(), vec!["raw".to_owned()])]),
            candidate_trials,
            candidate_trials_path: None,
            previous_release_trials,
            previous_release_trials_path: None,
            claims: vec!["foxhound-vs-previous-raw".to_owned()],
            claims_manifest: Some(ClaimsManifest {
                claims: vec![claim],
                planned_blocks,
            }),
            claims_manifest_path: None,
            rate_card: ComputeRateCard::default_public(),
            rope_delta: 0.05,
            declared_views_valid: Some(true),
            calibration: Some(calibrated_config(12)),
            calibration_path: None,
            regression_waivers: Vec::new(),
            inconclusive_promotion_decisions: Vec::new(),
            evaluated_on: Some("2026-12-13".to_owned()),
        })
    }

    fn owner_promotion_decision(expires_on: &str) -> InconclusivePromotionDecision {
        InconclusivePromotionDecision {
            product: "foxhound".to_owned(),
            family: "raw".to_owned(),
            primary_metric: Some(PrimaryMetric::ThroughputVerifiedPerSec),
            approved_by: "Jbmanllr".to_owned(),
            approved_on: "2026-12-12".to_owned(),
            expires_on: expires_on.to_owned(),
            reason: "variance reviewed; promoting rc".to_owned(),
        }
    }

    #[rstest]
    #[case::throughput_91_102_requires_decision(
        PrimaryMetric::ThroughputVerifiedPerSec,
        (91.0_f64 / 100.0).ln(),
        (102.0_f64 / 100.0).ln(),
        true
    )]
    #[case::throughput_95_102_safe(
        PrimaryMetric::ThroughputVerifiedPerSec,
        (95.0_f64 / 100.0).ln(),
        (102.0_f64 / 100.0).ln(),
        false
    )]
    #[case::cost_105_5_requires_decision(
        PrimaryMetric::ComputeDensityUsdPer1k,
        (100.0_f64 / 105.5).ln(),
        (100.0_f64 / 98.0).ln(),
        true
    )]
    #[case::cost_105_0_safe(
        PrimaryMetric::ComputeDensityUsdPer1k,
        (100.0_f64 / 105.0).ln(),
        (100.0_f64 / 98.0).ln(),
        false
    )]
    fn literal_adverse_endpoint_distinguishes_throughput_and_cost_boundaries(
        #[case] metric: PrimaryMetric,
        #[case] ci_low: f64,
        #[case] ci_high: f64,
        #[case] expected_review: bool,
    ) {
        assert_eq!(
            adverse_ci_endpoint_requires_owner_decision(metric, 0.05, ci_low),
            expected_review
        );
        let standing =
            synthetic_previous_standing(metric, ci_low, ci_high, StandingVerdict::Inconclusive);
        assert_eq!(
            inconclusive_previous_requires_owner_decision(&standing),
            expected_review
        );
    }

    #[test]
    fn inconclusive_previous_throughput_below_95_blocks_without_owner_decision() {
        let input = make_paired_previous_input(
            PrimaryMetric::ThroughputVerifiedPerSec,
            &[
                0.88, 0.90, 0.92, 0.94, 0.96, 0.97, 0.99, 1.00, 1.01, 1.02, 1.03, 1.04,
            ],
        );
        let blocked = evaluate_fixture_input(&input, ReleaseGateMode::Release);
        assert_eq!(blocked.standings.len(), 1);
        assert_eq!(blocked.standings[0].verdict, StandingVerdict::Inconclusive);
        assert!(blocked.standings[0].ci95_log_low.expect("ci95") < 0.95_f64.ln());
        assert_eq!(blocked.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            blocked
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "inconclusive_promotion_decision_required")
        );
    }

    #[test]
    fn inconclusive_previous_throughput_passes_with_dated_owner_decision_preserving_standing() {
        let mut input = make_paired_previous_input(
            PrimaryMetric::ThroughputVerifiedPerSec,
            &[
                0.88, 0.90, 0.92, 0.94, 0.96, 0.97, 0.99, 1.00, 1.01, 1.02, 1.03, 1.04,
            ],
        );
        input
            .inconclusive_promotion_decisions
            .push(owner_promotion_decision("2026-12-20"));

        let passed = evaluate_fixture_input(&input, ReleaseGateMode::Release);
        assert_eq!(
            passed.decision,
            ReleaseGateDecisionKind::Pass,
            "valid dated owner decision should unblock promotion: {:?}",
            passed.blocking_reasons
        );
        assert_eq!(passed.standings[0].verdict, StandingVerdict::Inconclusive);
    }

    #[test]
    fn expired_inconclusive_promotion_decision_is_rejected() {
        let mut input = make_paired_previous_input(
            PrimaryMetric::ThroughputVerifiedPerSec,
            &[
                0.88, 0.90, 0.92, 0.94, 0.96, 0.97, 0.99, 1.00, 1.01, 1.02, 1.03, 1.04,
            ],
        );
        input
            .inconclusive_promotion_decisions
            .push(owner_promotion_decision("2026-12-12"));

        let res = evaluate_fixture_input(&input, ReleaseGateMode::Release);
        assert_eq!(res.decision, ReleaseGateDecisionKind::Failed);
        assert!(res.blocking_reasons.iter().any(|r| {
            r.kind == "inconclusive_promotion_decision_required" && r.message.contains("expired")
        }));
    }

    #[test]
    fn inconclusive_previous_throughput_at_or_above_95_passes_without_owner_decision() {
        let input = make_paired_previous_input(
            PrimaryMetric::ThroughputVerifiedPerSec,
            &[
                0.96, 0.97, 0.99, 1.01, 1.03, 1.04, 1.05, 1.06, 1.07, 1.08, 1.09, 1.10,
            ],
        );
        let res = evaluate_fixture_input(&input, ReleaseGateMode::Release);
        assert_eq!(res.standings[0].verdict, StandingVerdict::Inconclusive);
        assert!(res.standings[0].ci95_log_low.expect("ci95") >= 0.95_f64.ln());
        assert_eq!(res.decision, ReleaseGateDecisionKind::Pass);
    }

    #[test]
    fn inconclusive_previous_cost_above_105_blocks_without_owner_decision() {
        let input = make_paired_previous_input(
            PrimaryMetric::ComputeDensityUsdPer1k,
            &[
                1.12, 1.10, 1.08, 1.06, 1.04, 1.03, 1.01, 1.00, 0.99, 0.98, 0.97, 0.96,
            ],
        );
        let blocked = evaluate_fixture_input(&input, ReleaseGateMode::Release);
        assert_eq!(blocked.standings[0].verdict, StandingVerdict::Inconclusive);
        assert!(blocked.standings[0].ci95_log_low.expect("ci95") < -(1.05_f64.ln()));
        assert_eq!(blocked.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            blocked
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "inconclusive_promotion_decision_required")
        );
    }

    #[test]
    fn inconclusive_previous_cost_at_or_below_105_passes_without_owner_decision() {
        let input = make_paired_previous_input(
            PrimaryMetric::ComputeDensityUsdPer1k,
            &[
                1.04, 1.03, 1.01, 0.99, 0.97, 0.96, 0.95, 0.94, 0.93, 0.92, 0.91, 0.90,
            ],
        );
        let res = evaluate_fixture_input(&input, ReleaseGateMode::Release);
        assert_eq!(res.standings[0].verdict, StandingVerdict::Inconclusive);
        assert!(res.standings[0].ci95_log_low.expect("ci95") >= -(1.05_f64.ln()));
        assert_eq!(res.decision, ReleaseGateDecisionKind::Pass);
    }

    #[test]
    fn first_baseline_without_previous_trials_establishes_baseline() {
        let mut input = make_paired_previous_input(
            PrimaryMetric::ThroughputVerifiedPerSec,
            &[
                0.88, 0.90, 0.92, 0.94, 0.96, 0.97, 0.99, 1.00, 1.01, 1.02, 1.03, 1.04,
            ],
        );
        input.previous_release_trials.clear();
        input.claims_manifest = None;

        let res = evaluate_fixture_input(&input, ReleaseGateMode::Release);
        assert_eq!(res.decision, ReleaseGateDecisionKind::Pass);
        assert_eq!(res.standings, Vec::new());
        assert!(res.baseline_established.is_some());
    }

    #[test]
    fn uncalibrated_config_reports_calibration_blocker_separately_from_inconclusive_review() {
        let mut input = make_paired_previous_input(
            PrimaryMetric::ThroughputVerifiedPerSec,
            &[
                0.88, 0.90, 0.92, 0.94, 0.96, 0.97, 0.99, 1.00, 1.01, 1.02, 1.03, 1.04,
            ],
        );
        input.calibration = Some(load_builtin_calibration());

        let res = evaluate_fixture_input(&input, ReleaseGateMode::Release);
        assert_eq!(res.decision, ReleaseGateDecisionKind::InsufficientData);
        assert!(
            res.blocking_reasons
                .iter()
                .any(|r| r.kind == "uncalibrated_config")
        );
        assert!(
            !res.blocking_reasons
                .iter()
                .any(|r| r.kind == "inconclusive_promotion_decision_required")
        );
    }

    fn foxhound_vs_spider_gate_input(mut trials: Vec<Layer3TrialRecord>) -> ReleaseGateInput {
        let mut extra = Vec::new();
        for rec in &mut trials {
            if rec.key.arm == "foxhound" {
                rec.key.allocator = Some("mimalloc".to_owned());
                let mut fox_base = rec.clone();
                fox_base.key.compile_axis = CompileAxis::Base;
                fox_base.key.attempt_id = format!("{}-base", fox_base.key.attempt_id);
                if let Some(p) = fox_base.provenance.as_mut() {
                    p.binary_sha256 = Some("sha256:foxhound-base".to_owned());
                    p.binary_path = Some("/opt/goodfetch/bin/foxhound-base".to_owned());
                }
                extra.push(fox_base);
            } else if rec.key.arm == "spider" {
                rec.key.allocator = Some("jemalloc".to_owned());
                if let Some(p) = rec.provenance.as_mut() {
                    p.binary_sha256 = Some("sha256:spider-peak-jemalloc".to_owned());
                }
                let mut sp_sys = rec.clone();
                sp_sys.key.compile_axis = CompileAxis::Base;
                sp_sys.key.allocator = Some("system".to_owned());
                sp_sys.key.attempt_id = format!("{}-sys", sp_sys.key.attempt_id);
                if let Some(p) = sp_sys.provenance.as_mut() {
                    p.binary_sha256 = Some("sha256:spider-base-system".to_owned());
                }
                let mut sp_mi = rec.clone();
                sp_mi.key.allocator = Some("mimalloc".to_owned());
                sp_mi.key.attempt_id = format!("{}-mi", sp_mi.key.attempt_id);
                if let Some(p) = sp_mi.provenance.as_mut() {
                    p.binary_sha256 = Some("sha256:spider-peak-mimalloc".to_owned());
                }
                extra.push(sp_sys);
                extra.push(sp_mi);
            }
        }
        trials.extend(extra);
        let planned_blocks: Vec<_> = trials
            .iter()
            .filter(|t| t.key.arm == "foxhound")
            .map(Layer3TrialRecord::planned_block_join_key)
            .collect();
        let mk_claim = |id: &str, axis: CompileAxis, rival_allocator: &str| PreRegisteredClaim {
            id: Some(id.to_owned()),
            candidate_arm: "foxhound".to_owned(),
            rival_arm: "spider".to_owned(),
            family: "raw".to_owned(),
            compile_axis: axis,
            guarantee_axis: GuaranteeAxis::Matched,
            concurrency: 16,
            primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
            workload_size: None,
            workload_digest: Some("workload-raw-c16".to_owned()),
            lifecycle: Some(LifecycleKind::Warm),
            host_hard_hash: Some("ccx53-quiet".to_owned()),
            settings_profile: None,
            candidate_allocator: Some("mimalloc".to_owned()),
            rival_allocator: Some(rival_allocator.to_owned()),
            candidate_build: None,
            rival_build: None,
        };
        crate::common::plan_gate_fixture(ReleaseGateInput {
            candidate_version: "0.2.0".to_owned(),
            required_products: vec!["foxhound".to_owned()],
            required_families: BTreeMap::from([("foxhound".to_owned(), vec!["raw".to_owned()])]),
            candidate_trials: trials,
            candidate_trials_path: None,
            previous_release_trials: Vec::new(),
            previous_release_trials_path: None,
            claims: vec!["foxhound-vs-spider-raw".to_owned()],
            claims_manifest: Some(ClaimsManifest {
                claims: vec![
                    mk_claim("foxhound-vs-spider-raw-base", CompileAxis::Base, "system"),
                    mk_claim(
                        "foxhound-vs-spider-raw-peak-je",
                        CompileAxis::Peak,
                        "jemalloc",
                    ),
                    mk_claim(
                        "foxhound-vs-spider-raw-peak-mi",
                        CompileAxis::Peak,
                        "mimalloc",
                    ),
                ],
                planned_blocks,
            }),
            claims_manifest_path: None,
            rate_card: ComputeRateCard::default_public(),
            rope_delta: 0.05,
            declared_views_valid: Some(true),
            calibration: Some(calibrated_config(12)),
            calibration_path: None,
            regression_waivers: Vec::new(),
            inconclusive_promotion_decisions: Vec::new(),
            evaluated_on: Some("2026-12-13".to_owned()),
        })
    }

    fn collie_vs_playwright_action_trials(
        include_invalid_observation: bool,
    ) -> Vec<Layer3TrialRecord> {
        let fixtures = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/action_witness");
        let collie_pos = evaluate_action_witness_file(&fixtures.join("positive_guard_on.json"))
            .expect("positive fixture");
        let mut rival_mixed = evaluate_action_witness_file(
            &fixtures.join("negative_mixed_outcomes_and_invalid_observation.json"),
        )
        .expect("mixed fixture");
        if !include_invalid_observation {
            rival_mixed.totals.invalid_observation = 0;
            rival_mixed.totals.planned_tasks = rival_mixed.totals.accounted_tasks();
            rival_mixed
                .task_outcomes
                .retain(|o| o.kind != ActionTaskOutcomeKind::InvalidObservation);
        }

        let mut trials = Vec::new();
        for block in 0..12_u32 {
            let mut c = TrialBuilder::new("collie", "collie", "collie", block)
                .concurrency(1)
                .window_and_wall_ms(300.0, 300.0)
                .verified(5)
                .build();
            c.action_witness = Some(collie_pos.clone());

            let mut pw = TrialBuilder::new("collie", "playwright", "playwright", block)
                .concurrency(1)
                .window_and_wall_ms(250.0, 250.0)
                .verified(2)
                .build();
            pw.false_success_count = rival_mixed.totals.reported_success_contradicted_by_site;
            pw.action_witness = Some(rival_mixed.clone());
            trials.push(c);
            trials.push(pw);
        }
        trials
    }

    fn collie_action_gate_input(trials: Vec<Layer3TrialRecord>) -> ReleaseGateInput {
        ReleaseGateInput {
            candidate_version: "0.2.0".to_owned(),
            required_products: vec!["collie".to_owned()],
            required_families: BTreeMap::from([("collie".to_owned(), vec!["collie".to_owned()])]),
            candidate_trials: trials,
            candidate_trials_path: None,
            previous_release_trials: Vec::new(),
            previous_release_trials_path: None,
            claims: vec!["collie-actions".to_owned()],
            claims_manifest: None,
            claims_manifest_path: None,
            rate_card: ComputeRateCard::default_public(),
            rope_delta: 0.05,
            declared_views_valid: Some(true),
            calibration: Some(calibrated_config(12)),
            calibration_path: None,
            regression_waivers: Vec::new(),
            inconclusive_promotion_decisions: Vec::new(),
            evaluated_on: Some("2026-12-13".to_owned()),
        }
    }

    #[test]
    fn rival_only_trial_failure_removes_ranking_eligibility_without_vetoing_goodfetch() {
        let mut trials = Vec::new();
        for block in 0..12_u32 {
            trials.push(
                TrialBuilder::new("raw", "foxhound", "foxhound", block)
                    .window_and_wall_ms(200.0, 200.0)
                    .verified(100)
                    .build(),
            );
            let mut spider = TrialBuilder::new("raw", "spider", "spider", block)
                .window_and_wall_ms(120.0, 120.0)
                .verified(0)
                .same_work_ok(false)
                .build();
            spider.oracle_ok = false;
            spider.false_success_count = 3;
            spider.failed_reason = Some("rival crashed before delivery".to_owned());
            trials.push(spider);
        }

        let res = evaluate_fixture_input(
            &foxhound_vs_spider_gate_input(trials),
            ReleaseGateMode::Release,
        );
        assert_eq!(
            res.decision,
            ReleaseGateDecisionKind::Pass,
            "rival-only failure must not veto Goodfetch: {:?}",
            res.blocking_reasons
        );
        assert_eq!(res.blocking_reasons, Vec::new());
        assert_ne!(res.rival_failures, Vec::new());
        assert!(
            res.rival_failures
                .iter()
                .all(|f| f.competitor == "spider" && !f.eligible_for_ranking)
        );
        assert_eq!(
            res.standings[0].rival_feasibility,
            FeasibilityStatus::BelowFloor
        );
        assert_ne!(res.standings[0].verdict, StandingVerdict::Behind);
    }

    #[test]
    fn rival_only_action_failure_does_not_veto_goodfetch() {
        let input = collie_action_gate_input(collie_vs_playwright_action_trials(false));
        let res = evaluate_fixture_input(&input, ReleaseGateMode::PatchCorrectnessOnly);
        assert_eq!(
            res.decision,
            ReleaseGateDecisionKind::Pass,
            "rival-only action failure must not veto Goodfetch: {:?}",
            res.blocking_reasons
        );
        assert!(
            res.rival_failures
                .iter()
                .any(|f| f.competitor == "playwright" && !f.eligible_for_ranking)
        );
    }

    #[test]
    fn invalid_action_witness_observation_blocks_release_gate() {
        let input = collie_action_gate_input(collie_vs_playwright_action_trials(true));
        let res = evaluate_fixture_input(&input, ReleaseGateMode::PatchCorrectnessOnly);
        assert_eq!(res.decision, ReleaseGateDecisionKind::InsufficientData);
        assert!(
            res.blocking_reasons
                .iter()
                .any(|r| r.kind == "action_invalid_observation")
        );
    }

    fn spider_timing_input(blocks: u32, lifecycle: LifecycleKind) -> ReleaseGateInput {
        let mut trials = Vec::new();
        for block in 0..blocks {
            trials.push(
                TrialBuilder::new("raw", "foxhound", "foxhound", block)
                    .window_and_wall_ms(250.0, 250.0)
                    .verified(100)
                    .build(),
            );
            trials.push(
                TrialBuilder::new("raw", "spider", "spider", block)
                    .window_and_wall_ms(100.0, 100.0)
                    .verified(100)
                    .build(),
            );
        }
        for row in &mut trials {
            row.lifecycle = lifecycle;
        }
        foxhound_vs_spider_gate_input(trials)
    }

    /// Covers: story:2-22
    #[test]
    fn rival_timing_miss_surfaces_behind_competitors_without_vetoing_release() {
        let res = evaluate_fixture_input(
            &spider_timing_input(12, LifecycleKind::Warm),
            ReleaseGateMode::Release,
        );
        assert_eq!(res.decision, ReleaseGateDecisionKind::Pass);
        let baseline = res.baseline_established.as_ref().unwrap();
        assert_eq!(baseline.products, ["foxhound"]);
        assert_eq!(baseline.families, ["raw"]);
        assert_eq!(baseline.verified_cells, 2);
        assert_eq!(baseline.total_active_trials, 24);
        assert_eq!(
            res.standings
                .iter()
                .filter(|s| s.rival_arm == "spider")
                .count(),
            3
        );
        assert_eq!(res.behind_competitors.len(), 2);
        let rows = serde_json::to_value(&res.behind_competitors).unwrap();
        let base = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["claim_id"] == "foxhound-vs-spider-raw-base")
            .unwrap();
        assert_eq!(base["cell"]["compile_axis"], "base");
        assert_eq!(base["cell"]["allocator"], "system");
        let peak = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["claim_id"] == "foxhound-vs-spider-raw-peak-je")
            .unwrap();
        assert_eq!(peak["cell"]["compile_axis"], "peak");
        assert_eq!(peak["cell"]["allocator"], "jemalloc");
        assert_eq!(peak["cell"]["network_profile"], "none");
        assert_eq!(peak["cell"]["concurrency"], 16);
        assert_eq!(peak["cell"]["workload_size"], 100);
        assert_eq!(peak["cell"]["lifecycle"], "warm");
        assert_eq!(peak["cell"]["guarantee_axis"], "matched");
        assert_ne!(base["gap"], peak["gap"]);
        assert!(
            res.behind_competitors
                .iter()
                .all(|b| b.competitor == "spider")
        );
    }

    /// Covers: story:2-20, story:2-22
    #[test]
    fn release_cannot_cover_collie_with_foxhound_evidence() {
        let mut input = spider_timing_input(12, LifecycleKind::Warm);
        input.required_products = vec!["collie".to_owned()];
        input.required_families = [("collie".to_owned(), vec!["raw".to_owned()])]
            .into_iter()
            .collect();
        for row in &mut input.candidate_trials {
            if row.key.arm == "foxhound" {
                row.product = "collie".to_owned();
            }
        }

        let result = evaluate_fixture_input(&input, ReleaseGateMode::Release);
        assert_eq!(result.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            result
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "invalid_trial_history")
        );
        assert!(result.baseline_established.is_none());
        assert_eq!(result.standings, []);
    }

    /// Covers: story:2-22
    #[test]
    fn release_cannot_hide_a_loss_by_listing_the_rival_as_a_required_product() {
        let mut input = spider_timing_input(12, LifecycleKind::Warm);
        input.required_products.push("spider".to_owned());
        input
            .required_families
            .insert("spider".to_owned(), vec!["raw".to_owned()]);

        let result = evaluate_fixture_input(&input, ReleaseGateMode::Release);

        assert_eq!(result.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            result
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "invalid_required_product")
        );
        assert!(result.baseline_established.is_none());
    }

    fn miss_delivery(row: &mut Layer3TrialRecord) {
        row.timed_out = true;
        row.failed_reason = Some("deadline before delivery".to_owned());
        row.verified_results = 0;
        row.same_work_ok = false;
        row.oracle_ok = false;
        row.window_ms = 30_000.0;
        row.wall_ms = 30_000.0;
        row.usage.wall_seconds = 30.0;
        let proof = row.provenance.as_mut().unwrap();
        proof.document_cache_state = None;
        let work = proof.workload.as_mut().unwrap();
        work.adapter_reported_success = None;
        work.adapter_reported_browser_launch = None;
        work.http_client = None;
        work.traffic = Some(goodfetch_bench::types::SiteTraffic {
            peak_inflight: Some(0),
            ..Default::default()
        });
    }

    /// Covers: story:2-20, story:2-22
    #[test]
    fn unanswered_http_attempts_still_require_the_assigned_executable_cache() {
        use goodfetch_bench::types::{PageCacheMode, ProvenanceViolationKind};
        use goodfetch_bench::views::audit_trials_provenance;

        let mut input = spider_timing_input(12, LifecycleKind::Cold);
        let row = input
            .candidate_trials
            .iter_mut()
            .find(|row| row.key.arm == "foxhound")
            .unwrap();
        miss_delivery(row);
        row.provenance.as_mut().unwrap().requested_executable_cache = Some(PageCacheMode::Warm);

        let audit = audit_trials_provenance(
            &input.candidate_trials,
            goodfetch_bench::types::ExecutionClass::StrictExclusive,
        );
        assert!(!audit.claim_eligible);
        assert!(
            audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::MixedCacheStates)
        );
    }

    /// Covers: story:2-20, story:2-22
    #[rstest]
    #[case::candidate("foxhound", "mimalloc", 19, 20, 34.75)]
    #[case::rival("spider", "jemalloc", 20, 19, 31.9)]
    fn a_witnessed_cold_http_timeout_counts_the_entire_attempt_at_the_completion_floor(
        #[case] arm: &str,
        #[case] allocator: &str,
        #[case] candidate: usize,
        #[case] rival: usize,
        #[case] seconds: f64,
    ) {
        let mut input = spider_timing_input(20, LifecycleKind::Cold);
        let row = input
            .candidate_trials
            .iter_mut()
            .find(|row| {
                row.key.compile_axis == CompileAxis::Peak
                    && row.key.arm == arm
                    && row.key.allocator.as_deref() == Some(allocator)
            })
            .unwrap();
        miss_delivery(row);

        let result = evaluate_fixture_input(&input, ReleaseGateMode::Release);

        assert_eq!(
            result.decision,
            ReleaseGateDecisionKind::Pass,
            "{:?}",
            result.blocking_reasons
        );
        assert!(result.rival_failures.iter().all(|failure| {
            failure.kind == "rival_delivery_failure" && failure.eligible_for_ranking
        }));
        let standing = result
            .standings
            .iter()
            .find(|s| s.claim_id.as_deref() == Some("foxhound-vs-spider-raw-peak-je"))
            .unwrap();
        assert!(standing.publishable);
        assert_eq!(standing.blocks_total, 20);
        assert_eq!(
            (standing.candidate_blocks_ok, standing.rival_blocks_ok),
            (candidate, rival)
        );
        let view = result
            .views
            .iter()
            .find(|v| {
                v.compile_axis == CompileAxis::Peak
                    && v.arm == arm
                    && v.allocator.as_deref() == Some(allocator)
            })
            .unwrap();
        assert_eq!(view.lifecycle, LifecycleKind::Cold);
        assert_eq!(view.feasibility, FeasibilityStatus::MeetsFloor);
        assert_eq!(view.view1_raw.verified_results, 1_900);
        assert_eq!(view.view1_raw.false_success_count, 0);
        assert!((view.view1_raw.true_window_seconds - seconds).abs() < 1e-10);
        let cost = &view.view2_per_verified;
        assert!((cost.cpu_seconds_per_verified.unwrap() - 10.0 / 1_900.0).abs() < 1e-10);
        assert!((cost.ram_gb_seconds_per_verified.unwrap() - 1.28 / 1_900.0).abs() < 1e-10);
    }

    /// Covers: story:2-20, story:2-22
    #[rstest::rstest]
    #[case::at_floor(1, true)]
    #[case::below_floor(2, false)]
    fn ordinary_rival_timeouts_follow_the_completion_floor_per_allocator(
        #[case] failed: u32,
        #[case] remains_eligible: bool,
    ) {
        let mut input = spider_timing_input(20, LifecycleKind::Cold);
        for row in input.candidate_trials.iter_mut().filter(|row| {
            row.key.arm == "spider"
                && row.key.allocator.as_deref() == Some("jemalloc")
                && row.key.block < failed
        }) {
            miss_delivery(row);
        }
        let result = evaluate_fixture_input(&input, ReleaseGateMode::Release);

        assert_eq!(
            result.decision,
            ReleaseGateDecisionKind::Pass,
            "{:?}",
            result.blocking_reasons
        );
        assert_eq!(result.rival_failures.len(), 1);
        let failure = &result.rival_failures[0];
        assert_eq!(failure.eligible_for_ranking, remains_eligible);
        assert_eq!(failure.kind, "rival_delivery_failure");
        assert_eq!(
            serde_json::to_value(failure).unwrap()["cell"]["allocator"],
            "jemalloc"
        );
    }

    /// Covers: story:2-20, story:2-22
    #[test]
    fn a_primary_loss_below_the_frontier_floor_stays_visible_on_equal_delivery() {
        let mut input = spider_timing_input(20, LifecycleKind::Cold);
        for row in input.candidate_trials.iter_mut().filter(|row| {
            row.key.compile_axis == CompileAxis::Peak
                && (row.key.arm == "foxhound" || row.key.allocator.as_deref() == Some("jemalloc"))
                && row.key.block < 2
        }) {
            miss_delivery(row);
        }
        let result = evaluate_fixture_input(&input, ReleaseGateMode::Release);

        assert_eq!(result.decision, ReleaseGateDecisionKind::Pass);
        assert_eq!(result.rival_failures.len(), 1);
        assert!(!result.rival_failures[0].eligible_for_ranking);
        let primary = "foxhound-vs-spider-raw-peak-je";
        assert!(result.standings.iter().any(|st| {
            st.claim_id.as_deref() == Some(primary)
                && st.publishable
                && st.verdict == StandingVerdict::Behind
        }));
        assert!(
            result
                .behind_competitors
                .iter()
                .any(|loss| loss.claim_id == primary)
        );
    }

    /// Covers: story:2-20, story:2-22
    #[test]
    fn rival_oracle_failures_are_scoped_to_the_failing_allocator() {
        let mut input = spider_timing_input(20, LifecycleKind::Warm);
        let row = input
            .candidate_trials
            .iter_mut()
            .find(|row| row.key.arm == "spider" && row.key.allocator.as_deref() == Some("mimalloc"))
            .unwrap();
        row.oracle_ok = false;
        row.verified_results = 0;
        row.failed_reason = Some("independent oracle mismatch".to_owned());

        let result = evaluate_fixture_input(&input, ReleaseGateMode::Release);

        assert_eq!(
            result.decision,
            ReleaseGateDecisionKind::Pass,
            "{:?}",
            result.blocking_reasons
        );
        assert_eq!(result.rival_failures.len(), 1);
        let failure = &result.rival_failures[0];
        assert!(!failure.eligible_for_ranking);
        assert_eq!(failure.kind, "rival_trial_failure");
        assert_eq!(
            serde_json::to_value(failure).unwrap()["cell"]["allocator"],
            "mimalloc"
        );
        assert_eq!(result.behind_competitors.len(), 2);
    }

    #[test]
    fn inconclusive_promotion_decision_cannot_waive_proven_previous_regression() {
        let mut regressed =
            make_paired_previous_input(PrimaryMetric::ThroughputVerifiedPerSec, &[0.80; 12]);
        regressed
            .inconclusive_promotion_decisions
            .push(owner_promotion_decision("2026-12-20"));

        let res = evaluate_fixture_input(&regressed, ReleaseGateMode::Release);
        assert_eq!(res.standings[0].verdict, StandingVerdict::Behind);
        assert_eq!(res.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            res.blocking_reasons
                .iter()
                .any(|r| r.kind == "performance_regression")
        );
    }

    // --- Shared offline 5-workload reconciliation fixture ---

    struct OfflineFixture {
        trials: Vec<Layer3TrialRecord>,
        manifest: ClaimsManifest,
        git: FakeGitInspector,
    }

    fn fixture_trial(
        family: &str,
        arm: &str,
        ver: &str,
        block: u32,
        window_ms: f64,
        cpu_s: f64,
        pss_bytes: u64,
    ) -> Layer3TrialRecord {
        TrialBuilder::new(family, arm, arm, block)
            .campaign("offline-reconcile")
            .commit(VERSION_COMMIT)
            .product_version(ver)
            .host_id(&sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive).host_hard_hash)
            .window_and_wall_ms(window_ms, window_ms)
            .verified(100)
            .cpu_seconds(cpu_s)
            .ram_gb_seconds(0.05 * (window_ms / 1_000.0))
            .sum_pss_bytes(pss_bytes)
            .build()
    }

    fn offline_claim(
        id: &str,
        cand: &str,
        rival: &str,
        family: &str,
        metric: PrimaryMetric,
    ) -> PreRegisteredClaim {
        PreRegisteredClaim {
            id: Some(id.to_owned()),
            candidate_arm: cand.to_owned(),
            rival_arm: rival.to_owned(),
            family: family.to_owned(),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            concurrency: 16,
            primary_metric: metric,
            workload_size: None,
            workload_digest: Some(format!("workload-{family}-c16")),
            lifecycle: Some(LifecycleKind::Warm),
            host_hard_hash: Some(
                sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive).host_hard_hash,
            ),
            settings_profile: None,
            candidate_allocator: None,
            rival_allocator: None,
            candidate_build: None,
            rival_build: None,
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "offline fixture builder constructs finite-delivery, fixed-pace, and #4790 3-allocator scale trials"
    )]
    fn push_offline_http_and_scale_block(
        b: u32,
        trials: &mut Vec<Layer3TrialRecord>,
        planned_blocks: &mut Vec<goodfetch_bench::trial_schema::PlannedBlockJoinKey>,
    ) {
        let jitter = f64::from(b % 3) * 0.5;
        let mut fd_fox = fixture_trial(
            "raw",
            "foxhound",
            "0.2.0",
            b,
            100.0 + jitter,
            0.5,
            40_000_000,
        );
        fd_fox.delivery_timing = Some(DeliveryTiming {
            first_result_ms: Some(10.0),
            last_consumed_ms: Some(92.0 + jitter),
            close_completed_ms: 100.0 + jitter,
            steady_rate_per_sec: Some(1200.0),
        });
        let mut fd_crw = fixture_trial(
            "raw",
            "crawlee-js",
            "3.18.2",
            b,
            160.0 + jitter,
            0.9,
            55_000_000,
        );
        fd_crw.delivery_timing = Some(DeliveryTiming {
            first_result_ms: Some(15.0),
            last_consumed_ms: Some(148.0 + jitter),
            close_completed_ms: 160.0 + jitter,
            steady_rate_per_sec: Some(740.0),
        });
        planned_blocks.push(fd_fox.planned_block_join_key());
        trials.extend([fd_fox, fd_crw]);

        let pace_fox = fixture_trial(
            "polite",
            "foxhound",
            "0.2.0",
            b,
            1_000.0,
            0.40 + jitter * 0.01,
            42_000_000,
        );
        let pace_crw = fixture_trial(
            "polite",
            "crawlee-js",
            "3.18.2",
            b,
            1_000.0,
            0.90 + jitter * 0.01,
            60_000_000,
        );
        planned_blocks.push(pace_fox.planned_block_join_key());
        trials.extend([pace_fox, pace_crw]);

        let mut sc_fox_base = fixture_trial(
            "realistic",
            "foxhound",
            "0.2.0",
            b,
            210.0 + jitter,
            1.0,
            50_000_000 + u64::from(b) * 100_000,
        );
        sc_fox_base.key.compile_axis = CompileAxis::Base;
        sc_fox_base.key.allocator = Some("mimalloc".to_owned());
        sc_fox_base.key.attempt_id = format!("{}-base", sc_fox_base.key.attempt_id);
        sc_fox_base.provenance = Some(valid_trial_provenance("foxhound", CompileAxis::Base));
        let mut sc_spi_sys = fixture_trial(
            "realistic",
            "spider",
            "2.53.9",
            b,
            210.0 + jitter,
            1.2,
            98_000_000 + u64::from(b) * 100_000,
        );
        sc_spi_sys.key.compile_axis = CompileAxis::Base;
        sc_spi_sys.key.allocator = Some("system".to_owned());
        sc_spi_sys.key.attempt_id = format!("{}-sys", sc_spi_sys.key.attempt_id);
        sc_spi_sys.provenance = Some(valid_trial_provenance("spider", CompileAxis::Base));
        if let Some(p) = sc_spi_sys.provenance.as_mut() {
            p.binary_sha256 = Some("sha256:spider-scale-base-system".to_owned());
        }
        planned_blocks.push(sc_fox_base.planned_block_join_key());
        trials.extend([sc_fox_base, sc_spi_sys]);

        let mut sc_fox = fixture_trial(
            "realistic",
            "foxhound",
            "0.2.0",
            b,
            200.0 + jitter,
            1.0,
            48_000_000 + u64::from(b) * 100_000,
        );
        sc_fox.key.allocator = Some("mimalloc".to_owned());
        let mut sc_spi_je = fixture_trial(
            "realistic",
            "spider",
            "2.53.9",
            b,
            200.0 + jitter,
            1.2,
            96_000_000 + u64::from(b) * 100_000,
        );
        sc_spi_je.key.allocator = Some("jemalloc".to_owned());
        sc_spi_je.key.attempt_id = format!("{}-je", sc_spi_je.key.attempt_id);
        if let Some(p) = sc_spi_je.provenance.as_mut() {
            p.binary_sha256 = Some("sha256:spider-scale-peak-jemalloc".to_owned());
        }
        let mut sc_spi_mi = fixture_trial(
            "realistic",
            "spider",
            "2.53.9",
            b,
            200.0 + jitter,
            1.2,
            94_000_000 + u64::from(b) * 100_000,
        );
        sc_spi_mi.key.allocator = Some("mimalloc".to_owned());
        sc_spi_mi.key.attempt_id = format!("{}-mi", sc_spi_mi.key.attempt_id);
        if let Some(p) = sc_spi_mi.provenance.as_mut() {
            p.binary_sha256 = Some("sha256:spider-scale-peak-mimalloc".to_owned());
        }
        planned_blocks.push(sc_fox.planned_block_join_key());
        trials.extend([sc_fox, sc_spi_je, sc_spi_mi]);
    }

    fn push_offline_rendered_and_recovery_block(
        b: u32,
        trials: &mut Vec<Layer3TrialRecord>,
        planned_blocks: &mut Vec<goodfetch_bench::trial_schema::PlannedBlockJoinKey>,
    ) {
        let jitter = f64::from(b % 3) * 0.5;
        let rn_fox = fixture_trial(
            "rendered",
            "foxhound",
            "0.2.0",
            b,
            220.0 + jitter,
            1.1,
            140_000_000,
        );
        let rn_pw = fixture_trial(
            "rendered",
            "playwright",
            "1.64.1",
            b,
            340.0 + jitter,
            1.8,
            220_000_000,
        );
        planned_blocks.push(rn_fox.planned_block_join_key());
        trials.extend([rn_fox, rn_pw]);

        // Keep the five Foxhound workloads and test Collie's shared single
        // navigation boundary with a separate cold Playwright pair.
        let collie = fixture_trial(
            "browser",
            "collie",
            "0.2.0",
            b,
            180.0 + jitter,
            0.9,
            130_000_000,
        );
        let playwright = fixture_trial(
            "browser",
            "playwright",
            "1.64.1",
            b,
            250.0 + jitter,
            1.1,
            200_000_000,
        );
        planned_blocks.push(collie.planned_block_join_key());
        trials.extend([collie, playwright]);

        let mut rec_fox = fixture_trial(
            "handled",
            "foxhound",
            "0.2.0",
            b,
            150.0 + jitter,
            0.8,
            52_000_000,
        );
        let mut rec_crw = fixture_trial(
            "handled",
            "crawlee-js",
            "3.18.2",
            b,
            150.0 + jitter,
            0.8,
            52_000_000,
        );
        let mut p_fox = valid_trial_provenance("foxhound", CompileAxis::Peak);
        p_fox.recovery_capability = Some(RecoveryCapability::Supported {
            mode: "checkpoint-resume".to_owned(),
        });
        let mut p_crw = valid_trial_provenance("crawlee-js", CompileAxis::Peak);
        p_crw.recovery_capability = Some(RecoveryCapability::Supported {
            mode: "checkpoint-resume".to_owned(),
        });
        rec_fox.provenance = Some(p_fox);
        rec_crw.provenance = Some(p_crw);
        planned_blocks.push(rec_fox.planned_block_join_key());
        trials.extend([rec_fox, rec_crw]);
    }

    fn build_offline_five_workload_fixture() -> OfflineFixture {
        offline_fixture_with_blocks(12)
    }

    fn offline_fixture_with_blocks(blocks: u32) -> OfflineFixture {
        let mut trials = Vec::new();
        let mut planned_blocks = Vec::new();
        for b in 0..blocks {
            push_offline_http_and_scale_block(b, &mut trials, &mut planned_blocks);
            push_offline_rendered_and_recovery_block(b, &mut trials, &mut planned_blocks);
        }

        let mut manifest = ClaimsManifest {
            claims: vec![
                offline_claim(
                    "fd",
                    "foxhound",
                    "crawlee-js",
                    "raw",
                    PrimaryMetric::ThroughputVerifiedPerSec,
                ),
                offline_claim(
                    "fp",
                    "foxhound",
                    "crawlee-js",
                    "polite",
                    PrimaryMetric::ComputeDensityUsdPer1k,
                ),
                {
                    let mut c = offline_claim(
                        "sc-base-sys",
                        "foxhound",
                        "spider",
                        "realistic",
                        PrimaryMetric::PeakMemoryBytes,
                    );
                    c.compile_axis = CompileAxis::Base;
                    c.candidate_allocator = Some("mimalloc".to_owned());
                    c.rival_allocator = Some("system".to_owned());
                    c
                },
                {
                    let mut c = offline_claim(
                        "sc-peak-je",
                        "foxhound",
                        "spider",
                        "realistic",
                        PrimaryMetric::PeakMemoryBytes,
                    );
                    c.candidate_allocator = Some("mimalloc".to_owned());
                    c.rival_allocator = Some("jemalloc".to_owned());
                    c
                },
                {
                    let mut c = offline_claim(
                        "sc-peak-mi",
                        "foxhound",
                        "spider",
                        "realistic",
                        PrimaryMetric::PeakMemoryBytes,
                    );
                    c.candidate_allocator = Some("mimalloc".to_owned());
                    c.rival_allocator = Some("mimalloc".to_owned());
                    c
                },
                offline_claim(
                    "rn",
                    "foxhound",
                    "playwright",
                    "rendered",
                    PrimaryMetric::ThroughputVerifiedPerSec,
                ),
                offline_claim(
                    "browser",
                    "collie",
                    "playwright",
                    "browser",
                    PrimaryMetric::ThroughputVerifiedPerSec,
                ),
                offline_claim(
                    "rc",
                    "foxhound",
                    "crawlee-js",
                    "handled",
                    PrimaryMetric::ThroughputVerifiedPerSec,
                ),
            ],
            planned_blocks,
        };
        crate::common::plan_fixture_workloads(&mut trials, &mut manifest);
        let git = FakeGitInspector::standard()
            .with_competitor(
                VERSION_COMMIT,
                "crawlee-js",
                &crate::common::crawlee_manifest("3.18.2"),
                "pnpm-lock.yaml",
                "'crawlee@3.18.2':\n  version: 3.18.2\n",
            )
            .with_competitor(
                VERSION_COMMIT,
                "spider",
                &spider_manifest("2.53.9"),
                "Cargo.lock",
                "[[package]]\nname = \"spider\"\nversion = \"2.53.9\"\n",
            )
            .with_competitor(
                VERSION_COMMIT,
                "playwright",
                &playwright_manifest("1.64.1"),
                "pnpm-lock.yaml",
                "'playwright@1.64.1':\n  version: 1.64.1\n",
            );

        OfflineFixture {
            trials,
            manifest,
            git,
        }
    }

    fn write_offline_bundle(
        run_dir: &Path,
        repo_root: &Path,
        git: &FakeGitInspector,
        trials: &[Layer3TrialRecord],
        manifest: &ClaimsManifest,
        cal: &CalibrationConfig,
    ) {
        std::fs::create_dir_all(run_dir).expect("mkdir run");
        std::fs::create_dir_all(repo_root).expect("mkdir repo");
        write_review_windows(
            repo_root,
            git,
            VERSION_COMMIT,
            &["spider", "playwright", "crawlee-js"],
            "2026-11-01",
        );

        let rate_card = ComputeRateCard::default_public();
        let report = CompetitiveReport {
            schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
            campaign: "offline-reconcile".to_owned(),
            commit: VERSION_COMMIT.to_owned(),
            execution_class: ExecutionClass::StrictExclusive,
            publishable: true,
            host: sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
            axes: vec![(CompileAxis::Peak, GuaranteeAxis::Matched)],
            rate_card: rate_card.clone(),
            views: build_views(trials, &rate_card).expect("views"),
            standings: Vec::new(),
            claims_manifest: Some(manifest.clone()),
            unsupported_rivals: Vec::new(),
            defaults_settlement: None,
            marginal_callgrind: Vec::new(),
            targets_summary: TargetsSummary::default(),
            collie_scenario: None,
            site_ledger: None,
            total_trial_records: trials.len(),
            warmup_iterations_configured: 1,
            warmup_iterations_discarded: crate::common::fixture_warmups(trials),
        };
        std::fs::write(
            run_dir.join("report.json"),
            serde_json::to_string_pretty(&report).expect("report json"),
        )
        .expect("write report.json");
        std::fs::write(
            run_dir.join("trials.ndjson"),
            serialize_ndjson(trials).expect("ndjson"),
        )
        .expect("write trials.ndjson");
        std::fs::write(
            run_dir.join("trials.claims.json"),
            serde_json::to_string_pretty(manifest).expect("manifest json"),
        )
        .expect("write trials.claims.json");
        git.selection(VERSION_COMMIT, trials).write(run_dir);
        save_calibration_to_path(&run_dir.join("calibration.toml"), cal).expect("write cal");

        let gate_input = ReleaseGateInput {
            candidate_version: "0.2.0".to_owned(),
            required_products: vec!["foxhound".to_owned(), "collie".to_owned()],
            required_families: BTreeMap::from([
                (
                    "foxhound".to_owned(),
                    vec![
                        "raw".to_owned(),
                        "polite".to_owned(),
                        "realistic".to_owned(),
                        "rendered".to_owned(),
                        "handled".to_owned(),
                    ],
                ),
                ("collie".to_owned(), vec!["browser".to_owned()]),
            ]),
            candidate_trials: Vec::new(),
            candidate_trials_path: Some(std::path::PathBuf::from("trials.ndjson")),
            previous_release_trials: Vec::new(),
            previous_release_trials_path: None,
            claims: vec!["offline-reconcile".to_owned()],
            claims_manifest: None,
            claims_manifest_path: Some(std::path::PathBuf::from("trials.claims.json")),
            rate_card,
            rope_delta: cal.rope_delta,
            declared_views_valid: Some(true),
            calibration: None,
            calibration_path: Some(std::path::PathBuf::from("calibration.toml")),
            regression_waivers: Vec::new(),
            inconclusive_promotion_decisions: Vec::new(),
            evaluated_on: Some("2026-12-13".to_owned()),
        };
        std::fs::write(
            run_dir.join("gate-input.json"),
            serde_json::to_string_pretty(&gate_input).expect("gate input json"),
        )
        .expect("write gate-input.json");
    }

    fn publish_req(run_dir: &Path, repo_root: &Path) -> PublishRequest {
        let mut req = PublishRequest::new(run_dir.to_path_buf(), repo_root.to_path_buf());
        req.version = Some("0.2.0".to_owned());
        req.publish_date = Some(IsoDate::parse("2026-12-13").expect("date"));
        req
    }

    /// Covers: story:2-20, story:2-22
    #[rstest::rstest]
    #[case::missing_identity("missing")]
    #[case::wrong_profile("profile")]
    #[case::different_workers("concurrency")]
    #[case::executable_cache("page_cache")]
    #[case::opening_cache("opening_cache")]
    fn offline_rendered_replay_requires_the_same_settings_as_delivery(#[case] mismatch: &str) {
        use goodfetch_bench::types::{
            BrowserCacheVerifyMode, PageCacheMode, RenderedIdentityProfile,
        };
        let mut fx = build_offline_five_workload_fixture();
        let row = fx
            .trials
            .iter_mut()
            .find(|row| row.family == "rendered" && row.key.arm == "foxhound")
            .unwrap();
        let life = row.rendered_lifetime.as_mut().unwrap();
        match mismatch {
            "missing" => life.identity_settings = None,
            "profile" => {
                life.identity_settings.as_mut().unwrap().profile =
                    RenderedIdentityProfile::ActualDefaults;
            }
            "concurrency" => life.identity_settings.as_mut().unwrap().concurrent_pages += 1,
            "page_cache" => {
                life.requested_page_cache = PageCacheMode::Warm;
                life.applied_page_cache = PageCacheMode::Warm;
            }
            "opening_cache" => {
                life.opening_metrics.cache_verify_mode = BrowserCacheVerifyMode::EveryLaunch;
            }
            _ => unreachable!(),
        }
        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        write_offline_bundle(
            &run_dir,
            &repo_root,
            &fx.git,
            &fx.trials,
            &fx.manifest,
            &calibrated_config(12),
        );
        let gate = evaluate_fixture_path(&run_dir, ReleaseGateMode::Release);
        assert!(
            gate.blocking_reasons
                .iter()
                .any(|r| r.kind == "invalid_claims_manifest"),
            "{mismatch}: {:?}",
            gate.blocking_reasons
        );
        assert_eq!(gate.standings, []);
        assert!(matches!(
            publish_run_with_git(&publish_req(&run_dir, &repo_root), &fx.git),
            Err(PublishError::InvalidClaimsEvidence { .. })
        ));
    }

    #[test]
    fn offline_five_workload_fixture_reconciles_release_gate_and_publish() {
        let fx = build_offline_five_workload_fixture();
        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        write_offline_bundle(
            &run_dir,
            &repo_root,
            &fx.git,
            &fx.trials,
            &fx.manifest,
            &calibrated_config(12),
        );

        let fp_trials: Vec<_> = fx
            .trials
            .iter()
            .filter(|t| t.family == "polite" && t.key.arm == "foxhound")
            .cloned()
            .collect();
        let fp_eval = evaluate_fixed_rate_work(
            &[OriginPacingPolicy {
                origin: "site-a.localhost".to_owned(),
                min_interval_ms: 100.0,
                max_in_flight: 1,
            }],
            &[
                OriginDispatchTimestamp {
                    origin: "site-a.localhost".to_owned(),
                    dispatched_at_ms: 0.0,
                    completed_at_ms: 40.0,
                    is_retry: false,
                    verified: true,
                },
                OriginDispatchTimestamp {
                    origin: "site-a.localhost".to_owned(),
                    dispatched_at_ms: 110.0,
                    completed_at_ms: 150.0,
                    is_retry: false,
                    verified: true,
                },
            ],
            &fp_trials,
            &ComputeRateCard::default_public(),
        );
        assert!(fp_eval.all_origin_policies_respected);
        assert!(fp_eval.compute_usd_per_1k_verified.as_usd().is_some());

        let gate = evaluate_fixture_path(&run_dir, ReleaseGateMode::Release);
        assert_eq!(
            gate.decision,
            ReleaseGateDecisionKind::Pass,
            "clean 5-workload offline fixture must pass release-gate: {:?}",
            gate.blocking_reasons
        );
        let pub_out = publish_run_with_git(&publish_req(&run_dir, &repo_root), &fx.git)
            .expect("clean 5-workload offline fixture must publish");
        assert_eq!(pub_out.summary.holm_family_size, 8);
        assert_eq!(gate.standings.len(), 8);
        assert_eq!(pub_out.summary.standings.len(), 8);
        for g_st in &gate.standings {
            let p_st = pub_out
                .summary
                .standings
                .iter()
                .find(|s| {
                    s.family == g_st.family
                        && s.rival_arm == g_st.rival_arm
                        && s.compile_axis == g_st.compile_axis
                        && s.rival_allocator == g_st.rival_allocator
                })
                .and_then(|s| s.standing.as_ref())
                .expect("matching published standing");
            assert_eq!(g_st.verdict, p_st.verdict);
            assert_eq!(g_st.adjusted_p_value, p_st.adjusted_p_value);
        }
        let rec_st = gate
            .standings
            .iter()
            .find(|s| s.family == "handled")
            .expect("recovery standing");
        assert_eq!(rec_st.verdict, StandingVerdict::Equivalent);
        let covered: BTreeSet<&str> = gate.standings.iter().map(|s| s.family.as_str()).collect();
        assert_eq!(
            covered,
            BTreeSet::from([
                "browser",
                "raw",
                "polite",
                "handled",
                "rendered",
                "realistic"
            ])
        );
    }

    #[test]
    fn offline_missing_coverage_fails_both_release_gate_and_publish() {
        let fx = build_offline_five_workload_fixture();
        let missing: Vec<_> = fx
            .trials
            .into_iter()
            .filter(|t| t.family != "rendered")
            .collect();
        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        write_offline_bundle(
            &run_dir,
            &repo_root,
            &fx.git,
            &missing,
            &fx.manifest,
            &calibrated_config(12),
        );

        let gate = evaluate_fixture_path(&run_dir, ReleaseGateMode::Release);
        assert_eq!(gate.decision, ReleaseGateDecisionKind::InsufficientData);
        assert!(gate.blocking_reasons.iter().any(|r| {
            r.kind == "missing_required_family" || r.kind == "missing_required_product"
        }));
        assert!(matches!(
            publish_run_with_git(&publish_req(&run_dir, &repo_root), &fx.git),
            Err(PublishError::InvalidClaimsEvidence { .. })
        ));
    }

    fn duplicate_delivery_bundle(arm: &str) -> (TempDir, FakeGitInspector) {
        use goodfetch_bench::adapter::AdapterItem;
        use goodfetch_bench::witness::raw_visit::{RawVisitTrialInput, evaluate_raw_visit_trial};
        use serde_json::json;

        let mut fx = offline_fixture_with_blocks(20);
        let row = fx
            .trials
            .iter_mut()
            .find(|row| row.family == "raw" && row.key.arm == arm)
            .unwrap();
        let mut requests = Vec::new();
        let mut observe = |target: &str, status: u16| {
            let seq = requests.len();
            requests.push(json!({
                "sequence": seq, "connection": 0, "host": "realistic.localhost",
                "protocol": "http/1.1", "kind": "request", "method": "GET",
                "target": target, "status": status, "headers": [], "cookies": [],
                "timing": {"arrived_microseconds": seq * 10, "answered_microseconds": seq * 10 + 1},
                "bytes": {}, "body": {}
            }));
        };
        let mut items: Vec<AdapterItem> = Vec::new();
        for page in 1..=100 {
            if page % 10 == 7 {
                observe(&format!("/sites/100/moved/{page}"), 301);
            }
            let target = format!("/sites/100/{page}");
            observe(&target, 200);
            items.push(
                serde_json::from_value(json!({
                    "url": format!("http://realistic.localhost:8080{target}"), "status": 200
                }))
                .unwrap(),
            );
        }
        items.push(items[0].clone());
        let verdict = evaluate_raw_visit_trial(&RawVisitTrialInput {
            scenario: &row.family,
            seed_url: &items[0].url,
            expected_pages: row.key.workload_size.unwrap(),
            respect_robots: false,
            adapter_ok: true,
            reported_pages: 101,
            items: &items,
            observations: Some(&json!({"requests": requests, "unrecorded_requests": 0})),
        });
        row.witness_eligibility = verdict.eligibility;
        row.same_work_ok = verdict.ok;
        row.oracle_ok = verdict.ok;
        row.failed_reason = verdict.failure_reason;
        row.verified_results = verdict.verified_pages;
        row.false_success_count = verdict.false_success_count;
        row.delivery_timing = None;

        let tmp = TempDir::new().unwrap();
        write_offline_bundle(
            &tmp.path().join("run"),
            &tmp.path().join("repo"),
            &fx.git,
            &fx.trials,
            &fx.manifest,
            &calibrated_config(12),
        );
        (tmp, fx.git)
    }

    #[test]
    fn an_extra_client_delivery_excludes_only_the_contradicted_rival() {
        let (tmp, git) = duplicate_delivery_bundle("crawlee-js");
        let req = publish_req(&tmp.path().join("run"), &tmp.path().join("repo"));

        let published = publish_run_with_git(&req, &git).unwrap().summary;

        let raw = published
            .best_rival_conclusions
            .iter()
            .find(|c| c.family == "raw")
            .unwrap();
        assert_eq!(raw.status, DependentConclusionStatus::Published);
        assert_eq!(raw.ineligible_rivals, ["crawlee-js[v8]"]);
        assert_eq!(raw.eligible_rivals, Vec::<String>::new());
        let peak = published
            .best_rival_conclusions
            .iter()
            .find(|c| c.family == "realistic" && c.compile_axis == CompileAxis::Peak)
            .unwrap();
        assert_eq!(peak.status, DependentConclusionStatus::Published);
        assert_eq!(peak.eligible_rivals, ["spider[jemalloc]"]);
        let rival = published
            .cells
            .iter()
            .find(|c| c.family == "raw" && c.arm == "crawlee-js")
            .unwrap()
            .views
            .as_ref()
            .unwrap();
        assert_eq!(rival.view1_raw.false_success_count, 1);
        assert_eq!(rival.view1_raw.verified_results, 1_900);
        assert_eq!((rival.blocks_completed, rival.blocks_total), (19, 20));
        assert_eq!(rival.feasibility, FeasibilityStatus::MeetsFloor);
    }

    #[test]
    fn an_extra_client_delivery_by_the_product_blocks_publication() {
        let (tmp, git) = duplicate_delivery_bundle("foxhound");
        let req = publish_req(&tmp.path().join("run"), &tmp.path().join("repo"));

        let result = publish_run_with_git(&req, &git);

        assert!(matches!(result, Err(PublishError::FailedSameWork { .. })));
    }

    #[test]
    fn offline_rival_only_failure_reconciles_ineligibility_without_veto_across_release_gate_and_publish()
     {
        let mut fx = build_offline_five_workload_fixture();
        for rec in &mut fx.trials {
            if rec.family == "realistic" && rec.key.arm == "spider" {
                rec.same_work_ok = false;
                rec.oracle_ok = false;
                rec.verified_results = 0;
                rec.false_success_count = 2;
            }
        }
        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        write_offline_bundle(
            &run_dir,
            &repo_root,
            &fx.git,
            &fx.trials,
            &fx.manifest,
            &calibrated_config(12),
        );

        let gate = evaluate_fixture_path(&run_dir, ReleaseGateMode::Release);
        assert_eq!(
            gate.decision,
            ReleaseGateDecisionKind::Pass,
            "rival-only failure must not veto Goodfetch: {:?}",
            gate.blocking_reasons
        );
        assert!(gate.rival_failures.iter().any(|f| {
            f.competitor == "spider" && f.family == "realistic" && !f.eligible_for_ranking
        }));

        let pub_out = publish_run_with_git(&publish_req(&run_dir, &repo_root), &fx.git)
            .expect("rival-only failure publishes with rival marked ineligible");
        let scale_best = pub_out
            .summary
            .best_rival_conclusions
            .iter()
            .find(|c| c.family == "realistic" && c.compile_axis == CompileAxis::Peak)
            .expect("scale peak best-rival");
        assert_eq!(scale_best.status, DependentConclusionStatus::Published);
        assert!(scale_best.best_rival_arm.is_none());
        assert!(
            scale_best
                .ineligible_rivals
                .contains(&"spider[jemalloc]".to_owned())
        );
        assert!(
            scale_best
                .ineligible_rivals
                .contains(&"spider[mimalloc]".to_owned())
        );
    }

    #[test]
    fn offline_rival_lacking_recovery_excludes_rival_without_veto_across_release_gate_and_publish()
    {
        let mut fx = build_offline_five_workload_fixture();
        for rec in &mut fx.trials {
            if rec.family == "handled" && rec.key.arm == "crawlee-js" {
                rec.provenance.as_mut().expect("prov").recovery_capability =
                    Some(RecoveryCapability::Lacking {
                        required: "checkpoint-resume".to_owned(),
                        reason: "rival lacks durable checkpoint resume".to_owned(),
                    });
            }
        }
        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        write_offline_bundle(
            &run_dir,
            &repo_root,
            &fx.git,
            &fx.trials,
            &fx.manifest,
            &calibrated_config(12),
        );

        let gate = evaluate_fixture_path(&run_dir, ReleaseGateMode::Release);
        assert_eq!(
            gate.decision,
            ReleaseGateDecisionKind::Pass,
            "rival lacking recovery must not veto Goodfetch: {:?}",
            gate.blocking_reasons
        );
        assert_eq!(gate.blocking_reasons, Vec::new());
        assert!(gate.rival_failures.iter().any(|f| {
            f.competitor == "crawlee-js"
                && f.family == "handled"
                && f.kind == "rival_lacking_required_recovery"
                && !f.eligible_for_ranking
        }));

        let pub_out = publish_run_with_git(&publish_req(&run_dir, &repo_root), &fx.git)
            .expect("rival lacking recovery publishes with transparent exclusion");
        assert_eq!(pub_out.summary.excluded_recovery_tools.len(), 1);
        assert_eq!(pub_out.summary.excluded_recovery_tools[0].arm, "crawlee-js");
        assert_eq!(pub_out.summary.excluded_recovery_tools[0].family, "handled");
        let rec_best = pub_out
            .summary
            .best_rival_conclusions
            .iter()
            .find(|c| c.family == "handled")
            .expect("recovery best-rival");
        assert!(rec_best.best_rival_arm.is_none());
        assert!(
            rec_best
                .ineligible_rivals
                .contains(&"crawlee-js[v8]".to_owned())
        );
        let report_md =
            std::fs::read_to_string(pub_out.compare_dir.join("report.md")).expect("report md");
        assert!(report_md.contains("Excluded tools lacking required recovery"));
        assert!(report_md.contains("checkpoint-resume"));
    }

    #[test]
    fn offline_invalid_oracle_witness_blocks_both_release_gate_and_publish() {
        let mut fx = build_offline_five_workload_fixture();
        fx.trials[0].invalidation = InvalidationState::InvalidatedOracle {
            reason: "oracle checksum mismatch".to_owned(),
        };
        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        write_offline_bundle(
            &run_dir,
            &repo_root,
            &fx.git,
            &fx.trials,
            &fx.manifest,
            &calibrated_config(12),
        );

        let gate = evaluate_fixture_path(&run_dir, ReleaseGateMode::Release);
        assert_eq!(gate.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            gate.blocking_reasons
                .iter()
                .any(|r| r.kind == "invalidated_oracle")
        );
        assert!(matches!(
            publish_run_with_git(&publish_req(&run_dir, &repo_root), &fx.git),
            Err(PublishError::FailedSameWork { .. })
        ));
    }

    #[test]
    fn offline_uncalibrated_config_blocks_both_release_gate_and_publish() {
        let fx = build_offline_five_workload_fixture();
        let mut cal_false = calibrated_config(12);
        cal_false.calibrated = false;
        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        write_offline_bundle(
            &run_dir,
            &repo_root,
            &fx.git,
            &fx.trials,
            &fx.manifest,
            &cal_false,
        );

        let gate = evaluate_fixture_path(&run_dir, ReleaseGateMode::Release);
        assert_eq!(gate.decision, ReleaseGateDecisionKind::InsufficientData);
        assert!(
            gate.blocking_reasons
                .iter()
                .any(|r| r.kind == "uncalibrated_config")
        );
        assert!(matches!(
            publish_run_with_git(&publish_req(&run_dir, &repo_root), &fx.git),
            Err(PublishError::Calibration(
                CalibrationConfigError::Uncalibrated { .. }
            ))
        ));
    }

    #[test]
    fn offline_forced_dispatch_violation_blocks_both_release_gate_and_publish() {
        let mut fx = build_offline_five_workload_fixture();
        let fixtures = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/action_witness");
        let mut forced_verdict =
            evaluate_action_witness_file(&fixtures.join("positive_guard_on.json"))
                .expect("positive action witness");
        forced_verdict.forced_dispatch_contract_ok = false;
        let col_trial = fx
            .trials
            .iter_mut()
            .find(|t| t.family == "browser" && t.key.arm == "collie")
            .expect("collie browser trial");
        col_trial.action_witness = Some(forced_verdict);

        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        write_offline_bundle(
            &run_dir,
            &repo_root,
            &fx.git,
            &fx.trials,
            &fx.manifest,
            &calibrated_config(12),
        );

        let gate = evaluate_fixture_path(&run_dir, ReleaseGateMode::Release);
        assert_eq!(gate.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            gate.blocking_reasons
                .iter()
                .any(|r| r.kind == "forced_dispatch_contract_violation")
        );
        assert!(matches!(
            publish_run_with_git(&publish_req(&run_dir, &repo_root), &fx.git),
            Err(PublishError::FailedSameWork { .. })
        ));
    }

    #[test]
    fn offline_invalid_action_observation_blocks_both_release_gate_and_publish() {
        let mut fx = build_offline_five_workload_fixture();
        let fixtures = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/action_witness");
        let invalid_verdict = evaluate_action_witness_file(
            &fixtures.join("negative_mixed_outcomes_and_invalid_observation.json"),
        )
        .expect("mixed action witness");
        let pw_trial = fx
            .trials
            .iter_mut()
            .find(|t| t.family == "browser" && t.key.arm == "playwright")
            .expect("playwright browser trial");
        pw_trial.action_witness = Some(invalid_verdict);

        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        write_offline_bundle(
            &run_dir,
            &repo_root,
            &fx.git,
            &fx.trials,
            &fx.manifest,
            &calibrated_config(12),
        );

        let gate = evaluate_fixture_path(&run_dir, ReleaseGateMode::Release);
        assert_eq!(gate.decision, ReleaseGateDecisionKind::InsufficientData);
        assert!(
            gate.blocking_reasons
                .iter()
                .any(|r| r.kind == "action_invalid_observation")
        );
        assert!(matches!(
            publish_run_with_git(&publish_req(&run_dir, &repo_root), &fx.git),
            Err(PublishError::FailedSameWork { .. })
        ));
    }

    #[test]
    fn offline_genuine_product_failure_blocks_both_release_gate_and_publish() {
        let mut fx = build_offline_five_workload_fixture();
        fx.trials[0].same_work_ok = false;
        fx.trials[0].oracle_ok = false;

        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        write_offline_bundle(
            &run_dir,
            &repo_root,
            &fx.git,
            &fx.trials,
            &fx.manifest,
            &calibrated_config(12),
        );

        let gate = evaluate_fixture_path(&run_dir, ReleaseGateMode::Release);
        assert_eq!(gate.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            gate.blocking_reasons
                .iter()
                .any(|r| r.kind == "product_correctness_failure")
        );
        assert!(matches!(
            publish_run_with_git(&publish_req(&run_dir, &repo_root), &fx.git),
            Err(PublishError::FailedSameWork { .. })
        ));
    }
}

mod adversarial_disproval_regressions {
    use std::collections::BTreeMap;

    use crate::common::evaluate_fixture_input;
    use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
    use goodfetch_bench::release_gate::{
        ReleaseGateDecisionKind, ReleaseGateInput, ReleaseGateMode,
    };
    use goodfetch_bench::stats::{
        ClaimsManifest, PreRegisteredClaim, PrimaryMetric, StandingVerdict,
    };
    use goodfetch_bench::trial_schema::InvalidationState;
    use goodfetch_bench::views::ComputeRateCard;

    use crate::common::{TrialBuilder, calibrated_config};

    fn paired_previous_release_input(
        blocks: u32,
        candidate_scale: f64,
        cal_blocks: u32,
    ) -> ReleaseGateInput {
        let mut candidate_trials = Vec::new();
        let mut previous_release_trials = Vec::new();
        let mut planned_blocks = Vec::new();
        for block in 0..blocks {
            let mut prev = TrialBuilder::new("raw", "foxhound", "foxhound", block)
                .window_and_wall_ms(1_000.0, 1_000.0)
                .verified(100)
                .cpu_seconds(10.0)
                .ram_gb_seconds(1.0)
                .build();
            let mut cand = prev.clone();
            cand.window_ms = 1_000.0 / candidate_scale;
            cand.wall_ms = cand.window_ms;
            cand.usage.wall_seconds = cand.wall_ms / 1_000.0;
            planned_blocks.push(cand.planned_block_join_key());
            candidate_trials.push(cand);
            super::PREVIOUS_COMMIT.clone_into(&mut prev.key.commit);
            previous_release_trials.push(prev);
        }
        let claim = PreRegisteredClaim {
            id: Some("foxhound-vs-previous-raw".to_owned()),
            candidate_arm: "foxhound".to_owned(),
            rival_arm: "foxhound@previous".to_owned(),
            family: "raw".to_owned(),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            concurrency: 16,
            primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
            workload_size: None,
            workload_digest: Some("workload-raw-c16".to_owned()),
            lifecycle: Some(LifecycleKind::Warm),
            host_hard_hash: Some("ccx53-quiet".to_owned()),
            settings_profile: None,
            candidate_allocator: None,
            rival_allocator: None,
            candidate_build: None,
            rival_build: None,
        };
        crate::common::plan_gate_fixture(ReleaseGateInput {
            candidate_version: "0.2.0".to_owned(),
            required_products: vec!["foxhound".to_owned()],
            required_families: BTreeMap::from([("foxhound".to_owned(), vec!["raw".to_owned()])]),
            candidate_trials,
            candidate_trials_path: None,
            previous_release_trials,
            previous_release_trials_path: None,
            claims: vec!["foxhound-vs-previous-raw".to_owned()],
            claims_manifest: Some(ClaimsManifest {
                claims: vec![claim],
                planned_blocks,
            }),
            claims_manifest_path: None,
            rate_card: ComputeRateCard::default_public(),
            rope_delta: 0.05,
            declared_views_valid: Some(true),
            calibration: Some(calibrated_config(cal_blocks)),
            calibration_path: None,
            regression_waivers: Vec::new(),
            inconclusive_promotion_decisions: Vec::new(),
            evaluated_on: Some("2026-12-13".to_owned()),
        })
    }

    #[test]
    fn d1_release_gate_fails_closed_on_invalidated_and_unprovenanced_previous_trials() {
        // 1. InvalidatedHost on previous_release_trials must fail closed even on -30% regression.
        let mut inv_host = paired_previous_release_input(12, 0.70, 12);
        inv_host.previous_release_trials[0].invalidation = InvalidationState::InvalidatedHost {
            reason: "thermal throttling on @previous host".to_owned(),
        };
        inv_host.declared_views_valid = None;
        let res_host = evaluate_fixture_input(&inv_host, ReleaseGateMode::Release);
        assert_ne!(
            res_host.decision,
            ReleaseGateDecisionKind::Pass,
            "invalidated @previous trial must not fail open: {:?}",
            res_host.blocking_reasons
        );

        // 2. Missing provenance on previous_release_trials must fail closed.
        let mut no_prov = paired_previous_release_input(12, 0.70, 12);
        no_prov.previous_release_trials[0].provenance = None;
        let res_prov = evaluate_fixture_input(&no_prov, ReleaseGateMode::Release);
        assert_eq!(res_prov.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            res_prov
                .blocking_reasons
                .iter()
                .any(|b| b.kind.starts_with("provenance_")),
            "missing provenance on @previous must emit provenance blocker: {:?}",
            res_prov.blocking_reasons
        );

        // 3. Linked fallback / non-musl target on previous_release_trials must fail closed.
        let mut linked_prev = paired_previous_release_input(12, 1.0, 12);
        let prov = linked_prev.previous_release_trials[0]
            .provenance
            .as_mut()
            .expect("provenance");
        prov.used_linked_fallback = true;
        prov.binary_target_triple = Some("x86_64-unknown-linux-gnu".to_owned());
        let res_linked = evaluate_fixture_input(&linked_prev, ReleaseGateMode::Release);
        assert_eq!(res_linked.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            res_linked
                .blocking_reasons
                .iter()
                .any(|b| b.kind == "provenance_linked_fallback_disallowed")
        );
        assert!(
            res_linked
                .blocking_reasons
                .iter()
                .any(|b| b.kind == "provenance_wrong_binary_target")
        );
    }

    #[test]
    fn d1_release_gate_fails_closed_on_unreliable_previous_standing_and_surviving_children() {
        // 1. Candidate times out on 3/12 blocks (25% > 20%) -> Unreliable standing must fail closed.
        let mut unreliable = paired_previous_release_input(12, 0.70, 12);
        for rec in unreliable.candidate_trials.iter_mut().take(3) {
            rec.timed_out = true;
            rec.verified_results = 0;
        }
        let res_unrel = evaluate_fixture_input(&unreliable, ReleaseGateMode::Release);
        assert_eq!(res_unrel.standings[0].verdict, StandingVerdict::Unreliable);
        assert_eq!(
            res_unrel.decision,
            ReleaseGateDecisionKind::Failed,
            "Unreliable @previous standing must fail closed, got {:?}",
            res_unrel.blocking_reasons
        );

        // 2. Leaked child processes (surviving_children > 0) must be a hard correctness failure.
        let mut leaked = paired_previous_release_input(12, 1.0, 12);
        leaked.candidate_trials[0].surviving_children = 1;
        let res_leaked = evaluate_fixture_input(&leaked, ReleaseGateMode::Release);
        assert_eq!(res_leaked.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            res_leaked
                .blocking_reasons
                .iter()
                .any(|b| b.kind == "product_correctness_failure"),
            "surviving_children > 0 must emit product_correctness_failure: {:?}",
            res_leaked.blocking_reasons
        );
    }

    #[test]
    fn d1_release_gate_fails_closed_on_underpowered_previous_regression_below_confirmatory_floor() {
        // B=5 with a -50% regression clamps Standing to Inconclusive (publishable=false) because
        // 5 < confirmatory_block_floor (6 for m=1, alpha=0.05); release-gate must NOT pass.
        let input = paired_previous_release_input(5, 0.50, 12);
        let res = evaluate_fixture_input(&input, ReleaseGateMode::Release);
        assert_eq!(res.standings[0].verdict, StandingVerdict::Inconclusive);
        assert!(!res.standings[0].publishable);
        assert_ne!(
            res.decision,
            ReleaseGateDecisionKind::Pass,
            "under-powered B=5 regression must not pass release-gate: {:?}",
            res.blocking_reasons
        );
        assert!(
            res.blocking_reasons
                .iter()
                .any(|b| b.kind == "insufficient_blocks"),
            "expected insufficient_blocks blocker, got {:?}",
            res.blocking_reasons
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "D2 regression test covers allocator=None and cross-scope mixing across provenance and claims audits"
    )]
    fn d2_spider_http_allocator_audits_reject_none_and_cross_scope_mixing() {
        use goodfetch_bench::stats::audit_spider_http_claims_primary;
        use goodfetch_bench::types::{ExecutionClass, ProvenanceViolationKind};
        use goodfetch_bench::views::audit_trials_provenance;

        // 1. Spider HTTP trial with allocator: None must trigger IncompleteSpiderAllocatorSet.
        let spider_none = TrialBuilder::new("raw", "spider", "spider", 0)
            .compile_axis(CompileAxis::Peak)
            .guarantee_axis(GuaranteeAxis::Matched)
            .build();
        assert_eq!(spider_none.key.allocator, None);
        let audit_none = audit_trials_provenance(&[spider_none], ExecutionClass::StrictExclusive);
        assert!(
            audit_none
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::IncompleteSpiderAllocatorSet),
            "allocator: None on Spider HTTP must raise IncompleteSpiderAllocatorSet: {:?}",
            audit_none.violations
        );

        // 2. Mixing {system, jemalloc, mimalloc} across different workload_size / settings_profile / host_id
        // must still trigger IncompleteSpiderAllocatorSet.
        let mk_spider = |alloc: &str, axis: CompileAxis, sz: u64, profile: &str, host: &str| {
            let mut rec = TrialBuilder::new("raw", "spider", "spider", 0)
                .compile_axis(axis)
                .guarantee_axis(GuaranteeAxis::Matched)
                .workload_size(sz)
                .workload_digest("shared-digest")
                .settings_profile(profile)
                .host_id(host)
                .allocator(alloc)
                .build();
            if let Some(p) = rec.provenance.as_mut() {
                p.binary_sha256 = Some(format!("sha256:spider-{alloc}-{sz}-{profile}-{host}"));
            }
            rec
        };
        let cross_size = audit_trials_provenance(
            &[
                mk_spider("system", CompileAxis::Base, 100, "p1", "host-a"),
                mk_spider("jemalloc", CompileAxis::Peak, 100, "p1", "host-a"),
                mk_spider("mimalloc", CompileAxis::Peak, 10_000, "p1", "host-a"),
            ],
            ExecutionClass::StrictExclusive,
        );
        assert!(
            cross_size
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::IncompleteSpiderAllocatorSet),
            "splitting Spider allocators across workload_size must raise IncompleteSpiderAllocatorSet: {:?}",
            cross_size.violations
        );
        let cross_profile = audit_trials_provenance(
            &[
                mk_spider("system", CompileAxis::Base, 100, "p1", "host-a"),
                mk_spider("jemalloc", CompileAxis::Peak, 100, "p1", "host-a"),
                mk_spider("mimalloc", CompileAxis::Peak, 100, "p2", "host-a"),
            ],
            ExecutionClass::StrictExclusive,
        );
        assert!(
            cross_profile
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::IncompleteSpiderAllocatorSet),
            "splitting Spider allocators across settings_profile must raise IncompleteSpiderAllocatorSet"
        );
        let cross_host = audit_trials_provenance(
            &[
                mk_spider("system", CompileAxis::Base, 100, "p1", "host-a"),
                mk_spider("jemalloc", CompileAxis::Peak, 100, "p1", "host-a"),
                mk_spider("mimalloc", CompileAxis::Peak, 100, "p1", "host-b"),
            ],
            ExecutionClass::StrictExclusive,
        );
        assert!(
            cross_host
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::IncompleteSpiderAllocatorSet),
            "splitting Spider allocators across host_hard_hash must raise IncompleteSpiderAllocatorSet"
        );

        // 3. audit_spider_http_claims_primary must reject rival_allocator: None on Peak Spider HTTP.
        let mk_claim = |axis: CompileAxis,
                        alloc: Option<&str>,
                        sz: Option<u64>,
                        profile: Option<&str>,
                        host: Option<&str>| PreRegisteredClaim {
            id: None,
            candidate_arm: "foxhound".to_owned(),
            rival_arm: "spider".to_owned(),
            family: "raw".to_owned(),
            compile_axis: axis,
            guarantee_axis: GuaranteeAxis::Matched,
            concurrency: 16,
            primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
            workload_size: sz,
            workload_digest: Some("d1".to_owned()),
            lifecycle: Some(LifecycleKind::Warm),
            host_hard_hash: host.map(str::to_owned),
            settings_profile: profile.map(str::to_owned),
            candidate_allocator: Some("mimalloc".to_owned()),
            rival_allocator: alloc.map(str::to_owned),
            candidate_build: None,
            rival_build: None,
        };
        let none_claim_manifest = ClaimsManifest {
            claims: vec![mk_claim(
                CompileAxis::Peak,
                None,
                Some(100),
                Some("p1"),
                Some("host-a"),
            )],
            planned_blocks: Vec::new(),
        };
        assert!(
            audit_spider_http_claims_primary(&none_claim_manifest)
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::WrongSpiderPrimaryAllocator),
            "rival_allocator: None on Peak Spider HTTP claim must raise WrongSpiderPrimaryAllocator"
        );

        // 4. Mixing allocators across sizes or placing jemalloc only on Base must not silence WrongSpiderPrimaryAllocator.
        let cross_size_manifest = ClaimsManifest {
            claims: vec![
                mk_claim(
                    CompileAxis::Base,
                    Some("system"),
                    Some(100),
                    Some("p1"),
                    Some("host-a"),
                ),
                mk_claim(
                    CompileAxis::Peak,
                    Some("jemalloc"),
                    Some(100),
                    Some("p1"),
                    Some("host-a"),
                ),
                mk_claim(
                    CompileAxis::Peak,
                    Some("mimalloc"),
                    Some(10_000),
                    Some("p1"),
                    Some("host-a"),
                ),
            ],
            planned_blocks: Vec::new(),
        };
        assert!(
            audit_spider_http_claims_primary(&cross_size_manifest)
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::WrongSpiderPrimaryAllocator),
            "cross-size Spider claims must not satisfy all_three_disclosed"
        );

        let wrong_axis_manifest = ClaimsManifest {
            claims: vec![
                mk_claim(
                    CompileAxis::Base,
                    Some("system"),
                    Some(100),
                    Some("p1"),
                    Some("host-a"),
                ),
                mk_claim(
                    CompileAxis::Base,
                    Some("jemalloc"),
                    Some(100),
                    Some("p1"),
                    Some("host-a"),
                ),
                mk_claim(
                    CompileAxis::Peak,
                    Some("mimalloc"),
                    Some(100),
                    Some("p1"),
                    Some("host-a"),
                ),
            ],
            planned_blocks: Vec::new(),
        };
        assert!(
            audit_spider_http_claims_primary(&wrong_axis_manifest)
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::WrongSpiderPrimaryAllocator),
            "jemalloc on Base must not excuse mimalloc-only Peak primary on raw"
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "D10 regression test covers Matched guarantee parity, shared binary reuse, and fixed-rate pacing edge cases"
    )]
    fn d10_provenance_parity_shared_binary_and_fixed_rate_pacing_edge_cases() {
        use goodfetch_bench::types::{ExecutionClass, ProvenanceViolationKind};
        use goodfetch_bench::views::{
            OriginDispatchTimestamp, OriginPacingPolicy, audit_trials_provenance,
            evaluate_fixed_rate_work,
        };

        // 1. Matched pair where one arm declares guarantees and peer declares [] must fail.
        let mut fox = TrialBuilder::new("polite", "foxhound", "foxhound", 0)
            .guarantee_axis(GuaranteeAxis::Matched)
            .build();
        fox.provenance.as_mut().expect("prov").declared_guarantees =
            vec!["robots".to_owned(), "tls".to_owned()];
        let mut rival = TrialBuilder::new("polite", "crawlee-js", "crawlee-js", 0)
            .guarantee_axis(GuaranteeAxis::Matched)
            .build();
        rival.provenance.as_mut().expect("prov").declared_guarantees = Vec::new();
        let guar_audit = audit_trials_provenance(&[fox, rival], ExecutionClass::StrictExclusive);
        assert!(
            guar_audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::MissingDeclaredGuarantees),
            "empty declared_guarantees paired against non-empty under Matched must fail: {:?}",
            guar_audit.violations
        );

        // 2. One-sided declared_shared_binary must still raise UndeclaredBinaryReuse.
        let mut base = TrialBuilder::new("raw", "foxhound", "foxhound", 0)
            .compile_axis(CompileAxis::Base)
            .build();
        let base_prov = base.provenance.as_mut().expect("prov");
        base_prov.binary_sha256 = Some("sha256:shared-bin".to_owned());
        base_prov.declared_shared_binary = false;
        let mut peak = TrialBuilder::new("raw", "foxhound", "foxhound", 0)
            .compile_axis(CompileAxis::Peak)
            .build();
        let peak_prov = peak.provenance.as_mut().expect("prov");
        peak_prov.binary_sha256 = Some("sha256:shared-bin".to_owned());
        peak_prov.declared_shared_binary = true;
        let bin_audit = audit_trials_provenance(&[base, peak], ExecutionClass::StrictExclusive);
        assert!(
            bin_audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::UndeclaredBinaryReuse),
            "one-sided declared_shared_binary must raise UndeclaredBinaryReuse: {:?}",
            bin_audit.violations
        );

        // 3. Non-finite (NaN) and inverted completion timestamps must not clamp to zero duration.
        let policy = vec![OriginPacingPolicy {
            origin: "https://origin-a.test".to_owned(),
            min_interval_ms: 10.0,
            max_in_flight: 1,
        }];
        let nan_dispatches = vec![
            OriginDispatchTimestamp {
                origin: "https://origin-a.test".to_owned(),
                dispatched_at_ms: 0.0,
                completed_at_ms: f64::NAN,
                verified: false,
                is_retry: false,
            },
            OriginDispatchTimestamp {
                origin: "https://origin-a.test".to_owned(),
                dispatched_at_ms: 50.0,
                completed_at_ms: 100.0,
                verified: true,
                is_retry: false,
            },
        ];
        let nan_summary = evaluate_fixed_rate_work(
            &policy,
            &nan_dispatches,
            &[],
            &ComputeRateCard::default_public(),
        );
        assert!(
            !nan_summary.all_origin_policies_respected,
            "NaN completion overlapping next dispatch must violate max_in_flight=1"
        );
        assert!(
            nan_summary.per_origin["https://origin-a.test"].observed_max_in_flight >= 2,
            "NaN completion must remain in-flight across subsequent dispatch"
        );

        let inv_dispatches = vec![
            OriginDispatchTimestamp {
                origin: "https://origin-a.test".to_owned(),
                dispatched_at_ms: 100.0,
                completed_at_ms: 50.0,
                verified: false,
                is_retry: false,
            },
            OriginDispatchTimestamp {
                origin: "https://origin-a.test".to_owned(),
                dispatched_at_ms: 120.0,
                completed_at_ms: 150.0,
                verified: true,
                is_retry: false,
            },
        ];
        let inv_summary = evaluate_fixed_rate_work(
            &policy,
            &inv_dispatches,
            &[],
            &ComputeRateCard::default_public(),
        );
        assert!(
            !inv_summary.all_origin_policies_respected,
            "inverted completion timestamp must violate pacing"
        );
        assert!(inv_summary.per_origin["https://origin-a.test"].pacing_violations >= 1);

        // 4. evaluate_fixed_rate_work must ignore archived/ledger trials when falling back to dispatch_verified/total_attempts.
        let mut ledger_trial = TrialBuilder::new("traps1", "foxhound", "foxhound", 0)
            .verified(999)
            .build();
        ledger_trial.archived = true;
        let ok_dispatches = vec![OriginDispatchTimestamp {
            origin: "https://origin-a.test".to_owned(),
            dispatched_at_ms: 0.0,
            completed_at_ms: 20.0,
            verified: true,
            is_retry: false,
        }];
        let filtered_summary = evaluate_fixed_rate_work(
            &policy,
            &ok_dispatches,
            &[ledger_trial.clone(), ledger_trial],
            &ComputeRateCard::default_public(),
        );
        assert_eq!(filtered_summary.verified_results, 1);
        assert_eq!(filtered_summary.total_attempts, 1);
    }

    #[test]
    fn d10_previous_cell_key_separates_workload_size_and_settings_profile() {
        let mut input = paired_previous_release_input(12, 1.0, 12);
        for rec in &mut input.candidate_trials {
            rec.key.workload_size = Some(100);
            rec.key.settings_profile = Some("profile-a".to_owned());
        }
        for rec in &mut input.previous_release_trials {
            rec.key.workload_size = Some(10_000);
            rec.key.settings_profile = Some("profile-b".to_owned());
        }
        if let Some(manifest) = input.claims_manifest.as_mut() {
            manifest.planned_blocks = input
                .candidate_trials
                .iter()
                .map(goodfetch_bench::trial_schema::Layer3TrialRecord::planned_block_join_key)
                .collect();
        }
        let res = evaluate_fixture_input(&input, ReleaseGateMode::Release);
        assert_ne!(
            res.decision,
            ReleaseGateDecisionKind::Pass,
            "mismatched workload_size/settings_profile on @previous must not match candidate cell: {:?}",
            res.blocking_reasons
        );
        assert!(
            res.blocking_reasons
                .iter()
                .any(|b| b.kind == "missing_previous_pair"),
            "expected missing_previous_pair when @previous differs in workload_size/settings_profile, got {:?}",
            res.blocking_reasons
        );
    }

    fn write_publish_bundle(
        run_dir: &std::path::Path,
        repo_root: &std::path::Path,
        git: &crate::common::FakeGitInspector,
        rivals: &[&str],
        trials: &[goodfetch_bench::trial_schema::Layer3TrialRecord],
        manifest: &ClaimsManifest,
    ) {
        use goodfetch_bench::calibration::save_calibration_to_path;
        use goodfetch_bench::compare::{
            COMPETITIVE_REPORT_SCHEMA_VERSION, CompetitiveReport, TargetsSummary,
        };
        use goodfetch_bench::trial_schema::serialize_ndjson;
        use goodfetch_bench::types::ExecutionClass;
        use goodfetch_bench::views::build_views;

        std::fs::create_dir_all(run_dir).expect("mkdir run");
        std::fs::create_dir_all(repo_root).expect("mkdir repo");
        crate::common::write_review_windows(
            repo_root,
            git,
            crate::common::VERSION_COMMIT,
            rivals,
            "2026-11-01",
        );
        let rate_card = ComputeRateCard::default_public();
        let host = crate::common::sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        let report = CompetitiveReport {
            schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
            campaign: "d3-d7-test".to_owned(),
            commit: crate::common::VERSION_COMMIT.to_owned(),
            execution_class: ExecutionClass::StrictExclusive,
            publishable: true,
            host,
            axes: vec![(CompileAxis::Peak, GuaranteeAxis::Matched)],
            rate_card: rate_card.clone(),
            views: build_views(trials, &rate_card).expect("views"),
            standings: Vec::new(),
            claims_manifest: Some(manifest.clone()),
            unsupported_rivals: Vec::new(),
            defaults_settlement: None,
            marginal_callgrind: Vec::new(),
            targets_summary: TargetsSummary::default(),
            collie_scenario: None,
            site_ledger: None,
            total_trial_records: trials.len(),
            warmup_iterations_configured: 1,
            warmup_iterations_discarded: crate::common::fixture_warmups(trials),
        };
        std::fs::write(
            run_dir.join("report.json"),
            serde_json::to_string_pretty(&report).expect("report json"),
        )
        .expect("write report.json");
        std::fs::write(
            run_dir.join("trials.ndjson"),
            serialize_ndjson(trials).expect("ndjson"),
        )
        .expect("write trials.ndjson");
        std::fs::write(
            run_dir.join("trials.claims.json"),
            serde_json::to_string_pretty(manifest).expect("manifest json"),
        )
        .expect("write trials.claims.json");
        git.selection(crate::common::VERSION_COMMIT, trials)
            .write(run_dir);
        save_calibration_to_path(&run_dir.join("calibration.toml"), &calibrated_config(12))
            .expect("write cal");
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "D3 regression test verifies recovery exclusion and action/oracle failure eligibility across release-gate and publish"
    )]
    fn d3_excluded_recovery_and_action_failed_rivals_never_leak_into_standings_or_rankings() {
        use goodfetch_bench::publish::{IsoDate, PublishRequest, publish_run_with_git};
        use goodfetch_bench::types::{ExecutionClass, RecoveryCapability};
        use tempfile::TempDir;

        let host = crate::common::sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        let mut trials = Vec::new();
        let mut planned_blocks = Vec::new();
        for block in 0..20_u32 {
            // Part A: rival lacking recovery runs 2x faster than foxhound on `handled`.
            let mut fox = TrialBuilder::new("handled", "foxhound", "foxhound", block)
                .campaign("d3-d7-test")
                .commit(crate::common::VERSION_COMMIT)
                .product_version("0.2.0")
                .host_id(&host.host_hard_hash)
                .window_and_wall_ms(200.0, 200.0)
                .verified(100)
                .sum_pss_bytes(64 * 1024 * 1024)
                .build();
            fox.provenance.as_mut().expect("prov").recovery_capability =
                Some(RecoveryCapability::Supported {
                    mode: "checkpoint-resume".to_owned(),
                });
            let mut crw = TrialBuilder::new("handled", "crawlee-js", "crawlee-js", block)
                .campaign("d3-d7-test")
                .commit(crate::common::VERSION_COMMIT)
                .product_version("3.18.2")
                .host_id(&host.host_hard_hash)
                .window_and_wall_ms(80.0, 80.0)
                .verified(100)
                .sum_pss_bytes(48 * 1024 * 1024)
                .build();
            crw.provenance.as_mut().expect("prov").recovery_capability =
                Some(RecoveryCapability::Lacking {
                    required: "checkpoint-resume".to_owned(),
                    reason: "skips clean-stop checkpointing".to_owned(),
                });
            planned_blocks.push(fox.planned_block_join_key());
            trials.extend([fox, crw]);

            // Part B: rival fails oracle_ok on 1 of 20 blocks (19/20 = 95% MeetsFloor, false_success_count = 0).
            let col = TrialBuilder::new("browser", "collie", "collie", block)
                .campaign("d3-d7-test")
                .commit(crate::common::VERSION_COMMIT)
                .product_version("0.2.0")
                .host_id(&host.host_hard_hash)
                .window_and_wall_ms(200.0, 200.0)
                .verified(100)
                .sum_pss_bytes(120 * 1024 * 1024)
                .build();
            let mut pw = TrialBuilder::new("browser", "playwright", "playwright", block)
                .campaign("d3-d7-test")
                .commit(crate::common::VERSION_COMMIT)
                .product_version("1.64.1")
                .host_id(&host.host_hard_hash)
                .window_and_wall_ms(120.0, 120.0)
                .verified(100)
                .sum_pss_bytes(100 * 1024 * 1024)
                .build();
            if block == 0 {
                pw.oracle_ok = false;
                pw.same_work_ok = false;
            }
            planned_blocks.push(col.planned_block_join_key());
            trials.extend([col, pw]);
        }

        let mut manifest = ClaimsManifest {
            claims: vec![
                PreRegisteredClaim {
                    id: Some("fox-vs-crawlee-recovery".to_owned()),
                    candidate_arm: "foxhound".to_owned(),
                    rival_arm: "crawlee-js".to_owned(),
                    family: "handled".to_owned(),
                    compile_axis: CompileAxis::Peak,
                    guarantee_axis: GuaranteeAxis::Matched,
                    concurrency: 16,
                    primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                    workload_size: None,
                    workload_digest: Some("workload-handled-c16".to_owned()),
                    lifecycle: Some(LifecycleKind::Warm),
                    host_hard_hash: Some(host.host_hard_hash.clone()),
                    settings_profile: None,
                    candidate_allocator: None,
                    rival_allocator: None,
                    candidate_build: None,
                    rival_build: None,
                },
                PreRegisteredClaim {
                    id: Some("col-vs-pw-browser".to_owned()),
                    candidate_arm: "collie".to_owned(),
                    rival_arm: "playwright".to_owned(),
                    family: "browser".to_owned(),
                    compile_axis: CompileAxis::Peak,
                    guarantee_axis: GuaranteeAxis::Matched,
                    concurrency: 16,
                    primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                    workload_size: None,
                    workload_digest: Some("workload-browser-c16".to_owned()),
                    lifecycle: Some(LifecycleKind::Warm),
                    host_hard_hash: Some(host.host_hard_hash.clone()),
                    settings_profile: None,
                    candidate_allocator: None,
                    rival_allocator: None,
                    candidate_build: None,
                    rival_build: None,
                },
            ],
            planned_blocks,
        };

        // Release-gate: excluded recovery rival must NOT leak into behind_competitors.
        crate::common::plan_fixture_workloads(&mut trials, &mut manifest);
        let gate_input = ReleaseGateInput {
            candidate_version: "0.2.0".to_owned(),
            required_products: vec!["foxhound".to_owned(), "collie".to_owned()],
            required_families: BTreeMap::from([
                ("foxhound".to_owned(), vec!["handled".to_owned()]),
                ("collie".to_owned(), vec!["browser".to_owned()]),
            ]),
            candidate_trials: trials.clone(),
            candidate_trials_path: None,
            previous_release_trials: Vec::new(),
            previous_release_trials_path: None,
            claims: vec!["d3-test".to_owned()],
            claims_manifest: Some(manifest.clone()),
            claims_manifest_path: None,
            rate_card: ComputeRateCard::default_public(),
            rope_delta: 0.05,
            declared_views_valid: Some(true),
            calibration: Some(calibrated_config(12)),
            calibration_path: None,
            regression_waivers: Vec::new(),
            inconclusive_promotion_decisions: Vec::new(),
            evaluated_on: Some("2026-12-13".to_owned()),
        };
        let gate = evaluate_fixture_input(&gate_input, ReleaseGateMode::Release);
        assert_eq!(gate.decision, ReleaseGateDecisionKind::Pass);
        assert!(
            gate.behind_competitors
                .iter()
                .all(|b| !(b.competitor == "crawlee-js" && b.family == "handled")),
            "excluded recovery rival must not leak into behind_competitors: {:?}",
            gate.behind_competitors
        );

        // Publish: excluded recovery rival must not emit Behind in standings/claims, and
        // oracle-failed playwright (19/20 MeetsFloor) must be ineligible in BestRival and Pareto.
        let git = crate::common::FakeGitInspector::standard()
            .with_competitor(
                crate::common::VERSION_COMMIT,
                "crawlee-js",
                &crate::common::crawlee_manifest("3.18.2"),
                "pnpm-lock.yaml",
                "'crawlee@3.18.2':\n  version: 3.18.2\n",
            )
            .with_competitor(
                crate::common::VERSION_COMMIT,
                "playwright",
                &crate::common::playwright_manifest("1.64.1"),
                "pnpm-lock.yaml",
                "'playwright@1.64.1':\n  version: 1.64.1\n",
            );
        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        write_publish_bundle(
            &run_dir,
            &repo_root,
            &git,
            &["crawlee-js", "playwright"],
            &trials,
            &manifest,
        );
        let mut req = PublishRequest::new(run_dir, repo_root);
        req.version = Some("0.2.0".to_owned());
        req.publish_date = Some(IsoDate::parse("2026-12-13").expect("date"));
        let out = publish_run_with_git(&req, &git).expect("publish d3");

        assert!(
            out.summary
                .standings
                .iter()
                .all(|s| !(s.rival_arm == "crawlee-js" && s.family == "handled")),
            "excluded recovery rival must not appear in published standings: {:?}",
            out.summary.standings
        );
        assert!(
            out.summary.claims.iter().all(|c| c.family != "handled"),
            "excluded recovery rival must not appear in published claims"
        );

        let browser_best = out
            .summary
            .best_rival_conclusions
            .iter()
            .find(|c| c.family == "browser")
            .expect("browser best-rival");
        assert!(
            browser_best.best_rival_arm.is_none(),
            "oracle-failed playwright must not win best_rival_arm: {browser_best:?}"
        );
        assert!(
            browser_best
                .ineligible_rivals
                .contains(&"playwright[v8]".to_owned()),
            "oracle-failed playwright must be in ineligible_rivals: {browser_best:?}"
        );
        let browser_pareto = out
            .summary
            .pareto_frontier_conclusions
            .iter()
            .find(|c| c.family == "browser")
            .expect("browser pareto");
        assert!(
            !browser_pareto
                .frontier_arms
                .contains(&"playwright[v8]".to_owned()),
            "oracle-failed playwright must not enter Pareto frontier: {browser_pareto:?}"
        );
        assert!(
            browser_pareto
                .infeasible_arms
                .contains(&"playwright[v8]".to_owned()),
            "oracle-failed playwright must be in infeasible_arms: {browser_pareto:?}"
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "D4 regression test verifies PeakMetricTracker partial preservation and BestRival/Pareto exclusion"
    )]
    fn d4_partial_sum_pss_never_upgrades_or_ranks_in_best_rival_and_pareto() {
        use goodfetch_bench::publish::{IsoDate, PublishRequest, publish_run_with_git};
        use goodfetch_bench::types::{ExecutionClass, Metric, MissingReason};
        use goodfetch_bench::views::build_views;
        use tempfile::TempDir;

        let host = crate::common::sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);

        // Part A: Metric::Partial in trials must not upgrade to Metric::Measured in PeakMetricTracker.
        let mut partial_trial = TrialBuilder::new("realistic", "foxhound", "foxhound", 0)
            .host_id(&host.host_hard_hash)
            .build();
        partial_trial.usage.memory_sample.sum_pss_bytes = Metric::Partial {
            value: 32 * 1024 * 1024,
            reason: "child process exited before smaps read".to_owned(),
        };
        let partial_views =
            build_views(&[partial_trial], &ComputeRateCard::default_public()).expect("views");
        assert!(
            matches!(
                partial_views[0].view2_per_verified.peak_sum_pss_bytes,
                Metric::Partial { .. }
            ),
            "Metric::Partial trial sum(PSS) must stay Partial, got {:?}",
            partial_views[0].view2_per_verified.peak_sum_pss_bytes
        );

        // Part B: Rival with 1/12 measured sum(PSS) and 11/12 Missing must not rank in BestRival or Pareto.
        let mut trials = Vec::new();
        let mut planned_blocks = Vec::new();
        for block in 0..12_u32 {
            let fox = TrialBuilder::new("realistic", "foxhound", "foxhound", block)
                .campaign("d3-d7-test")
                .commit(crate::common::VERSION_COMMIT)
                .product_version("0.2.0")
                .host_id(&host.host_hard_hash)
                .window_and_wall_ms(200.0, 200.0)
                .verified(100)
                .sum_pss_bytes(64 * 1024 * 1024)
                .build();
            let mut crw = TrialBuilder::new("realistic", "crawlee-js", "crawlee-js", block)
                .campaign("d3-d7-test")
                .commit(crate::common::VERSION_COMMIT)
                .product_version("3.18.2")
                .host_id(&host.host_hard_hash)
                .window_and_wall_ms(100.0, 100.0)
                .verified(100)
                .build();
            if block == 0 {
                crw.usage.memory_sample.sum_pss_bytes = Metric::Measured(10 * 1024 * 1024);
            } else {
                crw.usage.memory_sample.sum_pss_bytes =
                    Metric::Missing(MissingReason::NoSamplesCollected {});
            }
            planned_blocks.push(fox.planned_block_join_key());
            trials.extend([fox, crw]);
        }
        let mut manifest = ClaimsManifest {
            claims: vec![PreRegisteredClaim {
                id: Some("fox-vs-crawlee-scale-pss".to_owned()),
                candidate_arm: "foxhound".to_owned(),
                rival_arm: "crawlee-js".to_owned(),
                family: "realistic".to_owned(),
                compile_axis: CompileAxis::Peak,
                guarantee_axis: GuaranteeAxis::Matched,
                concurrency: 16,
                primary_metric: PrimaryMetric::PeakMemoryBytes,
                workload_size: None,
                workload_digest: Some("workload-realistic-c16".to_owned()),
                lifecycle: Some(LifecycleKind::Warm),
                host_hard_hash: Some(host.host_hard_hash.clone()),
                settings_profile: None,
                candidate_allocator: None,
                rival_allocator: None,
                candidate_build: None,
                rival_build: None,
            }],
            planned_blocks,
        };
        crate::common::plan_fixture_workloads(&mut trials, &mut manifest);
        let git = crate::common::FakeGitInspector::standard().with_competitor(
            crate::common::VERSION_COMMIT,
            "crawlee-js",
            &crate::common::crawlee_manifest("3.18.2"),
            "pnpm-lock.yaml",
            "'crawlee@3.18.2':\n  version: 3.18.2\n",
        );
        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        write_publish_bundle(
            &run_dir,
            &repo_root,
            &git,
            &["crawlee-js"],
            &trials,
            &manifest,
        );
        let mut req = PublishRequest::new(run_dir, repo_root);
        req.version = Some("0.2.0".to_owned());
        req.publish_date = Some(IsoDate::parse("2026-12-13").expect("date"));
        let out = publish_run_with_git(&req, &git).expect("publish d4");

        let best = &out.summary.best_rival_conclusions[0];
        assert!(
            best.best_rival_arm.is_none(),
            "partial sum(PSS) rival must not rank as best_rival_arm: {best:?}"
        );
        assert!(
            best.ineligible_rivals
                .contains(&"crawlee-js[v8]".to_owned())
        );

        let pareto = &out.summary.pareto_frontier_conclusions[0];
        assert!(
            !pareto.frontier_arms.contains(&"crawlee-js[v8]".to_owned()),
            "partial sum(PSS) rival must not enter Pareto frontier: {pareto:?}"
        );
        assert!(
            pareto
                .infeasible_arms
                .contains(&"crawlee-js[v8]".to_owned())
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "D5/D7 regression test verifies multi-allocator Spider conclusions, report.md scope columns, and same-commit correction_link"
    )]
    fn d5_and_d7_multi_allocator_spider_conclusions_report_md_and_same_commit_correction_link() {
        use goodfetch_bench::publish::{IsoDate, PublishRequest, publish_run_with_git};
        use goodfetch_bench::types::ExecutionClass;
        use tempfile::TempDir;

        let host = crate::common::sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        let mut trials = Vec::new();
        let mut planned_blocks = Vec::new();
        let mk_spider = |axis: CompileAxis, alloc: &str, block: u32, ms: f64| {
            let mut rec = TrialBuilder::new("raw", "spider", "spider", block)
                .campaign("d3-d7-test")
                .commit(crate::common::VERSION_COMMIT)
                .product_version("2.53.9")
                .host_id(&host.host_hard_hash)
                .compile_axis(axis)
                .guarantee_axis(GuaranteeAxis::Matched)
                .allocator(alloc)
                .window_and_wall_ms(ms, ms)
                .verified(100)
                .sum_pss_bytes(50 * 1024 * 1024)
                .build();
            if let Some(p) = rec.provenance.as_mut() {
                p.binary_sha256 = Some(format!("sha256:spider-{}-{alloc}", axis.label()));
            }
            rec
        };
        for block in 0..12_u32 {
            let fox_base = TrialBuilder::new("raw", "foxhound", "foxhound", block)
                .campaign("d3-d7-test")
                .commit(crate::common::VERSION_COMMIT)
                .product_version("0.2.0")
                .host_id(&host.host_hard_hash)
                .compile_axis(CompileAxis::Base)
                .guarantee_axis(GuaranteeAxis::Matched)
                .allocator("mimalloc")
                .window_and_wall_ms(120.0, 120.0)
                .verified(100)
                .sum_pss_bytes(45 * 1024 * 1024)
                .build();
            let sp_sys = mk_spider(CompileAxis::Base, "system", block, 150.0);
            planned_blocks.push(fox_base.planned_block_join_key());
            trials.extend([fox_base, sp_sys]);

            let fox_peak = TrialBuilder::new("raw", "foxhound", "foxhound", block)
                .campaign("d3-d7-test")
                .commit(crate::common::VERSION_COMMIT)
                .product_version("0.2.0")
                .host_id(&host.host_hard_hash)
                .compile_axis(CompileAxis::Peak)
                .guarantee_axis(GuaranteeAxis::Matched)
                .allocator("mimalloc")
                .window_and_wall_ms(100.0, 100.0)
                .verified(100)
                .sum_pss_bytes(42 * 1024 * 1024)
                .build();
            let sp_je = mk_spider(CompileAxis::Peak, "jemalloc", block, 110.0);
            let mut sp_mi = mk_spider(CompileAxis::Peak, "mimalloc", block, 90.0);
            if block < 2 {
                // Make spider[mimalloc] infeasible (10/12 < 95%) while spider[jemalloc] stays 12/12 feasible.
                sp_mi.timed_out = true;
                sp_mi.verified_results = 0;
            }
            planned_blocks.push(fox_peak.planned_block_join_key());
            trials.extend([fox_peak, sp_je, sp_mi]);
        }

        let mk_claim = |id: &str, axis: CompileAxis, rival_allocator: &str| PreRegisteredClaim {
            id: Some(id.to_owned()),
            candidate_arm: "foxhound".to_owned(),
            rival_arm: "spider".to_owned(),
            family: "raw".to_owned(),
            compile_axis: axis,
            guarantee_axis: GuaranteeAxis::Matched,
            concurrency: 16,
            primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
            workload_size: None,
            workload_digest: Some("workload-raw-c16".to_owned()),
            lifecycle: Some(LifecycleKind::Warm),
            host_hard_hash: Some(host.host_hard_hash.clone()),
            settings_profile: None,
            candidate_allocator: Some("mimalloc".to_owned()),
            rival_allocator: Some(rival_allocator.to_owned()),
            candidate_build: None,
            rival_build: None,
        };
        let mut manifest = ClaimsManifest {
            claims: vec![
                mk_claim("raw-base-sys", CompileAxis::Base, "system"),
                mk_claim("raw-peak-je", CompileAxis::Peak, "jemalloc"),
                mk_claim("raw-peak-mi", CompileAxis::Peak, "mimalloc"),
            ],
            planned_blocks,
        };
        crate::common::plan_fixture_workloads(&mut trials, &mut manifest);
        let git = crate::common::FakeGitInspector::standard().with_competitor(
            crate::common::VERSION_COMMIT,
            "spider",
            &crate::common::spider_manifest("2.53.9"),
            "Cargo.lock",
            "[[package]]\nname = \"spider\"\nversion = \"2.53.9\"\n",
        );
        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        write_publish_bundle(&run_dir, &repo_root, &git, &["spider"], &trials, &manifest);

        // Edition 1
        let mut req1 = PublishRequest::new(run_dir.clone(), repo_root.clone());
        req1.version = Some("0.2.0".to_owned());
        req1.publish_date = Some(IsoDate::parse("2026-12-13").expect("date"));
        let out1 = publish_run_with_git(&req1, &git).expect("publish edition 1");

        let peak_best = out1
            .summary
            .best_rival_conclusions
            .iter()
            .find(|c| c.compile_axis == CompileAxis::Peak)
            .expect("peak best rival");
        assert_eq!(
            peak_best.best_rival_arm.as_deref(),
            Some("spider[jemalloc]")
        );
        assert_eq!(
            peak_best.eligible_rivals,
            vec!["spider[jemalloc]".to_owned()]
        );
        assert_eq!(
            peak_best.ineligible_rivals,
            vec!["spider[mimalloc]".to_owned()]
        );

        let peak_pareto = out1
            .summary
            .pareto_frontier_conclusions
            .iter()
            .find(|c| c.compile_axis == CompileAxis::Peak)
            .expect("peak pareto");
        assert!(
            peak_pareto
                .frontier_arms
                .iter()
                .all(|a| !peak_pareto.infeasible_arms.contains(a)),
            "frontier_arms and infeasible_arms must never overlap: {peak_pareto:?}"
        );
        assert!(
            peak_pareto
                .infeasible_arms
                .contains(&"spider[mimalloc]".to_owned())
        );

        let report_md =
            std::fs::read_to_string(out1.compare_dir.join("report.md")).expect("report.md");
        assert!(
            report_md.contains(&host.host_hard_hash),
            "report.md must include host_hard_hash"
        );
        assert!(
            report_md.contains(&trials[0].key.workload_digest),
            "report.md must include workload_digest"
        );

        // Edition 2 (D7): same-commit correction_link must persist into summary, report.json, and report.md.
        let mut req2 = PublishRequest::new(run_dir, repo_root);
        req2.version = Some("0.2.0".to_owned());
        req2.publish_date = Some(IsoDate::parse("2026-12-14").expect("date"));
        req2.correction_link = Some("https://github.com/goodfetch/goodfetch/pull/9999".to_owned());
        let out2 = publish_run_with_git(&req2, &git).expect("publish edition 2");
        let corr = out2
            .summary
            .harness_correction
            .as_ref()
            .expect("same-commit correction_link must populate harness_correction");
        assert_eq!(
            corr.link,
            "https://github.com/goodfetch/goodfetch/pull/9999"
        );
        assert_eq!(corr.prior_edition_folder.as_deref(), Some("0.2.0"));
        let report_md2 =
            std::fs::read_to_string(out2.compare_dir.join("report.md")).expect("report2.md");
        assert!(report_md2.contains("## Harness correction"));
        assert!(report_md2.contains("https://github.com/goodfetch/goodfetch/pull/9999"));
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "D8 regression test verifies calibration self-check consistency and require_calibrated strict floor"
    )]
    fn d8_calibration_self_check_consistency_and_require_calibrated_enforces_strict_floor() {
        use goodfetch_bench::calibrate::{
            AA_CALIBRATION_REPLICATES, IntraBinaryAaResult, PlatformPreCheckRecord,
            VarianceDecomposition, run_calibration_self_checks,
        };
        use goodfetch_bench::calibration::{
            MarginConvention, RopeMarginClass, derive_calibration_params,
        };
        use goodfetch_bench::types::{
            ExecutionClass, Metric, OptionalCapabilityState, TransparentHugePagesState,
        };

        // 1. run_calibration_self_checks must never return passed=true when false_positive_rate_ok=false.
        let mut host = crate::common::sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        host.capabilities.core_isolation = goodfetch_bench::types::CoreIsolationMode::Unsupported;
        let unavail = OptionalCapabilityState::Unavailable {
            reason: "test".to_owned(),
        };
        let precheck = PlatformPreCheckRecord {
            cgroup_v2: unavail.clone(),
            allowed_cpus: None,
            psi_cpu_some_avg10: Some(0.0),
            psi_memory_some_avg10: Some(0.0),
            psi_io_some_avg10: Some(0.0),
            tc_netem: unavail.clone(),
            thp_state: TransparentHugePagesState::Madvise,
            valgrind: unavail.clone(),
            samply: unavail.clone(),
            perf_event_paranoid: unavail,
            server_cpu_headroom_percent: Some(95.0),
            host_identity: host,
        };
        let aa = IntraBinaryAaResult {
            blocks: 12,
            alpha: 0.05,
            rope_delta: 0.05,
            margin_convention: MarginConvention::current(),
            pair_log_ratios: vec![0.0; 12],
            observed_standing: StandingVerdict::Inconclusive,
            replicates_tested: AA_CALIBRATION_REPLICATES,
            false_positives: 0,
            equivalent_replicates: 0,
            inconclusive_replicates: AA_CALIBRATION_REPLICATES,
            empirical_false_positive_rate: 0.0,
            false_positive_rate_within_alpha: false,
            zero_false_positives_target_met: false,
            sigma_exec: 0.002,
            invalidated_host_blocks: 0,
        };
        let variance = VarianceDecomposition {
            sigma_exec: 0.002,
            sigma_build: Metric::Measured(0.001),
            sigma_env: 0.001,
            sigma_total: 0.0025,
            envp_padding_bytes: vec![0, 1024, 8192],
            builds_compared: 2,
        };
        let derived_params = derive_calibration_params(
            variance.sigma_exec,
            Some(0.001),
            variance.sigma_env,
            0.05,
            100,
            RopeMarginClass::ThroughputMemoryCost,
        );
        let derived_cfg = calibrated_config(derived_params.blocks.max(12));
        let check = run_calibration_self_checks(
            &precheck,
            &aa,
            &variance,
            &derived_params,
            &derived_cfg,
            ExecutionClass::DevIsolated,
        );
        assert!(!check.false_positive_rate_ok);
        assert!(
            !check.passed,
            "self-check must not return passed=true when false_positive_rate_ok=false: {check:?}"
        );
        assert!(
            !check.failures.is_empty(),
            "self-check failures must be non-empty when false_positive_rate_ok=false"
        );

        // 2. CalibrationConfig::require_calibrated must enforce blocks >= 12 and strict 0/299 A/A evidence.
        let mut low_blocks = calibrated_config(5);
        low_blocks.blocks = 5;
        assert!(
            low_blocks.require_calibrated().is_err(),
            "calibrated config with blocks=5 (< 12) must fail require_calibrated()"
        );

        let mut missing_aa = calibrated_config(12);
        missing_aa.aa_replicates_tested = None;
        assert!(
            missing_aa.require_calibrated().is_err(),
            "calibrated config without aa_replicates_tested >= 299 must fail require_calibrated()"
        );

        let mut nonzero_fp = calibrated_config(12);
        nonzero_fp.aa_false_positives = Some(1);
        assert!(
            nonzero_fp.require_calibrated().is_err(),
            "calibrated config with aa_false_positives > 0 must fail require_calibrated()"
        );

        let mut unmet_flag = calibrated_config(12);
        unmet_flag.aa_zero_false_positives_met = Some(false);
        assert!(
            unmet_flag.require_calibrated().is_err(),
            "calibrated config with aa_zero_false_positives_met != Some(true) must fail require_calibrated()"
        );

        assert!(calibrated_config(12).require_calibrated().is_ok());
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "D9 regression test verifies multi-host manifests, Equivalent completion parity, unbalanced blocks, and resolved_id uniqueness"
    )]
    fn d9_stats_multi_host_equivalent_completion_unbalanced_blocks_and_resolved_id() {
        use goodfetch_bench::stats::{
            PairedStatsConfig, compare_campaign_claims, compare_paired_blocks,
        };

        // 1. Multi-host ClaimsManifest (Claim 1 on host-a, Claim 2 on host-b) must succeed.
        let mut multi_host_trials = Vec::new();
        let mut multi_host_planned = Vec::new();
        for host in ["host-a", "host-b"] {
            for block in 0..12_u32 {
                let fox = TrialBuilder::new("polite", "foxhound", "foxhound", block)
                    .host_id(host)
                    .window_and_wall_ms(100.0, 100.0)
                    .verified(100)
                    .build();
                let crw = TrialBuilder::new("polite", "crawlee-js", "crawlee-js", block)
                    .host_id(host)
                    .window_and_wall_ms(160.0, 160.0)
                    .verified(100)
                    .build();
                multi_host_planned.push(fox.planned_block_join_key());
                multi_host_trials.extend([fox, crw]);
            }
        }
        let mk_host_claim = |host: &str| PreRegisteredClaim {
            id: None,
            candidate_arm: "foxhound".to_owned(),
            rival_arm: "crawlee-js".to_owned(),
            family: "polite".to_owned(),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            concurrency: 16,
            primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
            workload_size: None,
            workload_digest: Some("workload-polite-c16".to_owned()),
            lifecycle: Some(LifecycleKind::Warm),
            host_hard_hash: Some(host.to_owned()),
            settings_profile: None,
            candidate_allocator: None,
            rival_allocator: None,
            candidate_build: None,
            rival_build: None,
        };
        let multi_host_manifest = ClaimsManifest {
            claims: vec![mk_host_claim("host-a"), mk_host_claim("host-b")],
            planned_blocks: multi_host_planned,
        };
        let cfg = PairedStatsConfig::confirmatory("foxhound");
        let standings = compare_campaign_claims(&multi_host_trials, &multi_host_manifest, &cfg)
            .expect("multi-host manifest must evaluate cleanly");
        assert_eq!(standings.len(), 2);
        assert_ne!(standings[0].claim_id, standings[1].claim_id);

        // 2. Equivalent must NEVER be declared when rival fails 6/12 blocks (50% failure rate).
        let mut half_fail_trials = Vec::new();
        for block in 0..12_u32 {
            let fox = TrialBuilder::new("polite", "foxhound", "foxhound", block)
                .window_and_wall_ms(100.0, 100.0)
                .verified(100)
                .build();
            let mut crw = TrialBuilder::new("polite", "crawlee-js", "crawlee-js", block)
                .window_and_wall_ms(100.0, 100.0)
                .verified(100)
                .build();
            if block >= 6 {
                crw.timed_out = true;
                crw.verified_results = 0;
            }
            half_fail_trials.extend([fox, crw]);
        }
        let half_fail_res = compare_paired_blocks(&half_fail_trials, &cfg);
        assert_eq!(half_fail_res.len(), 1);
        assert_eq!(
            half_fail_res[0].verdict,
            StandingVerdict::Unreliable,
            "12/12 candidate vs 6/12 rival must never be declared Equivalent: {:?}",
            half_fail_res[0]
        );

        // 3. Unbalanced blocks (rival drops blocks 6..12) must NOT silently intersect to B=6.
        let mut unbalanced_trials = Vec::new();
        for block in 0..12_u32 {
            unbalanced_trials.push(
                TrialBuilder::new("polite", "foxhound", "foxhound", block)
                    .window_and_wall_ms(100.0, 100.0)
                    .verified(100)
                    .build(),
            );
            if block < 6 {
                unbalanced_trials.push(
                    TrialBuilder::new("polite", "crawlee-js", "crawlee-js", block)
                        .window_and_wall_ms(100.0, 100.0)
                        .verified(100)
                        .build(),
                );
            }
        }
        let unbal_res = compare_paired_blocks(&unbalanced_trials, &cfg);
        assert_eq!(unbal_res.len(), 1);
        assert_eq!(
            unbal_res[0].blocks_total, 12,
            "unbalanced dropped rival blocks must not silently shrink blocks_total: {:?}",
            unbal_res[0]
        );
        assert_eq!(unbal_res[0].candidate_blocks_ok, 12);
        assert_eq!(unbal_res[0].rival_blocks_ok, 6);
        assert_eq!(unbal_res[0].verdict, StandingVerdict::Invalidated);

        // 4. resolved_id() must distinguish workload_digest, host_hard_hash, allocators, builds, and primary_metric.
        let base_claim = mk_host_claim("host-a");
        let mut diff_digest = base_claim.clone();
        diff_digest.workload_digest = Some("workload-other".to_owned());
        let mut diff_host = base_claim.clone();
        diff_host.host_hard_hash = Some("host-b".to_owned());
        let mut diff_calloc = base_claim.clone();
        diff_calloc.candidate_allocator = Some("mimalloc".to_owned());
        let mut diff_cand_build = base_claim.clone();
        diff_cand_build.candidate_build = Some("v0.2.0".to_owned());
        let mut diff_rival_build = base_claim.clone();
        diff_rival_build.rival_build = Some("3.18.2".to_owned());
        let mut diff_metric = base_claim.clone();
        diff_metric.primary_metric = PrimaryMetric::PeakMemoryBytes;

        let ids: std::collections::BTreeSet<String> = [
            base_claim.resolved_id(),
            diff_digest.resolved_id(),
            diff_host.resolved_id(),
            diff_calloc.resolved_id(),
            diff_cand_build.resolved_id(),
            diff_rival_build.resolved_id(),
            diff_metric.resolved_id(),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            ids.len(),
            7,
            "resolved_id() collided across distinct claim dimensions: {ids:?}"
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "D6 regression test verifies Spider build_variants resolution and baseline-0 merged claims_manifest pass-through"
    )]
    fn d6_compare_resolves_spider_build_variants_and_baseline_0_preserves_claims_manifest() {
        use goodfetch_bench::baseline::{
            build_baseline_0_release_gate_input, merge_baseline_0_claims_manifests,
        };
        use goodfetch_bench::compare::selected_axis_pairs;
        use goodfetch_bench::competitor::{
            default_registry_dir, default_workspace_root, load_competitor_dir,
        };
        use goodfetch_bench::stats::audit_spider_http_claims_primary;
        use goodfetch_bench::types::ExecutionClass;
        use goodfetch_bench::views::audit_trials_provenance;

        // 1. Live Spider manifest expanded through CompetitorManifest::resolve_cell_profiles
        // across the default 3-cell matrix satisfies BOTH provenance and primary-allocator audits
        // for pure crawl (`raw`) AND parse/extract (`handled`).
        let ws = default_workspace_root();
        let spider =
            load_competitor_dir(&default_registry_dir(&ws).join("spider"), &ws).expect("spider");
        let axes = selected_axis_pairs(false);
        assert_eq!(axes.len(), 3);

        let mut trials = Vec::new();
        let mut claims_by_profile = Vec::new();
        for (profile_idx, scenario) in ["raw", "handled"].into_iter().enumerate() {
            let mut profile_claims = Vec::new();
            let mut profile_planned = Vec::new();
            for &(compile, guarantee) in &axes {
                let has_base = axes.contains(&(CompileAxis::Base, guarantee));
                let spider_profiles = spider
                    .manifest
                    .resolve_cell_profiles(compile, guarantee, has_base);
                if compile == CompileAxis::Base && guarantee == GuaranteeAxis::Matched {
                    assert_eq!(
                        spider_profiles
                            .iter()
                            .map(|p| p.allocator.as_str())
                            .collect::<Vec<_>>(),
                        vec!["system"]
                    );
                } else if compile == CompileAxis::Peak && guarantee == GuaranteeAxis::Matched {
                    assert_eq!(
                        spider_profiles
                            .iter()
                            .map(|p| p.allocator.as_str())
                            .collect::<Vec<_>>(),
                        vec!["jemalloc", "mimalloc"]
                    );
                } else if compile == CompileAxis::Peak && guarantee == GuaranteeAxis::Default {
                    assert_eq!(
                        spider_profiles
                            .iter()
                            .map(|p| p.allocator.as_str())
                            .collect::<Vec<_>>(),
                        vec!["system", "jemalloc", "mimalloc"]
                    );
                    // Resolve all builds, then register only Matched comparisons.
                    continue;
                }
                let digest = format!("workload-{scenario}-{}", guarantee.label());
                let cand_alloc = "mimalloc";
                for sp in &spider_profiles {
                    profile_claims.push(PreRegisteredClaim {
                        id: None,
                        candidate_arm: "foxhound".to_owned(),
                        rival_arm: "spider".to_owned(),
                        family: scenario.to_owned(),
                        compile_axis: compile,
                        guarantee_axis: guarantee,
                        concurrency: 4,
                        primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                        workload_size: Some(10),
                        workload_digest: Some(digest.clone()),
                        lifecycle: Some(LifecycleKind::Warm),
                        host_hard_hash: Some("ccx53-quiet".to_owned()),
                        settings_profile: Some(guarantee.label().to_owned()),
                        candidate_allocator: Some(cand_alloc.to_owned()),
                        rival_allocator: Some(sp.allocator.clone()),
                        candidate_build: None,
                        rival_build: None,
                    });
                }
                for block in 0..12_u32 {
                    let fox = TrialBuilder::new(scenario, "foxhound", "foxhound", block)
                        .campaign(&format!("baseline-0-p{profile_idx}"))
                        .concurrency(4)
                        .compile_axis(compile)
                        .guarantee_axis(guarantee)
                        .workload_size(10)
                        .workload_digest(&digest)
                        .settings_profile(guarantee.label())
                        .allocator(cand_alloc)
                        .window_and_wall_ms(100.0, 100.0)
                        .verified(10)
                        .build();
                    profile_planned.push(fox.planned_block_join_key());
                    trials.push(fox);
                    for sp in &spider_profiles {
                        let mut spi = TrialBuilder::new(scenario, "spider", "spider", block)
                            .campaign(&format!("baseline-0-p{profile_idx}"))
                            .concurrency(4)
                            .compile_axis(compile)
                            .guarantee_axis(guarantee)
                            .workload_size(10)
                            .workload_digest(&digest)
                            .settings_profile(guarantee.label())
                            .allocator(&sp.allocator)
                            .window_and_wall_ms(140.0, 140.0)
                            .verified(10)
                            .build();
                        if let Some(p) = spi.provenance.as_mut() {
                            p.binary_sha256 = Some(format!(
                                "sha256:spider-{}-{}",
                                compile.label(),
                                sp.allocator
                            ));
                        }
                        trials.push(spi);
                    }
                }
            }
            claims_by_profile.push(ClaimsManifest {
                claims: profile_claims,
                planned_blocks: profile_planned,
            });
        }
        // Add required collie browser trials so baseline-0 release-gate has full product coverage.
        for block in 0..12_u32 {
            trials.push(
                TrialBuilder::new("browser", "collie", "collie", block)
                    .campaign("baseline-0-p0")
                    .concurrency(1)
                    .compile_axis(CompileAxis::Peak)
                    .guarantee_axis(GuaranteeAxis::Matched)
                    .workload_size(1)
                    .workload_digest("workload-browser-matched")
                    .settings_profile("matched")
                    .allocator("mimalloc")
                    .window_and_wall_ms(200.0, 200.0)
                    .verified(1)
                    .build(),
            );
        }

        let mut merged_manifest =
            merge_baseline_0_claims_manifests(claims_by_profile).expect("merged manifest");
        crate::common::plan_fixture_workloads(&mut trials, &mut merged_manifest);
        let prov_audit = audit_trials_provenance(&trials, ExecutionClass::StrictExclusive);
        assert!(
            prov_audit.claim_eligible,
            "Spider build_variants trials must satisfy provenance audit: {:?}",
            prov_audit.violations
        );
        assert_eq!(
            audit_spider_http_claims_primary(&merged_manifest),
            Vec::new(),
            "Spider build_variants claims must satisfy primary-allocator audit"
        );

        let req_fams = BTreeMap::from([
            ("collie".to_owned(), vec!["browser".to_owned()]),
            ("foxhound".to_owned(), vec!["raw".to_owned()]),
        ]);
        // Without claims_manifest (old live baseline-0 bug), release-gate fails with missing_claims_manifest.
        let gate_without = evaluate_fixture_input(
            &build_baseline_0_release_gate_input(
                "0.1.0",
                req_fams.clone(),
                trials.clone(),
                None,
                ComputeRateCard::default_public(),
                calibrated_config(12),
            ),
            ReleaseGateMode::Release,
        );
        assert_eq!(
            gate_without.decision,
            ReleaseGateDecisionKind::InsufficientData
        );
        assert!(
            gate_without
                .blocking_reasons
                .iter()
                .any(|b| b.kind == "missing_claims_manifest")
        );

        // With merged claims_manifest preserved by baseline-0, release-gate passes cleanly.
        let gate_with = evaluate_fixture_input(
            &build_baseline_0_release_gate_input(
                "0.1.0",
                req_fams,
                trials,
                Some(merged_manifest),
                ComputeRateCard::default_public(),
                calibrated_config(12),
            ),
            ReleaseGateMode::Release,
        );
        assert_eq!(
            gate_with.decision,
            ReleaseGateDecisionKind::Pass,
            "live baseline-0 with merged claims_manifest must pass release-gate, got {:?}",
            gate_with.blocking_reasons
        );
    }
}

mod round2_disproval_regressions {
    use crate::common::TrialBuilder;
    use goodfetch_bench::competitor::CompileAxis;
    use goodfetch_bench::types::{ExecutionClass, ProvenanceViolationKind};
    use goodfetch_bench::views::audit_trials_provenance;

    #[test]
    fn r1_shared_binary_same_axis_first_party_passes_while_cross_axis_mixed_and_trailing_fail() {
        // 1. First-party sibling arms sharing one shipped binary on the same compile axis pass.
        let mut fox = TrialBuilder::new("raw", "foxhound", "foxhound", 0)
            .compile_axis(CompileAxis::Base)
            .build();
        let mut collie = TrialBuilder::new("browser", "collie", "collie", 0)
            .compile_axis(CompileAxis::Base)
            .build();
        let mut guard_off = TrialBuilder::new("collie", "collie", "collie-guard-off", 0)
            .compile_axis(CompileAxis::Base)
            .build();
        for rec in [&mut fox, &mut collie, &mut guard_off] {
            let prov = rec.provenance.as_mut().expect("prov");
            prov.binary_sha256 = Some("sha256:shipped-base-bin".to_owned());
            prov.declared_shared_binary = true;
            prov.declared_guarantees.clear();
        }
        let ok_audit = audit_trials_provenance(
            &[fox.clone(), collie.clone(), guard_off],
            ExecutionClass::StrictExclusive,
        );
        assert!(
            ok_audit.claim_eligible && ok_audit.violations.is_empty(),
            "first-party sibling arms sharing one Base binary must pass: {:?}",
            ok_audit.violations
        );

        // 2. Cross-axis (Base vs Peak) reuse fails closed even when both declare shared binary.
        let mut peak_fox = fox.clone();
        peak_fox.key.compile_axis = CompileAxis::Peak;
        peak_fox.key.attempt_id = "peak-reuse".to_owned();
        let cross_axis =
            audit_trials_provenance(&[fox.clone(), peak_fox], ExecutionClass::StrictExclusive);
        assert!(
            !cross_axis.claim_eligible
                && cross_axis
                    .violations
                    .iter()
                    .any(|v| v.kind == ProvenanceViolationKind::UndeclaredBinaryReuse),
            "Base and Peak sharing identical binary must fail even with bilateral declared_shared_binary: {:?}",
            cross_axis.violations
        );

        // 3. First-party and rival sharing identical binary on same axis fails closed.
        let mut rival = TrialBuilder::new("raw", "foxhound", "scrapy", 0)
            .compile_axis(CompileAxis::Base)
            .build();
        let rival_prov = rival.provenance.as_mut().expect("prov");
        rival_prov.binary_sha256 = Some("sha256:shipped-base-bin".to_owned());
        rival_prov.declared_shared_binary = true;
        rival_prov.declared_guarantees.clear();
        let mixed = audit_trials_provenance(&[fox.clone(), rival], ExecutionClass::StrictExclusive);
        assert!(
            !mixed.claim_eligible
                && mixed
                    .violations
                    .iter()
                    .any(|v| v.kind == ProvenanceViolationKind::UndeclaredBinaryReuse),
            "first-party and rival sharing identical binary must fail closed: {:?}",
            mixed.violations
        );

        // 4. Trailing undeclared trial from the first arm after sharing fails closed.
        let mut trailing_undeclared = fox.clone();
        trailing_undeclared.key.attempt_id = "block-1".to_owned();
        trailing_undeclared.key.block = 1;
        trailing_undeclared
            .provenance
            .as_mut()
            .expect("prov")
            .declared_shared_binary = false;
        let trailing = audit_trials_provenance(
            &[fox, collie, trailing_undeclared],
            ExecutionClass::StrictExclusive,
        );
        assert!(
            !trailing.claim_eligible
                && trailing
                    .violations
                    .iter()
                    .any(|v| v.kind == ProvenanceViolationKind::UndeclaredBinaryReuse),
            "trailing undeclared trial after binary sharing must fail closed: {:?}",
            trailing.violations
        );
    }

    #[test]
    fn r3_core_competitor_manifests_match_declared_guarantees_on_paired_scenarios() {
        use goodfetch_bench::competitor::{
            CompetitorTier, GuaranteeAxis, default_registry_dir, default_workspace_root,
            discover_competitors,
        };
        use std::collections::BTreeSet;

        let ws = default_workspace_root();
        let all = discover_competitors(&default_registry_dir(&ws), &ws)
            .expect("discover committed competitors");
        let core: Vec<_> = all
            .into_iter()
            .filter(|c| c.manifest.tier == CompetitorTier::Core)
            .collect();
        assert!(
            !core.is_empty(),
            "expected committed core competitors in registry"
        );

        for scenario in [
            "raw",
            "polite",
            "realistic",
            "handled",
            "browser",
            "collie",
            "rendered",
        ] {
            let supporting: Vec<(&str, BTreeSet<String>)> = core
                .iter()
                .filter_map(|comp| {
                    let cap = comp.manifest.scenarios.get(scenario)?;
                    cap.supported.then(|| {
                        let set: BTreeSet<String> = cap
                            .guarantees
                            .iter()
                            .map(|g| g.label().to_owned())
                            .collect();
                        (comp.manifest.name.as_str(), set)
                    })
                })
                .collect();
            assert!(
                supporting.len() >= 2,
                "expected at least 2 core competitors supporting `{scenario}`, got {supporting:?}"
            );
            let (first_arm, first_set) = &supporting[0];
            assert!(
                !first_set.is_empty(),
                "core scenario `{scenario}` arm `{first_arm}` must declare non-empty guarantees"
            );
            for (arm, set) in &supporting[1..] {
                assert_eq!(
                    set, first_set,
                    "core scenario `{scenario}` declared guarantee mismatch between `{first_arm}` and `{arm}`"
                );
            }
        }

        // End-to-end provenance parity across all core browser competitors under Matched.
        let browser_trials: Vec<_> = core
            .iter()
            .filter_map(|comp| {
                let cap = comp.manifest.scenarios.get("browser")?;
                if !cap.supported {
                    return None;
                }
                let mut rec = TrialBuilder::new("browser", "collie", &comp.manifest.name, 0)
                    .compile_axis(CompileAxis::Base)
                    .guarantee_axis(GuaranteeAxis::Matched)
                    .build();
                let prov = rec.provenance.as_mut().expect("prov");
                prov.declared_guarantees = cap
                    .guarantees
                    .iter()
                    .map(|g| g.label().to_owned())
                    .collect();
                Some(rec)
            })
            .collect();
        assert_eq!(
            browser_trials.len(),
            3,
            "expected collie, playwright, and puppeteer-stagehand on core browser scenario"
        );
        let audit = audit_trials_provenance(&browser_trials, ExecutionClass::StrictExclusive);
        assert!(
            audit.claim_eligible && audit.violations.is_empty(),
            "core browser competitors under Matched must pass provenance guarantee parity: {:?}",
            audit.violations
        );
    }
}
