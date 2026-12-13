//! Synthetic NDJSON verification suites for ADR 0025 3+1 views, compute-density
//! economics, paired-block statistics, invalidation propagation, non-destructive
//! interleaved `--redo`, and fail-closed `release-gate` (spec #4144, ticket #4173).

use std::collections::BTreeMap;

use goodfetch_bench::calibration::{
    CalibrationConfig, load_builtin_calibration, save_calibration_to_path,
};
use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use goodfetch_bench::open_loop::histogram::{
    DEFAULT_HIGHEST_NS, DEFAULT_LOWEST_NS, DEFAULT_SIGFIGS, HdrHistogram,
};
use goodfetch_bench::release_gate::{
    RegressionWaiver, ReleaseGateDecisionKind, ReleaseGateInput, ReleaseGateMode,
    evaluate_release_gate_input, evaluate_release_gate_path,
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
            commit: "deadbeef".to_owned(),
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
        provenance: None,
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
        (pv.view1_raw.throughput_verified_per_sec - 2.0).abs() < 1e-9,
        "expected 2.0/s, got {}",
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
        (sv.view1_raw.throughput_verified_per_sec - 1.0).abs() < 1e-9,
        "expected 1.0/s, got {}",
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
    assert!((res_partial[0].candidate_completion_rate - 5.0 / 6.0).abs() < 1e-9);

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
    let good_redo = vec![
        make_trial("raw", "foxhound", "foxhound", 4, 0, "t1", 500.0, 500.0, 100),
        make_trial("raw", "spider", "spider", 4, 0, "t1", 1000.0, 1000.0, 100),
    ];
    assert!(
        apply_interleaved_redo(&orig, &good_redo, "2026-11-30T16:00:00Z", 99, None).is_err(),
        "--redo without typed reason must fail closed"
    );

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
    let missing =
        evaluate_release_gate_path(&tmp.path().join("nope.json"), ReleaseGateMode::Release);
    assert_eq!(missing.decision, ReleaseGateDecisionKind::InsufficientData);
    assert_eq!(missing.decision.exit_code(), 75);

    // 2. Empty directory -> InsufficientData (fixing P0 bug A).
    let empty_dir = evaluate_release_gate_path(tmp.path(), ReleaseGateMode::Release);
    assert_eq!(
        empty_dir.decision,
        ReleaseGateDecisionKind::InsufficientData
    );

    // 3. Empty candidate_trials -> InsufficientData.
    let mut calibrated_fixture = load_builtin_calibration();
    calibrated_fixture.calibrated = true;
    "synthetic-calibrated-test".clone_into(&mut calibrated_fixture.source);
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
    let empty_res = evaluate_release_gate_input(&empty_input, ReleaseGateMode::Release);
    assert_eq!(
        empty_res.decision,
        ReleaseGateDecisionKind::InsufficientData
    );

    // 4. Complete valid input for BOTH collie and foxhound (6 blocks each) -> Pass (exit 0).
    let mut valid_trials = Vec::new();
    for block in 0..6_u32 {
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
    let pass_res = evaluate_release_gate_input(&full_input, ReleaseGateMode::Release);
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
    let inv_res = evaluate_release_gate_input(&bad_inv, ReleaseGateMode::Release);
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

    let res = evaluate_release_gate_path(&partial, ReleaseGateMode::Release);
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
    for block in 0..6_u32 {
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
    let res = evaluate_release_gate_input(&input, ReleaseGateMode::Release);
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
    let explicit_res = evaluate_release_gate_input(&input, ReleaseGateMode::Release);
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
    let path_uncal = evaluate_release_gate_path(&gate_json, ReleaseGateMode::Release);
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

    let mut calibrated = uncalibrated;
    calibrated.calibrated = true;
    "ccx53-calibrated".clone_into(&mut calibrated.source);
    let cal_path = tmp.path().join("cal.toml");
    save_calibration_to_path(&cal_path, &calibrated).expect("write cal.toml");
    input.calibration_path = Some(cal_path);
    let gate_cal_json = tmp.path().join("gate-cal.json");
    std::fs::write(
        &gate_cal_json,
        serde_json::to_string_pretty(&input).expect("serialize gate-cal"),
    )
    .expect("write gate-cal.json");
    let path_cal = evaluate_release_gate_path(&gate_cal_json, ReleaseGateMode::Release);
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
            "adblock_callgrind_tolerance_pct": 1.0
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
    let uncal_res = evaluate_release_gate_path(&uncal_summary, ReleaseGateMode::Release);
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
    let cal_res = evaluate_release_gate_path(&cal_summary, ReleaseGateMode::Release);
    assert_eq!(
        cal_res.decision,
        ReleaseGateDecisionKind::Pass,
        "expected calibrated summary gate to pass, got {:?}",
        cal_res.blocking_reasons
    );
}

fn calibrated_test_config() -> CalibrationConfig {
    let mut cfg = load_builtin_calibration();
    cfg.calibrated = true;
    "ccx53-test-calibrated".clone_into(&mut cfg.source);
    cfg
}

fn cross_campaign_regression_gate_input() -> ReleaseGateInput {
    let mut cand_trials = Vec::new();
    let mut prev_trials = Vec::new();
    for block in 0..8_u32 {
        let mut c_collie = make_trial(
            "browser", "collie", "collie", 1, block, "t1", 500.0, 500.0, 10,
        );
        "rc-0.2.0".clone_into(&mut c_collie.key.campaign);
        let mut p_collie = make_trial(
            "browser", "collie", "collie", 1, block, "t1", 500.0, 500.0, 10,
        );
        "rc-0.1.0".clone_into(&mut p_collie.key.campaign);

        // Candidate foxhound regresses 2x vs previous release (wall 1000ms vs 500ms -> half throughput).
        let mut c_fox = make_trial(
            "raw", "foxhound", "foxhound", 4, block, "t1", 1000.0, 1000.0, 100,
        );
        "rc-0.2.0".clone_into(&mut c_fox.key.campaign);
        let mut p_fox = make_trial(
            "raw", "foxhound", "foxhound", 4, block, "t1", 500.0, 500.0, 100,
        );
        "rc-0.1.0".clone_into(&mut p_fox.key.campaign);

        cand_trials.push(c_collie);
        cand_trials.push(c_fox);
        prev_trials.push(p_collie);
        prev_trials.push(p_fox);
    }

    ReleaseGateInput {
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
            planned_blocks: Vec::new(),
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
    }
}

#[test]
fn release_gate_previous_pairing_fails_closed_on_cross_campaign_regression_mismatched_host_and_missing_pairs()
 {
    // 1. Cross-campaign @previous with IDENTICAL HostIdentityHard SHA-256 pairs cleanly
    // and catches a candidate regression instead of silently passing.
    let base_input = cross_campaign_regression_gate_input();
    let reg_res = evaluate_release_gate_input(&base_input, ReleaseGateMode::Release);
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
    let host_res = evaluate_release_gate_input(&bad_host_input, ReleaseGateMode::Release);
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
    let pair_res = evaluate_release_gate_input(&missing_pair_input, ReleaseGateMode::Release);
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
    let expired_res = evaluate_release_gate_input(&expired_waiver_input, ReleaseGateMode::Release);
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
    let waived_res = evaluate_release_gate_input(&waived_input, ReleaseGateMode::Release);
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
    for block in 0..8_u32 {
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
    same_campaign_input.candidate_trials = interleaved_trials;
    same_campaign_input.previous_release_trials = Vec::new();
    let same_campaign_res =
        evaluate_release_gate_input(&same_campaign_input, ReleaseGateMode::Release);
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
    let res = evaluate_release_gate_path(&path, ReleaseGateMode::Release);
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
    let waived_res = evaluate_release_gate_path(&waived_path, ReleaseGateMode::Release);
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
    let expired_res = evaluate_release_gate_path(&expired_path, ReleaseGateMode::Release);
    assert_eq!(expired_res.decision, ReleaseGateDecisionKind::Block);

    // 2. Behind-competitor rows must NEVER copy StandingComparison::reason into measured_cause.
    let mut trials = Vec::new();
    for block in 0..8_u32 {
        trials.push(make_trial(
            "browser", "collie", "collie", 1, block, "t1", 500.0, 500.0, 10,
        ));
        trials.push(make_trial(
            "raw", "foxhound", "foxhound", 4, block, "t1", 1000.0, 1000.0, 100,
        ));
        trials.push(make_trial(
            "raw", "spider", "spider", 4, block, "t1", 400.0, 400.0, 100,
        ));
    }
    let input = ReleaseGateInput {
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
                id: Some("foxhound-vs-spider-raw".to_owned()),
                candidate_arm: "foxhound".to_owned(),
                rival_arm: "spider".to_owned(),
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
            planned_blocks: Vec::new(),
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
    };
    let decision = evaluate_release_gate_input(&input, ReleaseGateMode::Release);
    assert_eq!(decision.decision, ReleaseGateDecisionKind::Pass);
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
        .find(|s| s.rival_arm == "spider")
        .expect("spider standing");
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
    let mut trials = Vec::new();
    for block in 0..8_u32 {
        // Both required products share the same (campaign, family, host, lifecycle, workload, axes, concurrency) cell.
        // Neither regresses vs its own @previous, but foxhound is 5x faster than collie.
        trials.push(make_trial(
            "browser", "collie", "collie", 1, block, "t1", 500.0, 500.0, 10,
        ));
        trials.push(make_trial(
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
        trials.push(make_trial(
            "browser", "foxhound", "foxhound", 1, block, "t1", 100.0, 100.0, 10,
        ));
        trials.push(make_trial(
            "browser",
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
    // Expected pairs: collie vs collie@previous, collie vs foxhound, foxhound vs foxhound@previous, foxhound vs collie.
    assert_eq!(
        standings.len(),
        4,
        "foreign @previous arms must not inflate Holm-Bonferroni family size m"
    );

    let input = ReleaseGateInput {
        candidate_version: "0.2.0-rc.1".to_owned(),
        required_products: vec!["collie".to_owned(), "foxhound".to_owned()],
        required_families: BTreeMap::from([
            ("collie".to_owned(), vec!["browser".to_owned()]),
            ("foxhound".to_owned(), vec!["browser".to_owned()]),
        ]),
        candidate_trials: trials,
        candidate_trials_path: None,
        previous_release_trials: Vec::new(),
        previous_release_trials_path: None,
        claims: vec!["collie:browser".to_owned(), "foxhound:browser".to_owned()],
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
                    id: Some("foxhound-vs-prev-browser".to_owned()),
                    candidate_arm: "foxhound".to_owned(),
                    rival_arm: "foxhound@previous".to_owned(),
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
            ],
            planned_blocks: Vec::new(),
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
    };
    let decision = evaluate_release_gate_input(&input, ReleaseGateMode::Release);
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
    for block in 0..8_u32 {
        // Required collie:browser cell (fully paired).
        let mut c_collie = make_trial(
            "browser", "collie", "collie", 1, block, "t1", 500.0, 500.0, 10,
        );
        "rc-0.2.0".clone_into(&mut c_collie.key.campaign);
        let mut p_collie = make_trial(
            "browser", "collie", "collie", 1, block, "t1", 500.0, 500.0, 10,
        );
        "rc-0.1.0".clone_into(&mut p_collie.key.campaign);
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
        "rc-0.1.0".clone_into(&mut p_fox_a.key.campaign);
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
        let mut c_spider = make_trial("raw", "spider", "spider", 1, block, "t1", 500.0, 500.0, 100);
        "rc-0.2.0".clone_into(&mut c_spider.key.campaign);
        cand_trials.push(c_spider);
    }

    let mut input = ReleaseGateInput {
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
                    id: Some("foxhound-vs-spider-raw-c1".to_owned()),
                    candidate_arm: "foxhound".to_owned(),
                    rival_arm: "spider".to_owned(),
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
            planned_blocks: Vec::new(),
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
    };

    let missing_res = evaluate_release_gate_input(&input, ReleaseGateMode::Release);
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
            .all(|r| r.product != "spider"),
        "competitor arms without @previous must never be flagged: {:?}",
        missing_res.blocking_reasons
    );

    // Once Cell B's @previous blocks are supplied (competitor spider still has none), gate passes.
    for block in 0..8_u32 {
        let mut p_fox_b = make_trial(
            "raw", "foxhound", "foxhound", 4, block, "t1", 500.0, 500.0, 100,
        );
        "rc-0.1.0".clone_into(&mut p_fox_b.key.campaign);
        p_fox_b.key.compile_axis = CompileAxis::Peak;
        input.previous_release_trials.push(p_fox_b);
    }
    let covered_res = evaluate_release_gate_input(&input, ReleaseGateMode::Release);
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

    let early_res = evaluate_release_gate_input(&input, ReleaseGateMode::Release);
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
    let active_res = evaluate_release_gate_input(&input, ReleaseGateMode::Release);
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
    let decision = evaluate_release_gate_input(&input, ReleaseGateMode::PatchCorrectnessOnly);
    assert_eq!(
        decision.decision,
        ReleaseGateDecisionKind::Pass,
        "positive action witness should pass: {:?}",
        decision.blocking_reasons
    );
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
    let decision = evaluate_release_gate_input(&input, ReleaseGateMode::PatchCorrectnessOnly);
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
    let decision = evaluate_release_gate_input(&input, ReleaseGateMode::PatchCorrectnessOnly);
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
    let decision = evaluate_release_gate_input(&input, ReleaseGateMode::PatchCorrectnessOnly);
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

mod recompute_claims_4787 {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    use goodfetch_bench::calibration::{load_builtin_calibration, save_calibration_to_path};
    use goodfetch_bench::compare::{
        COMPETITIVE_REPORT_SCHEMA_VERSION, CompetitiveReport, TargetsSummary,
    };
    use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
    use goodfetch_bench::identity::{HostIdentity, HostIdentityBuildParams, HostSystemMetadata};
    use goodfetch_bench::publish::{
        GitInspector, IsoDate, PublishError, PublishRequest, PublishVersion, PublishedClaim,
        REVIEW_WINDOWS_REL_PATH, compute_config_digest_from_parts, publish_run_with_git,
    };
    use goodfetch_bench::release_gate::{
        ReleaseGateDecisionKind, ReleaseGateInput, ReleaseGateMode, evaluate_release_gate_input,
        evaluate_release_gate_path,
    };
    use goodfetch_bench::stats::{
        ClaimsManifest, PairedStatsConfig, PairingError, PreRegisteredClaim, PrimaryMetric,
        StandingVerdict, compare_campaign_claims,
    };
    use goodfetch_bench::trial_schema::{
        InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, Layer3TrialRecord, PairingKey,
        PlannedBlockJoinKey, serialize_ndjson,
    };
    use goodfetch_bench::types::{
        CoreIsolationMode, CpuUsage, ExecutionClass, HostCapabilities, MemorySample, Metric,
        NetworkLatencyProfile, NetworkShaperMode, OptimizationFlag, OptionalCapabilities,
        OptionalCapabilityState, PageCacheMode, PgoDisclosure, ProcessTreeUsage,
        TransparentHugePagesState, WitnessEligibility,
    };
    use goodfetch_bench::views::{ComputeRateCard, build_views};
    use tempfile::TempDir;

    const COMMIT_SHA: &str = "1111111111111111111111111111111111111111";

    #[derive(Default)]
    struct FakeGit {
        version_commits: BTreeMap<String, String>,
        files: BTreeMap<(String, String), String>,
        main_commits: BTreeSet<String>,
    }

    impl FakeGit {
        fn new_with_spider(commit: &str) -> Self {
            let mut git = Self::default();
            git.version_commits
                .insert("0.2.0".to_owned(), commit.to_owned());
            git.main_commits.insert(commit.to_owned());
            let spider_toml = r#"name = "spider"
display_name = "Spider"
ecosystem = "rust"
tier = "core"
version = "2.53.9"
lockfile = "Cargo.lock"
license = "MIT"
homepage = "https://github.com/spider-rs/spider"
lifecycles = ["cold", "warm"]
"#;
            let spider_lock = "[[package]]\nname = \"spider\"\nversion = \"2.53.9\"\n";
            git.files.insert(
                (
                    commit.to_owned(),
                    "goodfetch-bench/competitors/spider/competitor.toml".to_owned(),
                ),
                spider_toml.to_owned(),
            );
            git.files.insert(
                (
                    commit.to_owned(),
                    "goodfetch-bench/competitors/spider/Cargo.lock".to_owned(),
                ),
                spider_lock.to_owned(),
            );
            git
        }
    }

    impl GitInspector for FakeGit {
        fn version_commit(
            &self,
            _repo_root: &Path,
            version: &PublishVersion,
        ) -> Result<String, PublishError> {
            self.version_commits
                .get(version.as_str())
                .cloned()
                .ok_or_else(|| PublishError::GitError {
                    detail: format!("unknown fake version v{version}"),
                })
        }

        fn diff_files(
            &self,
            _repo_root: &Path,
            _from_commit: &str,
            _to_commit: &str,
        ) -> Result<Vec<String>, PublishError> {
            Ok(Vec::new())
        }

        fn is_on_main(&self, _repo_root: &Path, commit: &str) -> Result<bool, PublishError> {
            Ok(self.main_commits.contains(commit))
        }

        fn file_at_commit(
            &self,
            _repo_root: &Path,
            commit: &str,
            rel_path: &str,
        ) -> Result<Option<String>, PublishError> {
            Ok(self
                .files
                .get(&(commit.to_owned(), rel_path.to_owned()))
                .cloned())
        }

        fn list_dir_at_commit(
            &self,
            _repo_root: &Path,
            commit: &str,
            rel_dir: &str,
        ) -> Result<Vec<String>, PublishError> {
            let prefix = format!("{rel_dir}/");
            let mut out: Vec<String> = self
                .files
                .keys()
                .filter(|(c, p)| c == commit && p.starts_with(&prefix))
                .map(|(_, p)| p.clone())
                .collect();
            out.sort();
            Ok(out)
        }

        fn dirty_files(&self, _repo_root: &Path) -> Result<Vec<String>, PublishError> {
            Ok(Vec::new())
        }
    }

    fn sample_host() -> HostIdentity {
        let mut pinned = BTreeMap::new();
        pinned.insert("foxhound".to_owned(), "0.2.0".to_owned());
        pinned.insert("spider".to_owned(), "2.53.9".to_owned());
        let unavailable = || OptionalCapabilityState::Unavailable {
            reason: "synthetic test host".to_owned(),
        };
        HostIdentity::from_parts(
            HostSystemMetadata {
                hardware: "Hetzner CCX53".to_owned(),
                os: "Ubuntu 24.04 LTS".to_owned(),
                kernel: "6.8.0-49-generic".to_owned(),
                arch: "x86_64".to_owned(),
                cpu_model: "AMD EPYC 9654".to_owned(),
                cpu_stepping: Some("1".to_owned()),
                cpu_microcode: Some("0xa101144".to_owned()),
                logical_cpus: 32,
                physical_memory_bytes: Some(128 * 1024 * 1024 * 1024),
                smt_enabled: Some(true),
                numa_nodes: Some(1),
                cpu_governor: Some("performance".to_owned()),
                turbo_enabled: Some(false),
                hostname: Some("ccx53-4749-test".to_owned()),
                captured_at: Some("2026-12-12T12:00:00Z".to_owned()),
                transient_notes: BTreeMap::new(),
            },
            HostCapabilities {
                os: "linux".to_owned(),
                core_isolation: CoreIsolationMode::LinuxCgroupCpuset,
                can_evict_executable_page_cache: true,
                can_use_tc_netem: false,
                supports_uncached_data_reads: true,
                optional: OptionalCapabilities {
                    perf_event_paranoid: unavailable(),
                    cgroup_v2: unavailable(),
                    tc_netem: unavailable(),
                    valgrind: unavailable(),
                    samply: unavailable(),
                },
            },
            TransparentHugePagesState::Madvise,
            HostIdentityBuildParams {
                allocator: "mimalloc".to_owned(),
                build_profile: "release".to_owned(),
                pgo: PgoDisclosure::Disabled,
                symbol_ordering: OptimizationFlag::Disabled,
                pinned_versions: pinned,
                execution_class: ExecutionClass::StrictExclusive,
                core_assignment: None,
                page_cache_mode: PageCacheMode::Warm,
                network_shaper_mode: NetworkShaperMode::ProvingGroundUserSpace,
                reproduction_command: "goodfetch-bench compare --tier core --blocks 12 --seed 4144"
                    .to_owned(),
            },
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "synthetic trial factory sets full #4787 claim/pair identity coordinates explicitly"
    )]
    fn make_sized_trial(
        host_id: &str,
        arm: &str,
        product_version: &str,
        allocator: &str,
        size: u64,
        settings_profile: &str,
        concurrency: u32,
        lifecycle: LifecycleKind,
        block: u32,
        task: &str,
        window_ms: f64,
    ) -> Layer3TrialRecord {
        Layer3TrialRecord {
            schema_version: LAYER3_TRIAL_SCHEMA_VERSION.to_owned(),
            key: PairingKey {
                campaign: "campaign-4787".to_owned(),
                product_version: product_version.to_owned(),
                commit: COMMIT_SHA.to_owned(),
                run_id: "run-4787".to_owned(),
                host_id: host_id.to_owned(),
                workload_digest: format!("digest-raw-sz{size}-{settings_profile}-c{concurrency}"),
                workload_size: Some(size),
                allocator: Some(allocator.to_owned()),
                settings_profile: Some(settings_profile.to_owned()),
                compile_axis: CompileAxis::Peak,
                guarantee_axis: GuaranteeAxis::Matched,
                concurrency,
                block,
                task: task.to_owned(),
                arm: arm.to_owned(),
                attempt_id: format!("{arm}-sz{size}-b{block}-{task}"),
            },
            family: "raw".to_owned(),
            product: arm.to_owned(),
            lifecycle,
            network_profile: NetworkLatencyProfile::None,
            window_ms,
            wall_ms: window_ms,
            verified_results: size,
            false_success_count: 0,
            same_work_ok: true,
            oracle_ok: true,
            timed_out: false,
            failed_reason: None,
            usage: ProcessTreeUsage {
                cpu: Metric::Measured(CpuUsage {
                    user_seconds: window_ms / 1000.0 * 0.7,
                    system_seconds: window_ms / 1000.0 * 0.2,
                }),
                peak_memory_bytes: Metric::Measured(64 * 1024 * 1024),
                ram_gb_seconds: Metric::Measured(0.064 * (window_ms / 1000.0)),
                memory_samples: 8,
                memory_sample: MemorySample {
                    sum_pss_bytes: Metric::Measured(64 * 1024 * 1024),
                    ..MemorySample::not_applicable()
                },
                processes_observed: 1,
                wall_seconds: window_ms / 1000.0,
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
            witness_eligibility: WitnessEligibility::Eligible,
            rendered_lifetime: None,
            action_witness: None,
            provenance: None,
        }
    }

    fn write_review_window_for_spider(repo_root: &Path, git: &FakeGit) {
        let manifest = git
            .file_at_commit(
                repo_root,
                COMMIT_SHA,
                "goodfetch-bench/competitors/spider/competitor.toml",
            )
            .expect("read manifest")
            .expect("manifest exists");
        let digest = compute_config_digest_from_parts(&manifest, &BTreeMap::new()).expect("digest");
        let toml = format!(
            "repository_public_date = \"2026-11-01\"\n\n[[competitor]]\nname = \"spider\"\nconfig_digest = \"{digest}\"\nannounced_date = \"2026-11-01\"\n"
        );
        let path = repo_root.join(REVIEW_WINDOWS_REL_PATH);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, toml).expect("write review-windows.toml");
    }

    #[expect(
        clippy::too_many_lines,
        reason = "two-size integration fixture constructs paired blocks and predeclared claims manifest cohesively"
    )]
    fn build_two_size_fixture(host: &HostIdentity) -> (Vec<Layer3TrialRecord>, ClaimsManifest) {
        let host_id = host.host_hard_hash.as_str();
        let mut trials = Vec::new();
        let mut planned_blocks = Vec::new();

        for block in 0..12_u32 {
            let fox_small = make_sized_trial(
                host_id,
                "foxhound",
                "0.2.0",
                "mimalloc",
                100,
                "matched-http",
                16,
                LifecycleKind::Warm,
                block,
                "site-100",
                200.0 + f64::from(block),
            );
            let spider_small = make_sized_trial(
                host_id,
                "spider",
                "2.53.9",
                "jemalloc",
                100,
                "matched-http",
                16,
                LifecycleKind::Warm,
                block,
                "site-100",
                420.0 + f64::from(block),
            );
            planned_blocks.push(fox_small.planned_block_join_key());
            trials.push(fox_small);
            trials.push(spider_small);

            let fox_large = make_sized_trial(
                host_id,
                "foxhound",
                "0.2.0",
                "mimalloc",
                10_000,
                "matched-http",
                16,
                LifecycleKind::Warm,
                block,
                "site-10000",
                8_400.0 + f64::from(block),
            );
            let spider_large = make_sized_trial(
                host_id,
                "spider",
                "2.53.9",
                "jemalloc",
                10_000,
                "matched-http",
                16,
                LifecycleKind::Warm,
                block,
                "site-10000",
                4_000.0 + f64::from(block),
            );
            planned_blocks.push(fox_large.planned_block_join_key());
            trials.push(fox_large);
            trials.push(spider_large);
        }

        let manifest = ClaimsManifest {
            claims: vec![
                PreRegisteredClaim {
                    id: Some("foxhound-vs-spider-raw-sz100".to_owned()),
                    candidate_arm: "foxhound".to_owned(),
                    rival_arm: "spider".to_owned(),
                    family: "raw".to_owned(),
                    compile_axis: CompileAxis::Peak,
                    guarantee_axis: GuaranteeAxis::Matched,
                    concurrency: 16,
                    primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                    workload_size: Some(100),
                    workload_digest: Some("digest-raw-sz100-matched-http-c16".to_owned()),
                    lifecycle: Some(LifecycleKind::Warm),
                    host_hard_hash: Some(host_id.to_owned()),
                    settings_profile: Some("matched-http".to_owned()),
                    candidate_allocator: Some("mimalloc".to_owned()),
                    rival_allocator: Some("jemalloc".to_owned()),
                    candidate_build: Some(COMMIT_SHA.to_owned()),
                    rival_build: Some("2.53.9".to_owned()),
                },
                PreRegisteredClaim {
                    id: Some("foxhound-vs-spider-raw-sz10000".to_owned()),
                    candidate_arm: "foxhound".to_owned(),
                    rival_arm: "spider".to_owned(),
                    family: "raw".to_owned(),
                    compile_axis: CompileAxis::Peak,
                    guarantee_axis: GuaranteeAxis::Matched,
                    concurrency: 16,
                    primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                    workload_size: Some(10_000),
                    workload_digest: Some("digest-raw-sz10000-matched-http-c16".to_owned()),
                    lifecycle: Some(LifecycleKind::Warm),
                    host_hard_hash: Some(host_id.to_owned()),
                    settings_profile: Some("matched-http".to_owned()),
                    candidate_allocator: Some("mimalloc".to_owned()),
                    rival_allocator: Some("jemalloc".to_owned()),
                    candidate_build: Some(COMMIT_SHA.to_owned()),
                    rival_build: Some("2.53.9".to_owned()),
                },
            ],
            planned_blocks,
        };

        (trials, manifest)
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end #4787 integration test exercises publish and release-gate in forward and reversed orders with tampered derived summaries"
    )]
    fn two_sizes_opposite_outcomes_stay_attached_under_reversed_input_order_and_tampered_summaries()
    {
        let host = sample_host();
        let (trials, manifest) = build_two_size_fixture(&host);

        let mut reversed_trials = trials.clone();
        reversed_trials.reverse();
        let mut reversed_manifest = manifest.clone();
        reversed_manifest.claims.reverse();
        reversed_manifest.planned_blocks.reverse();

        let mut cal = load_builtin_calibration();
        cal.calibrated = true;
        cal.blocks = 12;
        "ccx53-4787-test".clone_into(&mut cal.source);

        let run_both = |trial_rows: &[Layer3TrialRecord], claim_manifest: &ClaimsManifest| {
            let tmp = TempDir::new().expect("tempdir");
            let run_dir = tmp.path().join("run");
            let repo_root = tmp.path().join("repo");
            std::fs::create_dir_all(&run_dir).expect("mkdir run");
            std::fs::create_dir_all(&repo_root).expect("mkdir repo");

            let git = FakeGit::new_with_spider(COMMIT_SHA);
            write_review_window_for_spider(&repo_root, &git);

            let rate_card = ComputeRateCard::default_public();
            let mut tampered_views = build_views(trial_rows, &rate_card).expect("views");
            for v in &mut tampered_views {
                v.view1_raw.throughput_verified_per_sec = 999_999.0;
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
                commit: COMMIT_SHA.to_owned(),
                campaign: "campaign-4787".to_owned(),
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
                warmup_iterations_configured: 0,
                warmup_iterations_discarded: 0,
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
                run_dir.join("claims-manifest.json"),
                serde_json::to_string_pretty(claim_manifest).expect("manifest json"),
            )
            .expect("write claims-manifest");
            save_calibration_to_path(&run_dir.join("calibration.toml"), &cal)
                .expect("write calibration");

            let tampered_claims_json: Vec<PublishedClaim> = claim_manifest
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
                    direction: goodfetch_bench::publish::ClaimDirection::HigherIsBetter,
                    minimum_effect_delta: cal.rope_delta,
                    margin_convention: goodfetch_bench::calibration::MarginConvention::current(),
                    verdict: Some(StandingVerdict::Equivalent),
                    hold_status: goodfetch_bench::publish::HoldStatus::Published,
                })
                .collect();
            std::fs::write(
                run_dir.join("claims.json"),
                serde_json::to_string_pretty(&tampered_claims_json).expect("claims json"),
            )
            .expect("write claims.json");

            let mut req = PublishRequest::new(run_dir.clone(), repo_root);
            req.version = Some("0.2.0".to_owned());
            req.publish_date = Some(IsoDate::parse("2026-12-12").expect("date"));
            let pub_out = publish_run_with_git(&req, &git).expect("publish succeeds");

            let mut required_families = BTreeMap::new();
            required_families.insert("foxhound".to_owned(), vec!["raw".to_owned()]);
            let gate_json_path = run_dir.join("gate-input.json");
            let gate_payload = serde_json::json!({
                "candidate_version": "0.2.0",
                "required_products": ["foxhound"],
                "required_families": required_families,
                "candidate_trials_path": "trials.ndjson",
                "claims_manifest_path": "claims-manifest.json",
                "calibration_path": "calibration.toml",
                "claims": ["foxhound-vs-spider-raw-sz100", "foxhound-vs-spider-raw-sz10000"],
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
            let gate_out = evaluate_release_gate_path(&gate_json_path, ReleaseGateMode::Release);
            (pub_out.summary, gate_out)
        };

        let (pub_fwd, gate_fwd) = run_both(&trials, &manifest);
        let (pub_rev, gate_rev) = run_both(&reversed_trials, &reversed_manifest);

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
        assert_eq!(large_claim.concurrency, 16);
        assert_eq!(small_claim.candidate_build.as_deref(), Some(COMMIT_SHA));
        assert_eq!(large_claim.rival_build.as_deref(), Some("2.53.9"));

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
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end #4787 fail-closed test exercises missing pair, duplicate task, host change, undeclared claim, multi-metric family, and missing manifest"
    )]
    fn invalid_evidence_missing_pair_duplicate_task_host_change_undeclared_claim_and_missing_manifest_are_rejected()
     {
        let host = sample_host();
        let (trials, manifest) = build_two_size_fixture(&host);
        let cfg = PairedStatsConfig::confirmatory("foxhound");

        let without_pair: Vec<Layer3TrialRecord> = trials
            .iter()
            .filter(|r| !(r.key.workload_size == Some(100) && r.key.block == 11))
            .cloned()
            .collect();
        assert!(matches!(
            compare_campaign_claims(&without_pair, &manifest, &cfg),
            Err(PairingError::MissingPlannedPair { .. })
        ));

        let mut with_dup = trials.clone();
        let mut dup = with_dup[0].clone();
        dup.key.attempt_id = "duplicate-attempt".to_owned();
        with_dup.push(dup);
        assert!(matches!(
            compare_campaign_claims(&with_dup, &manifest, &cfg),
            Err(PairingError::MismatchedJoinKey { .. })
        ));

        let mut bad_host = trials.clone();
        bad_host[0].key.host_id = "different-host-sha256".to_owned();
        assert!(matches!(
            compare_campaign_claims(&bad_host, &manifest, &cfg),
            Err(PairingError::MismatchedJoinKey { .. })
        ));

        let mut with_undeclared = trials.clone();
        for block in 0..12_u32 {
            with_undeclared.push(make_sized_trial(
                &host.host_hard_hash,
                "scrapy",
                "2.19.0",
                "system",
                100,
                "matched-http",
                16,
                LifecycleKind::Warm,
                block,
                "site-100",
                500.0,
            ));
        }
        assert!(matches!(
            compare_campaign_claims(&with_undeclared, &manifest, &cfg),
            Err(PairingError::UndeclaredEvidence { .. })
        ));

        let mut bad_metrics_manifest = manifest;
        bad_metrics_manifest.claims[1].primary_metric = PrimaryMetric::PeakMemoryBytes;
        assert!(matches!(
            compare_campaign_claims(&trials, &bad_metrics_manifest, &cfg),
            Err(PairingError::InvalidManifest { .. })
        ));

        let mut cal = load_builtin_calibration();
        cal.calibrated = true;
        cal.blocks = 12;
        "ccx53-4787-test".clone_into(&mut cal.source);
        let mut required_families = BTreeMap::new();
        required_families.insert("foxhound".to_owned(), vec!["raw".to_owned()]);
        let no_manifest_gate = ReleaseGateInput {
            candidate_version: "0.2.0".to_owned(),
            required_products: vec!["foxhound".to_owned()],
            required_families,
            candidate_trials: trials.clone(),
            candidate_trials_path: None,
            previous_release_trials: Vec::new(),
            previous_release_trials_path: None,
            claims: vec!["foxhound-vs-spider".to_owned()],
            claims_manifest: None,
            claims_manifest_path: None,
            rate_card: ComputeRateCard::default_public(),
            rope_delta: cal.rope_delta,
            declared_views_valid: Some(true),
            calibration: Some(cal.clone()),
            calibration_path: None,
            regression_waivers: Vec::new(),
            inconclusive_promotion_decisions: Vec::new(),
            evaluated_on: None,
        };
        let gate_res = evaluate_release_gate_input(&no_manifest_gate, ReleaseGateMode::Release);
        assert_ne!(gate_res.decision, ReleaseGateDecisionKind::Pass);
        assert!(
            gate_res
                .blocking_reasons
                .iter()
                .any(|b| b.kind == "missing_claims_manifest"),
            "expected missing_claims_manifest blocker, got {:?}",
            gate_res.blocking_reasons
        );

        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        std::fs::create_dir_all(&run_dir).expect("mkdir run");
        std::fs::create_dir_all(&repo_root).expect("mkdir repo");
        let git = FakeGit::new_with_spider(COMMIT_SHA);
        write_review_window_for_spider(&repo_root, &git);
        let report = CompetitiveReport {
            schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
            commit: COMMIT_SHA.to_owned(),
            campaign: "campaign-4787".to_owned(),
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
            warmup_iterations_configured: 0,
            warmup_iterations_discarded: 0,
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
        let pub_err = publish_run_with_git(&req, &git)
            .expect_err("publish without predeclared ClaimsManifest must fail closed");
        assert!(
            matches!(pub_err, PublishError::MissingClaimsManifest { .. }),
            "expected MissingClaimsManifest, got {pub_err:?}"
        );
        let _ = PlannedBlockJoinKey {
            experiment: String::new(),
            family: None,
            host_hard_hash: String::new(),
            lifecycle: LifecycleKind::Warm,
            workload_digest: String::new(),
            workload_size: None,
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            settings_profile: None,
            concurrency: 1,
            block: 0,
            task_id: String::new(),
        };
    }
}

mod literal_margins_and_reliability_4788 {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    use goodfetch_bench::calibrate::{
        evaluate_intra_binary_aa, evaluate_intra_binary_aa_with_metric,
    };
    use goodfetch_bench::calibration::{
        LiteralMarginBounds, MarginConvention, ROPE_DELTA_CHROMIUM_CONTROL,
        ROPE_DELTA_COUNTED_WORK, ROPE_DELTA_THROUGHPUT_MEMORY_COST, RopeMarginClass,
        derive_calibration_params, load_builtin_calibration, save_calibration_to_path,
    };
    use goodfetch_bench::compare::{
        COMPETITIVE_REPORT_SCHEMA_VERSION, CompetitiveReport, TargetsSummary,
    };
    use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
    use goodfetch_bench::identity::{HostIdentity, HostIdentityBuildParams, HostSystemMetadata};
    use goodfetch_bench::publish::{
        GitInspector, IsoDate, PublishError, PublishRequest, PublishVersion, PublishedSummary,
        REVIEW_WINDOWS_REL_PATH, compute_config_digest_from_parts, publish_run_with_git,
        regenerate_benchmarks_page,
    };
    use goodfetch_bench::release_gate::{
        ReleaseGateDecisionKind, ReleaseGateInput, ReleaseGateMode, evaluate_release_gate_input,
    };
    use goodfetch_bench::stats::{
        COMPLETION_FEASIBILITY_FLOOR, ClaimsManifest, FeasibilityStatus, PairedStatsConfig,
        PreRegisteredClaim, PrimaryMetric, StandingVerdict, compare_campaign_claims,
        compare_paired_blocks, wilson_ci95,
    };
    use goodfetch_bench::trial_schema::{
        InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, Layer3TrialRecord, PairingKey,
        serialize_ndjson,
    };
    use goodfetch_bench::types::{
        CoreIsolationMode, CpuUsage, ExecutionClass, HostCapabilities, MemorySample, Metric,
        NetworkLatencyProfile, NetworkShaperMode, OptimizationFlag, OptionalCapabilities,
        OptionalCapabilityState, PageCacheMode, PgoDisclosure, ProcessTreeUsage,
        TransparentHugePagesState, WitnessEligibility,
    };
    use goodfetch_bench::views::{ComputeRateCard, build_views};
    use tempfile::TempDir;

    const COMMIT_SHA: &str = "2222222222222222222222222222222222222222";

    #[expect(
        clippy::too_many_lines,
        reason = "synthetic trial factory constructs full Layer3TrialRecord fields explicitly for #4788"
    )]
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
        let mut ram_gb_seconds = 0.0;
        let mut peak_bytes = 100_000_000_u64;

        match metric {
            PrimaryMetric::ThroughputVerifiedPerSec => {
                // verified / (window_ms / 1000) == value => window_ms = verified * 1000 / value
                window_ms = (verified_f64 / value) * 1_000.0;
            }
            PrimaryMetric::WallMsPerVerified => {
                window_ms = value * verified_f64;
            }
            PrimaryMetric::PeakMemoryBytes => {
                // Scale value by 1_000_000 so fractional values like 95.05 / 105.05 stay exact integers.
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
                // With rate_card usd_per_cpu_second = 1.0, usd_per_ram_gb_second = 0.0, verified = 1000:
                // cost = ((cpu * 1.0 + 0) / 1000) * 1000 == cpu == value.
                cpu_seconds = value;
                ram_gb_seconds = 0.0;
            }
            PrimaryMetric::DedicatedUsdPer1k => {
                // With dedicated_host_usd_per_hour = 3600.0 and verified = 1000:
                // cost = ((window_secs / 3600) * 3600 / 1000) * 1000 == window_secs == value.
                window_ms = value * 1_000.0;
            }
        }

        Layer3TrialRecord {
            schema_version: LAYER3_TRIAL_SCHEMA_VERSION.to_owned(),
            key: PairingKey {
                campaign: "campaign-4788".to_owned(),
                product_version: if arm == "foxhound" || arm == "collie" {
                    "0.2.0".to_owned()
                } else {
                    "2.53.9".to_owned()
                },
                commit: COMMIT_SHA.to_owned(),
                run_id: "run-4788".to_owned(),
                host_id: "host-4788".to_owned(),
                workload_digest: format!("digest-{family}"),
                workload_size: Some(1_000),
                allocator: Some("mimalloc".to_owned()),
                settings_profile: Some("matched-default".to_owned()),
                compile_axis: CompileAxis::Peak,
                guarantee_axis: GuaranteeAxis::Matched,
                concurrency: 4,
                block,
                task: "t0".to_owned(),
                arm: arm.to_owned(),
                attempt_id: format!("{family}-{arm}-b{block}"),
            },
            family: family.to_owned(),
            product: arm.to_owned(),
            lifecycle: LifecycleKind::Warm,
            network_profile: NetworkLatencyProfile::None,
            window_ms,
            wall_ms: window_ms,
            verified_results: u64::from(verified),
            false_success_count: 0,
            same_work_ok: true,
            oracle_ok: true,
            timed_out: false,
            failed_reason: None,
            usage: ProcessTreeUsage {
                cpu: Metric::Measured(CpuUsage {
                    user_seconds: cpu_seconds,
                    system_seconds: 0.0,
                }),
                peak_memory_bytes: Metric::Measured(peak_bytes),
                ram_gb_seconds: Metric::Measured(ram_gb_seconds),
                memory_samples: 4,
                memory_sample: MemorySample {
                    sum_pss_bytes: Metric::Measured(peak_bytes),
                    ..MemorySample::not_applicable()
                },
                processes_observed: 1,
                wall_seconds: window_ms / 1_000.0,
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
            witness_eligibility: WitnessEligibility::Eligible,
            rendered_lifetime: None,
            action_witness: None,
            provenance: None,
        }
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
            rows.push(trial_for_value("raw", "spider", b, metric, reference_val));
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

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "exercises 5%, 2%, and 1% literal reference-relative boundaries across higher- and lower-is-better metrics"
    )]
    fn literal_reference_relative_margins_at_5_2_and_1_percent_for_both_directions() {
        // Direct mathematical bounds check at reference 100:
        let hi_5 = LiteralMarginBounds::from_class(RopeMarginClass::ThroughputMemoryCost, true);
        assert!((hi_5.favorable_log_low - 0.95_f64.ln()).abs() < 1e-12);
        assert!((hi_5.favorable_log_high - 1.05_f64.ln()).abs() < 1e-12);

        let lo_5 = LiteralMarginBounds::from_class(RopeMarginClass::ThroughputMemoryCost, false);
        assert!((lo_5.favorable_log_low - (-1.05_f64.ln())).abs() < 1e-12);
        assert!((lo_5.favorable_log_high - (-0.95_f64.ln())).abs() < 1e-12);

        // 1. Higher-is-better (Throughput) at ref 100 and 5% margin:
        //    95.0 and 105.0 are exact boundaries (Equivalent, not Behind/Ahead).
        //    95.05 is inside [95, 105] (old symmetric ±0.05 wrongly called it Behind!).
        //    105.05 is strictly > 105 (old symmetric ±0.05 wrongly called it Equivalent!).
        assert_eq!(
            eval_constant_pair(PrimaryMetric::ThroughputVerifiedPerSec, 0.05, 94.95, 100.0),
            StandingVerdict::Behind
        );
        assert_eq!(
            eval_constant_pair(PrimaryMetric::ThroughputVerifiedPerSec, 0.05, 95.0, 100.0),
            StandingVerdict::Equivalent
        );
        assert_eq!(
            eval_constant_pair(PrimaryMetric::ThroughputVerifiedPerSec, 0.05, 95.05, 100.0),
            StandingVerdict::Equivalent
        );
        assert_eq!(
            eval_constant_pair(PrimaryMetric::ThroughputVerifiedPerSec, 0.05, 104.95, 100.0),
            StandingVerdict::Equivalent
        );
        assert_eq!(
            eval_constant_pair(PrimaryMetric::ThroughputVerifiedPerSec, 0.05, 105.0, 100.0),
            StandingVerdict::Equivalent
        );
        assert_eq!(
            eval_constant_pair(PrimaryMetric::ThroughputVerifiedPerSec, 0.05, 105.05, 100.0),
            StandingVerdict::Ahead
        );

        // 2. Lower-is-better (Peak sum PSS, ComputeDensity cost, Dedicated cost) at ref 100 and 5%:
        //    Direction reverses: < 95 is Ahead, 95..=105 is Equivalent, > 105 is Behind!
        //    95.05 is inside [95, 105] (old symmetric ±0.05 wrongly called it Ahead!).
        //    105.05 is strictly > 105 (old symmetric ±0.05 wrongly called it Equivalent!).
        for metric in [
            PrimaryMetric::PeakMemoryBytes,
            PrimaryMetric::ComputeDensityUsdPer1k,
            PrimaryMetric::DedicatedUsdPer1k,
        ] {
            assert_eq!(
                eval_constant_pair(metric, 0.05, 94.95, 100.0),
                StandingVerdict::Ahead,
                "{metric:?}: 94.95 vs 100 must be Ahead"
            );
            assert_eq!(
                eval_constant_pair(metric, 0.05, 95.0, 100.0),
                StandingVerdict::Equivalent,
                "{metric:?}: 95.0 vs 100 equality must be Equivalent"
            );
            assert_eq!(
                eval_constant_pair(metric, 0.05, 95.05, 100.0),
                StandingVerdict::Equivalent,
                "{metric:?}: 95.05 vs 100 must be Equivalent (not legacy Ahead)"
            );
            assert_eq!(
                eval_constant_pair(metric, 0.05, 104.95, 100.0),
                StandingVerdict::Equivalent,
                "{metric:?}: 104.95 vs 100 must be Equivalent"
            );
            assert_eq!(
                eval_constant_pair(metric, 0.05, 105.0, 100.0),
                StandingVerdict::Equivalent,
                "{metric:?}: 105.0 vs 100 equality must be Equivalent"
            );
            assert_eq!(
                eval_constant_pair(metric, 0.05, 105.05, 100.0),
                StandingVerdict::Behind,
                "{metric:?}: 105.05 vs 100 must be Behind (not legacy Equivalent)"
            );
        }

        // 3. 2% margin for Chromium controls (WallMsPerVerified, lower-is-better: 98 / 102).
        assert_eq!(
            eval_constant_pair(
                PrimaryMetric::WallMsPerVerified,
                ROPE_DELTA_CHROMIUM_CONTROL,
                97.95,
                100.0
            ),
            StandingVerdict::Ahead
        );
        assert_eq!(
            eval_constant_pair(
                PrimaryMetric::WallMsPerVerified,
                ROPE_DELTA_CHROMIUM_CONTROL,
                98.0,
                100.0
            ),
            StandingVerdict::Equivalent
        );
        assert_eq!(
            eval_constant_pair(
                PrimaryMetric::WallMsPerVerified,
                ROPE_DELTA_CHROMIUM_CONTROL,
                102.0,
                100.0
            ),
            StandingVerdict::Equivalent
        );
        assert_eq!(
            eval_constant_pair(
                PrimaryMetric::WallMsPerVerified,
                ROPE_DELTA_CHROMIUM_CONTROL,
                102.05,
                100.0
            ),
            StandingVerdict::Behind
        );

        // 4. 1% margin for deterministic counted work (lower-is-better: 99 / 101).
        assert_eq!(
            eval_constant_pair(
                PrimaryMetric::WallMsPerVerified,
                ROPE_DELTA_COUNTED_WORK,
                98.95,
                100.0
            ),
            StandingVerdict::Ahead
        );
        assert_eq!(
            eval_constant_pair(
                PrimaryMetric::WallMsPerVerified,
                ROPE_DELTA_COUNTED_WORK,
                99.0,
                100.0
            ),
            StandingVerdict::Equivalent
        );
        assert_eq!(
            eval_constant_pair(
                PrimaryMetric::WallMsPerVerified,
                ROPE_DELTA_COUNTED_WORK,
                101.0,
                100.0
            ),
            StandingVerdict::Equivalent
        );
        assert_eq!(
            eval_constant_pair(
                PrimaryMetric::WallMsPerVerified,
                ROPE_DELTA_COUNTED_WORK,
                101.05,
                100.0
            ),
            StandingVerdict::Behind
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "exercises forward, reverse, perfect, imperfect, timeout, failure, and invalidation completion-rate rules"
    )]
    fn faster_98_of_100_cannot_beat_99_of_100_in_either_direction_and_preserves_intervals() {
        // Build 100 paired blocks:
        // - Arm "fast-98": 200/s on completed blocks, 1 hard failure (b=0) + 1 timeout (b=1) => 98/100
        // - Arm "steady-99": 100/s on completed blocks, 1 timeout (b=2) => 99/100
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

        // Forward order: fast-98 (candidate) vs steady-99 (rival) -> MUST NOT earn Ahead!
        let forward = compare_paired_blocks(&rows, &PairedStatsConfig::confirmatory("fast-98"));
        assert_eq!(forward.len(), 1);
        let fwd = &forward[0];
        assert_eq!(fwd.blocks_total, 100);
        assert_eq!(fwd.candidate_blocks_ok, 98);
        assert_eq!(fwd.rival_blocks_ok, 99);
        assert_eq!(
            fwd.verdict,
            StandingVerdict::Inconclusive,
            "faster 98/100 must never beat 99/100: {fwd:#?}"
        );
        assert!(fwd.reason.contains("blocked ahead"));
        // Completed pairs ONLY feed effect ratio (exact 2.0x, zero synthetic penalty distortion).
        assert!((fwd.effect_ratio_geomean.expect("geomean") - 2.0).abs() < 1e-6);
        assert!((fwd.effect_ratio_hodges_lehmann.expect("hl") - 2.0).abs() < 1e-6);
        // Unconditional Wilson 95% completion intervals retained for both arms.
        assert_eq!(fwd.candidate_completion_ci95, wilson_ci95(98, 100));
        assert_eq!(fwd.rival_completion_ci95, wilson_ci95(99, 100));
        // Ordinal Lachin worst-rank p-value is retained and strictly positive.
        assert!(fwd.raw_p_value.is_some_and(|p| p > 0.0 && p < 0.05));

        // Reverse order: steady-99 (candidate) vs fast-98 (rival) -> MUST NOT be marked Behind!
        let reverse = compare_paired_blocks(&rows, &PairedStatsConfig::confirmatory("steady-99"));
        assert_eq!(reverse.len(), 1);
        let rev = &reverse[0];
        assert_eq!(rev.candidate_blocks_ok, 99);
        assert_eq!(rev.rival_blocks_ok, 98);
        assert_eq!(
            rev.verdict,
            StandingVerdict::Inconclusive,
            "slower 99/100 must not lose Behind to faster 98/100: {rev:#?}"
        );
        assert!(rev.reason.contains("blocked behind"));
        assert!((rev.effect_ratio_geomean.expect("geomean") - 0.5).abs() < 1e-6);

        // Perfect peer (100/100) vs faster imperfect peer (99/100) in both directions:
        let mut perfect_vs_imperfect = Vec::with_capacity(200);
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
            perfect_vs_imperfect.push(fast);
            perfect_vs_imperfect.push(perfect);
        }
        assert_eq!(
            compare_paired_blocks(
                &perfect_vs_imperfect,
                &PairedStatsConfig::confirmatory("fast-99")
            )[0]
            .verdict,
            StandingVerdict::Inconclusive
        );
        assert_eq!(
            compare_paired_blocks(
                &perfect_vs_imperfect,
                &PairedStatsConfig::confirmatory("perfect-100")
            )[0]
            .verdict,
            StandingVerdict::Inconclusive
        );

        // Equal imperfect peers (98/100 vs 98/100): faster peer CAN win Ahead / rival Behind.
        let mut equal_imperfect = rows.clone();
        for rec in &mut equal_imperfect {
            if rec.key.arm == "steady-99" && rec.key.block == 3 {
                rec.failed_reason = Some("transient rival failure".to_owned());
                rec.verified_results = 0;
            }
        }
        assert_eq!(
            compare_paired_blocks(
                &equal_imperfect,
                &PairedStatsConfig::confirmatory("fast-98")
            )[0]
            .verdict,
            StandingVerdict::Ahead
        );
        assert_eq!(
            compare_paired_blocks(
                &equal_imperfect,
                &PairedStatsConfig::confirmatory("steady-99")
            )[0]
            .verdict,
            StandingVerdict::Behind
        );

        // Invalidation propagates unconditionally over speed and completion rate.
        let mut invalidated = equal_imperfect;
        invalidated[0].invalidation = InvalidationState::InvalidatedHost {
            reason: "PSI spike".to_owned(),
        };
        let inv_res =
            compare_paired_blocks(&invalidated, &PairedStatsConfig::confirmatory("fast-98"));
        assert_eq!(inv_res[0].verdict, StandingVerdict::Invalidated);
        assert!(!inv_res[0].publishable);
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "verifies 94/100 vs 95/100 feasibility floor separately from release-gate correctness failures"
    )]
    fn feasibility_floor_separates_94_vs_95_of_100_and_correctness_always_fails() {
        assert!((COMPLETION_FEASIBILITY_FLOOR - 0.95).abs() < 1e-12);
        assert_eq!(
            FeasibilityStatus::from_counts(94, 100),
            FeasibilityStatus::BelowFloor
        );
        assert_eq!(
            FeasibilityStatus::from_counts(95, 100),
            FeasibilityStatus::MeetsFloor
        );

        // Build 100-block datasets for 94/100 and 95/100 via timeouts (no correctness violation).
        let build_dataset = |ok_blocks: u32, correctness_fail: bool| -> Vec<Layer3TrialRecord> {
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
                    "spider",
                    b,
                    PrimaryMetric::ThroughputVerifiedPerSec,
                    100.0,
                );
                rows.push(fox);
                rows.push(rival);
            }
            rows
        };

        // 94/100 -> BelowFloor; 95/100 -> MeetsFloor in both views and standings.
        let rows_94 = build_dataset(94, false);
        let views_94 = build_views(&rows_94, &unit_rate_card()).expect("views 94");
        let fox_view_94 = views_94
            .iter()
            .find(|v| v.arm == "foxhound")
            .expect("fox 94");
        assert_eq!(fox_view_94.feasibility, FeasibilityStatus::BelowFloor);
        let st_94 = compare_paired_blocks(&rows_94, &PairedStatsConfig::confirmatory("foxhound"));
        assert_eq!(
            st_94[0].candidate_feasibility,
            FeasibilityStatus::BelowFloor
        );
        assert_eq!(st_94[0].rival_feasibility, FeasibilityStatus::MeetsFloor);

        let rows_95 = build_dataset(95, false);
        let views_95 = build_views(&rows_95, &unit_rate_card()).expect("views 95");
        let fox_view_95 = views_95
            .iter()
            .find(|v| v.arm == "foxhound")
            .expect("fox 95");
        assert_eq!(fox_view_95.feasibility, FeasibilityStatus::MeetsFloor);
        let st_95 = compare_paired_blocks(&rows_95, &PairedStatsConfig::confirmatory("foxhound"));
        assert_eq!(
            st_95[0].candidate_feasibility,
            FeasibilityStatus::MeetsFloor
        );

        // Correctness failure remains a hard release-gate failure at BOTH 94/100 AND 95/100!
        let mut cal = load_builtin_calibration();
        cal.calibrated = true;
        "ccx53-4788".clone_into(&mut cal.source);

        for (ok_blocks, expected_feasibility) in [
            (94_u32, FeasibilityStatus::BelowFloor),
            (95_u32, FeasibilityStatus::MeetsFloor),
        ] {
            let mut candidate_trials: Vec<Layer3TrialRecord> = build_dataset(ok_blocks, true)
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
                calibration: Some(cal.clone()),
                calibration_path: None,
                regression_waivers: Vec::new(),
                inconclusive_promotion_decisions: Vec::new(),
                evaluated_on: Some("2026-12-12".to_owned()),
            };
            let decision = evaluate_release_gate_input(&input, ReleaseGateMode::Release);
            let fox_view = decision
                .views
                .iter()
                .find(|v| v.arm == "foxhound")
                .expect("fox view");
            assert_eq!(fox_view.feasibility, expected_feasibility);
            assert_eq!(
                decision.decision,
                ReleaseGateDecisionKind::Failed,
                "correctness failure at {ok_blocks}/100 must remain Failed, got {:?}",
                decision.blocking_reasons
            );
            assert!(
                decision
                    .blocking_reasons
                    .iter()
                    .any(|b| b.kind == "product_correctness_failure"),
                "expected product_correctness_failure at {ok_blocks}/100, got {:?}",
                decision.blocking_reasons
            );
        }
    }

    #[test]
    fn calibration_uses_production_literal_evaluator_rejects_short_blocks_and_never_widens() {
        // 1. High host variance never widens fixed 5%/2%/1% margins.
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

        // 2. Same-build check in calibrate.rs uses the exact production literal-margin evaluator:
        //    +5.05% throughput (ln(1.0505) = +0.049266) exceeds literal 105 boundary -> Ahead (caught!).
        //    -4.95% throughput (ln(0.9505) = -0.050767) stays inside literal 95 boundary -> Equivalent!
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

        // Lower-is-better calibration check reverses direction:
        // candidate = 105.05 vs ref 100 -> favorable log-ratio = ln(100/105.05) = -0.049266 -> Behind!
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

        // 3. Rejects insufficient blocks (B=5 < floor 6 at alpha=0.05) while preserving 95% & 90% CIs.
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

    #[derive(Default)]
    struct FakeGit4788 {
        version_commits: BTreeMap<String, String>,
        files: BTreeMap<(String, String), String>,
        main_commits: BTreeSet<String>,
    }

    impl GitInspector for FakeGit4788 {
        fn version_commit(
            &self,
            _repo_root: &Path,
            version: &PublishVersion,
        ) -> Result<String, PublishError> {
            self.version_commits
                .get(version.as_str())
                .cloned()
                .ok_or_else(|| PublishError::GitError {
                    detail: format!("unknown fake version v{version}"),
                })
        }

        fn diff_files(
            &self,
            _repo_root: &Path,
            _from_commit: &str,
            _to_commit: &str,
        ) -> Result<Vec<String>, PublishError> {
            Ok(Vec::new())
        }

        fn is_on_main(&self, _repo_root: &Path, commit: &str) -> Result<bool, PublishError> {
            Ok(self.main_commits.contains(commit))
        }

        fn file_at_commit(
            &self,
            _repo_root: &Path,
            commit: &str,
            rel_path: &str,
        ) -> Result<Option<String>, PublishError> {
            Ok(self
                .files
                .get(&(commit.to_owned(), rel_path.to_owned()))
                .cloned())
        }

        fn list_dir_at_commit(
            &self,
            _repo_root: &Path,
            commit: &str,
            rel_dir: &str,
        ) -> Result<Vec<String>, PublishError> {
            let prefix = format!("{rel_dir}/");
            let mut out: Vec<String> = self
                .files
                .keys()
                .filter(|(c, p)| c == commit && p.starts_with(&prefix))
                .map(|(_, p)| p.clone())
                .collect();
            out.sort();
            Ok(out)
        }

        fn dirty_files(&self, _repo_root: &Path) -> Result<Vec<String>, PublishError> {
            Ok(Vec::new())
        }
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end publish integration test sets up host, git, review windows, and legacy summary preservation"
    )]
    fn publish_discloses_literal_convention_and_preserves_legacy_historical_reports() {
        let tmp = TempDir::new().expect("tempdir");
        let run_dir = tmp.path().join("run");
        let repo_root = tmp.path().join("repo");
        std::fs::create_dir_all(&run_dir).expect("mkdir run");
        std::fs::create_dir_all(&repo_root).expect("mkdir repo");

        let mut git = FakeGit4788::default();
        git.version_commits
            .insert("0.2.0".to_owned(), COMMIT_SHA.to_owned());
        git.main_commits.insert(COMMIT_SHA.to_owned());
        let spider_toml = r#"name = "spider"
display_name = "Spider"
ecosystem = "rust"
tier = "core"
version = "2.53.9"
lockfile = "Cargo.lock"
license = "MIT"
homepage = "https://github.com/spider-rs/spider"
lifecycles = ["cold", "warm"]
"#;
        let spider_lock = "[[package]]\nname = \"spider\"\nversion = \"2.53.9\"\n";
        git.files.insert(
            (
                COMMIT_SHA.to_owned(),
                "goodfetch-bench/competitors/spider/competitor.toml".to_owned(),
            ),
            spider_toml.to_owned(),
        );
        git.files.insert(
            (
                COMMIT_SHA.to_owned(),
                "goodfetch-bench/competitors/spider/Cargo.lock".to_owned(),
            ),
            spider_lock.to_owned(),
        );

        let digest =
            compute_config_digest_from_parts(spider_toml, &BTreeMap::new()).expect("config digest");
        let windows_path = repo_root.join(REVIEW_WINDOWS_REL_PATH);
        std::fs::create_dir_all(windows_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(
            &windows_path,
            format!(
                "repository_public_date = \"2026-11-01\"\n\n[[competitor]]\nname = \"spider\"\nconfig_digest = \"{digest}\"\nannounced_date = \"2026-11-01\"\n"
            ),
        )
        .expect("write review windows");

        let mut pinned = BTreeMap::new();
        pinned.insert("foxhound".to_owned(), "0.2.0".to_owned());
        pinned.insert("spider".to_owned(), "2.53.9".to_owned());
        let unavailable = || OptionalCapabilityState::Unavailable {
            reason: "synthetic test host".to_owned(),
        };
        let host = HostIdentity::from_parts(
            HostSystemMetadata {
                hardware: "Hetzner CCX53".to_owned(),
                os: "Ubuntu 24.04 LTS".to_owned(),
                kernel: "6.8.0-49-generic".to_owned(),
                arch: "x86_64".to_owned(),
                cpu_model: "AMD EPYC 9654".to_owned(),
                cpu_stepping: Some("1".to_owned()),
                cpu_microcode: Some("0xa101144".to_owned()),
                logical_cpus: 32,
                physical_memory_bytes: Some(128 * 1024 * 1024 * 1024),
                smt_enabled: Some(true),
                numa_nodes: Some(1),
                cpu_governor: Some("performance".to_owned()),
                turbo_enabled: Some(false),
                hostname: Some("ccx53-4788-test".to_owned()),
                captured_at: Some("2026-12-12T12:00:00Z".to_owned()),
                transient_notes: BTreeMap::new(),
            },
            HostCapabilities {
                os: "linux".to_owned(),
                core_isolation: CoreIsolationMode::LinuxCgroupCpuset,
                can_evict_executable_page_cache: true,
                can_use_tc_netem: false,
                supports_uncached_data_reads: true,
                optional: OptionalCapabilities {
                    perf_event_paranoid: unavailable(),
                    cgroup_v2: unavailable(),
                    tc_netem: unavailable(),
                    valgrind: unavailable(),
                    samply: unavailable(),
                },
            },
            TransparentHugePagesState::Madvise,
            HostIdentityBuildParams {
                allocator: "mimalloc".to_owned(),
                build_profile: "release".to_owned(),
                pgo: PgoDisclosure::Disabled,
                symbol_ordering: OptimizationFlag::Disabled,
                pinned_versions: pinned,
                execution_class: ExecutionClass::StrictExclusive,
                core_assignment: None,
                page_cache_mode: PageCacheMode::Warm,
                network_shaper_mode: NetworkShaperMode::ProvingGroundUserSpace,
                reproduction_command: "just bench compare".to_owned(),
            },
        );
        let host_hash = host.host_hard_hash().to_owned();

        let mut trials = Vec::new();
        for b in 0..8_u32 {
            let mut fox = trial_for_value(
                "raw",
                "foxhound",
                b,
                PrimaryMetric::ThroughputVerifiedPerSec,
                105.05,
            );
            fox.key.host_id.clone_from(&host_hash);
            let mut spider = trial_for_value(
                "raw",
                "spider",
                b,
                PrimaryMetric::ThroughputVerifiedPerSec,
                100.0,
            );
            spider.key.host_id.clone_from(&host_hash);
            spider.key.allocator = Some("jemalloc".to_owned());
            trials.push(fox);
            trials.push(spider);
        }
        let manifest = ClaimsManifest {
            claims: vec![PreRegisteredClaim {
                id: Some("claim-4788-literal".to_owned()),
                candidate_arm: "foxhound".to_owned(),
                rival_arm: "spider".to_owned(),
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
                rival_allocator: Some("jemalloc".to_owned()),
                candidate_build: Some(COMMIT_SHA.to_owned()),
                rival_build: Some("2.53.9".to_owned()),
            }],
            planned_blocks: Vec::new(),
        };

        let report = CompetitiveReport {
            schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
            commit: COMMIT_SHA.to_owned(),
            campaign: "campaign-4788".to_owned(),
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
            warmup_iterations_configured: 0,
            warmup_iterations_discarded: 0,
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
        let mut cal = load_builtin_calibration();
        cal.calibrated = true;
        "ccx53-4788".clone_into(&mut cal.source);
        save_calibration_to_path(&run_dir.join("calibration.toml"), &cal).expect("write cal");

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

        // Write a historical 0.1.0 summary.json WITHOUT `margin_convention` (simulating an existing
        // pre-#4788 historical report) and verify it deserializes as LegacySymmetricLogDelta
        // and is disclosed separately on docs/root/benchmarks.md without rewriting 0.1.0/summary.json.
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
        // Historical report file itself was NOT rewritten.
        assert_eq!(
            std::fs::read_to_string(&legacy_json_path).expect("re-read legacy"),
            legacy_raw
        );

        // Sanity: compare_campaign_claims agrees with published standing verdict.
        let recomputed = compare_campaign_claims(
            &trials,
            &manifest,
            &PairedStatsConfig::confirmatory("foxhound").with_rate_card(unit_rate_card()),
        )
        .expect("recompute claims");
        assert_eq!(recomputed[0].verdict, StandingVerdict::Ahead);
    }
}

mod proportional_peak_cost_and_fixed_rate_4789 {
    use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
    use goodfetch_bench::stats::{
        PairedStatsConfig, PrimaryMetric, StandingVerdict, compare_paired_blocks,
    };
    use goodfetch_bench::trial_schema::{
        InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, Layer3TrialRecord, PairingKey,
    };
    use goodfetch_bench::types::{
        CpuUsage, MemorySample, Metric, MissingReason, NetworkLatencyProfile, ProcessTreeUsage,
        WitnessEligibility,
    };
    use goodfetch_bench::views::{
        ComputeRateCard, CostValue, OriginDispatchTimestamp, OriginPacingPolicy, build_views,
        evaluate_fixed_rate_work,
    };

    #[expect(
        clippy::too_many_arguments,
        reason = "synthetic trial factory sets arm, block, task, verified, cpu, ram, and window explicitly for #4789"
    )]
    fn base_record(
        family: &str,
        arm: &str,
        block: u32,
        task: &str,
        verified_results: u64,
        cpu_secs: f64,
        ram_gb_secs: f64,
        window_ms: f64,
    ) -> Layer3TrialRecord {
        let mut memory_sample = MemorySample::not_applicable();
        memory_sample.sum_pss_bytes = Metric::Measured(64 * 1024 * 1024);
        memory_sample.cgroup_peak_bytes = Metric::Measured(96 * 1024 * 1024);
        memory_sample.max_rss_bytes = Metric::Measured(112 * 1024 * 1024);
        memory_sample.idle_memory_bytes = Metric::Measured(16 * 1024 * 1024);
        Layer3TrialRecord {
            schema_version: LAYER3_TRIAL_SCHEMA_VERSION.to_owned(),
            key: PairingKey {
                campaign: "campaign-4789".to_owned(),
                product_version: "0.2.0".to_owned(),
                commit: "3333333333333333333333333333333333333333".to_owned(),
                run_id: "run-4789".to_owned(),
                host_id: "host-4789".to_owned(),
                workload_digest: format!("digest-{family}"),
                workload_size: Some(100),
                allocator: Some("mimalloc".to_owned()),
                settings_profile: Some("matched-default".to_owned()),
                compile_axis: CompileAxis::Peak,
                guarantee_axis: GuaranteeAxis::Matched,
                concurrency: 4,
                block,
                task: task.to_owned(),
                arm: arm.to_owned(),
                attempt_id: format!("{family}-{arm}-b{block}-{task}"),
            },
            family: family.to_owned(),
            product: arm.to_owned(),
            lifecycle: LifecycleKind::Warm,
            network_profile: NetworkLatencyProfile::None,
            window_ms,
            wall_ms: window_ms,
            verified_results,
            false_success_count: 0,
            same_work_ok: true,
            oracle_ok: true,
            timed_out: false,
            failed_reason: None,
            usage: ProcessTreeUsage {
                cpu: Metric::Measured(CpuUsage {
                    user_seconds: cpu_secs,
                    system_seconds: 0.0,
                }),
                peak_memory_bytes: Metric::Measured(96 * 1024 * 1024),
                ram_gb_seconds: Metric::Measured(ram_gb_secs),
                memory_samples: 8,
                memory_sample,
                processes_observed: 2,
                wall_seconds: window_ms / 1_000.0,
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
            witness_eligibility: WitnessEligibility::Eligible,
            rendered_lifetime: None,
            action_witness: None,
            provenance: None,
        }
    }

    fn known_rate_card() -> ComputeRateCard {
        ComputeRateCard {
            version: "rate-card-4789.v1".to_owned(),
            effective_date: "2026-12-12".to_owned(),
            source: "test-versioned-rate-card".to_owned(),
            dedicated_host_usd_per_hour: Some(3.60), // $0.001 / host-sec
            usd_per_cpu_second: Some(0.01),
            usd_per_ram_gb_second: Some(0.005),
        }
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "verifies failed/timeout cost numerator, verified-only divisor, missing price, and zero-verified withholding end-to-end"
    )]
    fn failed_attempt_and_timeout_increase_cost_per_1k_verified_and_missing_inputs_withhold_rank() {
        let card = known_rate_card();
        // Baseline: two fixed verified results (1 verified per block across 2 blocks).
        // Each verified attempt uses 1.0 CPU*s, 2.0 RAM*GB*s, 1000ms wall.
        // Baseline total: 2.0 CPU*s ($0.02) + 4.0 RAM*GB*s ($0.02) = $0.04 for 2 verified -> $20.00 / 1k.
        // Baseline host: 2.0s * $0.001/s = $0.002 for 2 verified -> $1.00 / 1k.
        let baseline = vec![
            base_record("polite", "foxhound", 0, "v1", 1, 1.0, 2.0, 1_000.0),
            base_record("polite", "foxhound", 1, "v2", 1, 1.0, 2.0, 1_000.0),
        ];
        let v_base = build_views(&baseline, &card).expect("baseline views");
        assert_eq!(v_base.len(), 1);
        assert_eq!(v_base[0].view1_raw.verified_results, 2);
        let base_compute = v_base[0]
            .view4_compute_density
            .usd_per_1k_verified
            .as_usd()
            .expect("base compute");
        let base_host = v_base[0]
            .view3_dedicated_host
            .usd_per_1k_verified
            .as_usd()
            .expect("base host");
        assert!((base_compute - 20.0).abs() < 1e-9);
        assert!((base_host - 1.0).abs() < 1e-9);

        // Keep those two verified results fixed; add one failed attempt (0.5 CPU*s, 1.0 RAM*GB*s, 500ms)
        // and one timeout (1.5 CPU*s, 3.0 RAM*GB*s, 2500ms).
        // Extra compute cost = (0.5+1.5)*0.01 + (1.0+3.0)*0.005 = 0.02 + 0.02 = $0.04 -> +$20.00 / 1k (total $40.00 / 1k).
        // Extra host cost = (0.5+2.5)*0.001 = $0.003 -> +$1.50 / 1k (total $2.50 / 1k).
        let mut with_failures = baseline.clone();
        let mut failed = base_record("polite", "foxhound", 2, "fail", 0, 0.5, 1.0, 500.0);
        failed.failed_reason = Some("http 503".to_owned());
        let mut timeout = base_record("polite", "foxhound", 3, "timeout", 0, 1.5, 3.0, 2_500.0);
        timeout.timed_out = true;
        with_failures.push(failed);
        with_failures.push(timeout);

        let v_fail = build_views(&with_failures, &card).expect("with failures views");
        assert_eq!(v_fail[0].view1_raw.verified_results, 2);
        let fail_compute = v_fail[0]
            .view4_compute_density
            .usd_per_1k_verified
            .as_usd()
            .expect("fail compute");
        let fail_host = v_fail[0]
            .view3_dedicated_host
            .usd_per_1k_verified
            .as_usd()
            .expect("fail host");
        assert!(
            (fail_compute - 40.0).abs() < 1e-9,
            "expected $40/1k, got {fail_compute}"
        );
        assert!(
            (fail_host - 2.5).abs() < 1e-9,
            "expected $2.50/1k, got {fail_host}"
        );

        // Same rule in paired-block cost ranking: blocks with 2 verified + failed + timeout charge ALL attempts.
        let mut paired_rows = Vec::new();
        for b in 0..8_u32 {
            // Candidate: 2 verified (1.0 CPU, 2.0 RAM) + failed (0.5 CPU, 1.0 RAM) + timeout (1.5 CPU, 3.0 RAM) -> $40/1k.
            paired_rows.push(base_record(
                "polite", "foxhound", b, "ok-1", 1, 1.0, 2.0, 1_000.0,
            ));
            paired_rows.push(base_record(
                "polite", "foxhound", b, "ok-2", 1, 1.0, 2.0, 1_000.0,
            ));
            let mut c_fail = base_record("polite", "foxhound", b, "fail", 0, 0.5, 1.0, 500.0);
            c_fail.failed_reason = Some("transient error".to_owned());
            let mut c_to = base_record("polite", "foxhound", b, "timeout", 0, 1.5, 3.0, 2_500.0);
            c_to.timed_out = true;
            paired_rows.push(c_fail);
            paired_rows.push(c_to);

            // Rival: clean 2 verified (1.0 CPU, 2.0 RAM) + 2 lightweight no-op attempts (0.01 CPU, 0.01 RAM) -> ~$20/1k.
            paired_rows.push(base_record(
                "polite", "spider", b, "ok-1", 1, 1.0, 2.0, 1_000.0,
            ));
            paired_rows.push(base_record(
                "polite", "spider", b, "ok-2", 1, 1.0, 2.0, 1_000.0,
            ));
            paired_rows.push(base_record(
                "polite", "spider", b, "fail", 0, 0.0, 0.0, 1_000.0,
            ));
            paired_rows.push(base_record(
                "polite", "spider", b, "timeout", 0, 0.0, 0.0, 1_000.0,
            ));
        }
        let mut cost_cfg = PairedStatsConfig::confirmatory("foxhound").with_rate_card(card.clone());
        cost_cfg
            .primary_metrics
            .insert("polite".to_owned(), PrimaryMetric::ComputeDensityUsdPer1k);
        let cost_res = compare_paired_blocks(&paired_rows, &cost_cfg);
        assert_eq!(cost_res.len(), 1);
        assert!(
            (cost_res[0].candidate_absolute.expect("cand cost") - 40.0).abs() < 1e-6,
            "candidate cost/1k must include failed + timed-out attempts: {:?}",
            cost_res[0].candidate_absolute
        );
        assert_eq!(cost_res[0].verdict, StandingVerdict::Behind);

        // Missing required price -> rank MUST stay unavailable (Inconclusive, no ratio, NOT Unreliable!).
        let mut missing_price_card = card;
        missing_price_card.usd_per_cpu_second = None;
        let missing_views =
            build_views(&baseline, &missing_price_card).expect("missing price views");
        assert_eq!(
            missing_views[0].view4_compute_density.usd_per_1k_verified,
            CostValue::unknown()
        );
        let mut missing_cfg =
            PairedStatsConfig::confirmatory("foxhound").with_rate_card(missing_price_card);
        missing_cfg
            .primary_metrics
            .insert("polite".to_owned(), PrimaryMetric::ComputeDensityUsdPer1k);
        let missing_res = compare_paired_blocks(&paired_rows, &missing_cfg);
        assert_eq!(missing_res[0].verdict, StandingVerdict::Inconclusive);
        assert!(!missing_res[0].publishable);
        assert!(missing_res[0].effect_ratio_geomean.is_none());

        // Zero verified deliveries -> cost is unknown and rank is unavailable.
        let mut zero_verified_rows = Vec::new();
        for b in 0..8_u32 {
            let mut c = base_record("polite", "foxhound", b, "t0", 0, 1.0, 1.0, 1_000.0);
            c.failed_reason = Some("no verified delivery".to_owned());
            let mut r = base_record("polite", "spider", b, "t0", 0, 1.0, 1.0, 1_000.0);
            r.failed_reason = Some("no verified delivery".to_owned());
            zero_verified_rows.push(c);
            zero_verified_rows.push(r);
        }
        let zv_views = build_views(&zero_verified_rows, &known_rate_card()).expect("zv views");
        assert_eq!(
            zv_views[0].view4_compute_density.usd_per_1k_verified,
            CostValue::unknown()
        );
        assert_eq!(
            zv_views[0].view3_dedicated_host.usd_per_1k_verified,
            CostValue::unknown()
        );
        let zv_res = compare_paired_blocks(&zero_verified_rows, &cost_cfg);
        assert!(zv_res[0].effect_ratio_geomean.is_none());
        assert!(zv_res[0].candidate_absolute.is_none());
    }

    #[test]
    fn simultaneous_sum_pss_drives_memory_ranking_while_preserving_other_histories_and_missing_samples()
     {
        let mut rows = Vec::new();
        for b in 0..8_u32 {
            // Candidate has LOWER simultaneous sum(PSS) (80 MiB vs 100 MiB -> Ahead!)
            // while having DELIBERATELY HIGHER generic peak, cgroup_peak, max_rss, and idle!
            let mut cand = base_record("scale", "foxhound", b, "t0", 100, 1.0, 1.0, 1_000.0);
            cand.usage.peak_memory_bytes = Metric::Measured(400 * 1024 * 1024);
            cand.usage.memory_sample.sum_pss_bytes = Metric::Measured(80 * 1024 * 1024);
            cand.usage.memory_sample.cgroup_peak_bytes = Metric::Measured(250 * 1024 * 1024);
            cand.usage.memory_sample.max_rss_bytes = Metric::Measured(310 * 1024 * 1024);
            cand.usage.memory_sample.idle_memory_bytes = Metric::Measured(45 * 1024 * 1024);

            let mut rival = base_record("scale", "spider", b, "t0", 100, 1.0, 1.0, 1_000.0);
            rival.usage.peak_memory_bytes = Metric::Measured(90 * 1024 * 1024);
            rival.usage.memory_sample.sum_pss_bytes = Metric::Measured(100 * 1024 * 1024);
            rival.usage.memory_sample.cgroup_peak_bytes = Metric::Measured(120 * 1024 * 1024);
            rival.usage.memory_sample.max_rss_bytes = Metric::Measured(140 * 1024 * 1024);
            rival.usage.memory_sample.idle_memory_bytes = Metric::Measured(12 * 1024 * 1024);

            rows.push(cand);
            rows.push(rival);
        }

        let mut cfg = PairedStatsConfig::confirmatory("foxhound");
        cfg.primary_metrics
            .insert("scale".to_owned(), PrimaryMetric::PeakMemoryBytes);
        let standings = compare_paired_blocks(&rows, &cfg);
        assert_eq!(standings.len(), 1);
        assert_eq!(
            standings[0].verdict,
            StandingVerdict::Ahead,
            "only simultaneous sum(PSS) (80 vs 100 MiB) may drive PeakMemoryBytes ranking: {standings:#?}"
        );
        assert!(
            (standings[0].effect_ratio_geomean.expect("ratio") - 1.25).abs() < 1e-6,
            "expected 100/80 = 1.25x ratio from sum(PSS)"
        );

        // Views preserve all four memory histories under their own distinct names.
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

        // Missing sum(PSS) sample NEVER becomes zero and NEVER falls back to cgroup_peak/max_rss!
        let mut missing_pss = rows;
        for rec in &mut missing_pss {
            if rec.key.arm == "foxhound" {
                rec.usage.memory_sample.sum_pss_bytes =
                    Metric::Missing(MissingReason::NoSamplesCollected);
            }
        }
        let missing_views = build_views(&missing_pss, &known_rate_card()).expect("missing views");
        let missing_fox = missing_views
            .iter()
            .find(|v| v.arm == "foxhound")
            .expect("missing fox view");
        assert_eq!(
            missing_fox.view2_per_verified.peak_sum_pss_bytes,
            Metric::Missing(MissingReason::NoSamplesCollected)
        );
        assert_eq!(
            missing_fox.view2_per_verified.cgroup_peak_bytes,
            Metric::Measured(250 * 1024 * 1024)
        );
        let missing_st = compare_paired_blocks(&missing_pss, &cfg);
        assert_eq!(missing_st[0].verdict, StandingVerdict::Inconclusive);
        assert!(!missing_st[0].publishable);
        assert!(missing_st[0].effect_ratio_geomean.is_none());
        assert!(missing_st[0].candidate_absolute.is_none());
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "exercises two-origin pacing timestamps, client process charging, separate host/service charges, and volume-doubling scale invariance"
    )]
    fn per_origin_pacing_two_sites_distinct_metrics_client_processes_and_scale_invariance() {
        let card = known_rate_card();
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

        // Interleaved timestamps across two sites with different pacing policies:
        // alpha respects 100ms spacing (0, 100, 210ms; 1 retry + 2 verified).
        // beta violates 250ms spacing on one retry (0, 150, 420ms; 1 failure + 1 retry + 1 verified).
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

        // Trials with BOTH engine process tree usage AND client process usage + separate external service charge.
        let mut t0 = base_record("polite", "foxhound", 0, "work", 4, 2.0, 4.0, 1_000.0);
        t0.client_usage = Some(ProcessTreeUsage {
            cpu: Metric::Measured(CpuUsage {
                user_seconds: 1.0,
                system_seconds: 0.0,
            }),
            peak_memory_bytes: Metric::Measured(16 * 1024 * 1024),
            ram_gb_seconds: Metric::Measured(2.0),
            memory_samples: 4,
            memory_sample: MemorySample::not_applicable(),
            processes_observed: 1,
            wall_seconds: 1.0,
        });
        t0.external_service_charge_usd = Some(Metric::Measured(0.08)); // $20/1k separate service charge

        let mut retry_fail = base_record("polite", "foxhound", 1, "retry", 0, 1.0, 2.0, 500.0);
        retry_fail.failed_reason = Some("retryable 429".to_owned());
        retry_fail.external_service_charge_usd = Some(Metric::Measured(0.02)); // total ext = $0.10 for 4 verified -> $25/1k

        let single_trials = vec![t0.clone(), retry_fail.clone()];
        let summary = evaluate_fixed_rate_work(&policies, &dispatches, &single_trials, &card);

        assert_eq!(summary.rate_card_version, card.version);
        assert_eq!(summary.verified_results, 4);
        assert_eq!(summary.total_attempts, 6);
        assert!(summary.includes_client_processes);
        assert!(!summary.all_origin_policies_respected);

        let alpha = &summary.per_origin["alpha.proving-ground.test"];
        assert_eq!(alpha.pacing_violations, 0);
        assert_eq!(alpha.verified_results, 2);
        assert_eq!(alpha.retry_attempts, 1);
        assert!((alpha.observed_min_gap_ms.expect("alpha min gap") - 100.0).abs() < 1e-9);

        let beta = &summary.per_origin["beta.proving-ground.test"];
        assert_eq!(beta.pacing_violations, 1);
        assert_eq!(beta.verified_results, 2);
        assert!((beta.observed_min_gap_ms.expect("beta min gap") - 150.0).abs() < 1e-9);

        // Total CPU = 2.0 (engine) + 1.0 (client) + 1.0 (failed retry) = 4.0s -> 1000 CPU*s / 1k verified.
        // Total RAM = 4.0 (engine) + 2.0 (client) + 2.0 (failed retry) = 8.0 GB*s -> 2000 RAM*GB*s / 1k verified.
        // Compute cost = 1000 * 0.01 + 2000 * 0.005 = $20.00 / 1k.
        // Host rental = (1.5s * $0.001/s) / 4 * 1000 = $0.375 / 1k (separate from compute!).
        // External service charge = $0.10 / 4 * 1000 = $25.00 / 1k (separate from compute & host!).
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

        // Doubling the same work and verified volume leaves EVERY unit cost per 1,000 verified unchanged!
        let mut t2 = t0;
        t2.key.block = 2;
        t2.key.attempt_id = "polite-foxhound-b2-work".to_owned();
        let mut retry_fail_2 = retry_fail;
        retry_fail_2.key.block = 3;
        retry_fail_2.key.attempt_id = "polite-foxhound-b3-retry".to_owned();
        let mut doubled_trials = single_trials;
        doubled_trials.push(t2);
        doubled_trials.push(retry_fail_2);

        let doubled_views = build_views(&doubled_trials, &card).expect("doubled views");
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
}

/// Ticket `#4790` — Shipped Linux musl binary provenance, build vs guarantee
/// separation, Spider HTTP allocator completeness, cache independence, declared
/// guarantees, clean-stop accounting, recovery exclusion, version-track
/// separation, and Default pacing override preservation.
mod provenance_and_config_4790 {
    use super::*;
    use goodfetch_bench::baseline::{
        Baseline0Request, build_baseline_0_layer3_compare_request, plan_baseline_0_campaign,
    };
    use goodfetch_bench::compare::{
        ShippedBinaryBuildInfo, verify_requested_shipped_binaries, verify_shipped_binary,
    };
    use goodfetch_bench::competitor::{CompileAxis, LifecycleKind};
    use goodfetch_bench::types::{
        DocumentCacheState, ExecutableCacheEvidence, ExecutionClass, NetworkLatencyProfile,
        PageCacheMode, ProvenanceViolationKind, SHIPPED_LINUX_MUSL_TARGET, SandboxCondition,
        TrialProvenance,
    };
    use goodfetch_bench::views::audit_trials_provenance;

    #[cfg(unix)]
    fn write_stub_binary(
        dir: &std::path::Path,
        name: &str,
        info: &ShippedBinaryBuildInfo,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join(name);
        let payload = serde_json::to_string(info).expect("serialize build info");
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--build-info-json\" ]; then\n  printf '%s\\n' '{}'\n  exit 0\nfi\nexit 1\n",
            payload.replace('\'', "'\\''")
        );
        std::fs::write(&path, script).expect("write stub binary");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod stub binary");
        path
    }

    fn musl_provenance(sha: &str, path: &str) -> TrialProvenance {
        TrialProvenance {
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

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end #4790 provenance test exercises shipped musl binary, wrong target, linked fallback, reuse, cache, and sandbox in one fixture"
    )]
    fn shipped_musl_binary_provenance_rejects_wrong_target_linked_fallback_reuse_cache_and_sandbox()
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let head = "1111111111111111111111111111111111111111";

        let base_musl = ShippedBinaryBuildInfo {
            allocator: "system".to_owned(),
            profile: "release".to_owned(),
            pgo_corpus_sha256: None,
            symbol_ordering: false,
            target_triple: SHIPPED_LINUX_MUSL_TARGET.to_owned(),
            commit_sha: head.to_owned(),
            tree_dirty: false,
        };
        let peak_musl = ShippedBinaryBuildInfo {
            allocator: "mimalloc".to_owned(),
            pgo_corpus_sha256: Some("a".repeat(64)),
            symbol_ordering: true,
            ..base_musl.clone()
        };
        let wrong_target_gnu = ShippedBinaryBuildInfo {
            target_triple: "x86_64-unknown-linux-gnu".to_owned(),
            ..base_musl.clone()
        };

        let base_bin = write_stub_binary(tmp.path(), "foxhound-base-musl", &base_musl);
        let peak_bin = write_stub_binary(tmp.path(), "foxhound-peak-musl", &peak_musl);
        let gnu_bin = write_stub_binary(tmp.path(), "foxhound-base-gnu", &wrong_target_gnu);

        // 1. Valid shipped Linux musl binaries pass publishable verification.
        let verified =
            verify_requested_shipped_binaries(Some(&base_bin), Some(&peak_bin), head, true)
                .expect("shipped musl base+peak must pass publishable check");
        assert_eq!(
            verified
                .base
                .as_ref()
                .expect("base")
                .build_info
                .target_triple,
            SHIPPED_LINUX_MUSL_TARGET
        );

        // 2. Wrong target (glibc instead of shipped musl) is rejected for publishable runs
        //    but preserved for exploratory (publishable = false) runs.
        let wrong_err = verify_shipped_binary(&gnu_bin, CompileAxis::Base, head, true)
            .expect_err("wrong target triple must fail closed for publishable claims")
            .to_string();
        assert!(
            wrong_err.contains(SHIPPED_LINUX_MUSL_TARGET),
            "expected musl target diagnostic, got: {wrong_err}"
        );
        let exploratory_gnu = verify_shipped_binary(&gnu_bin, CompileAxis::Base, head, false)
            .expect("exploratory run must preserve non-musl binary metadata");
        assert_eq!(
            exploratory_gnu.build_info.target_triple,
            "x86_64-unknown-linux-gnu"
        );

        // 3. Baseline0Request threads external base_bin / peak_bin and lifecycle into CompareRequest.
        let cal = goodfetch_bench::calibration::load_builtin_calibration();
        let req = Baseline0Request {
            base_bin: Some(base_bin.clone()),
            peak_bin: Some(peak_bin.clone()),
            lifecycle: LifecycleKind::Cold,
            ..Baseline0Request::default()
        };
        let plan = plan_baseline_0_campaign(&cal, &req);
        let cmp_req = build_baseline_0_layer3_compare_request(
            &req,
            &plan,
            NetworkLatencyProfile::Rtt0,
            tmp.path().join("layer3.ndjson"),
        );
        assert_eq!(cmp_req.base_bin.as_deref(), Some(base_bin.as_path()));
        assert_eq!(cmp_req.peak_bin.as_deref(), Some(peak_bin.as_path()));
        assert_eq!(cmp_req.lifecycle, LifecycleKind::Cold);

        // 4. Trial-level provenance audit accepts clean shipped musl evidence.
        let mut clean_fh = make_trial("raw", "foxhound", "foxhound", 4, 0, "t0", 100.0, 100.0, 100);
        clean_fh.provenance = Some(musl_provenance(
            "sha256:1111111111111111111111111111111111111111111111111111111111111111",
            "/opt/goodfetch/bin/foxhound-peak-musl",
        ));
        let clean_audit =
            audit_trials_provenance(&[clean_fh.clone()], ExecutionClass::StrictExclusive);
        assert!(
            clean_audit.claim_eligible,
            "clean musl trial must be eligible: {:?}",
            clean_audit.violations
        );
        assert!(clean_audit.publishable);
        assert_eq!(clean_audit.violations, Vec::new());

        // 5. Wrong target, linked fallback, undeclared binary reuse, missing executable cache
        //    evidence, and mismatched browser sandbox all reject publishable claims while
        //    preserving exploratory evidence under DevIsolated.
        let mut wrong_target_trial = clean_fh.clone();
        wrong_target_trial
            .provenance
            .as_mut()
            .expect("prov")
            .binary_target_triple = Some("x86_64-unknown-linux-gnu".to_owned());
        let wt_strict = audit_trials_provenance(
            &[wrong_target_trial.clone()],
            ExecutionClass::StrictExclusive,
        );
        assert!(!wt_strict.claim_eligible);
        assert!(
            wt_strict
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::WrongBinaryTarget)
        );
        let wt_dev = audit_trials_provenance(&[wrong_target_trial], ExecutionClass::DevIsolated);
        assert!(!wt_dev.publishable);
        assert_eq!(wt_dev.preserved_exploratory_trials, 1);

        let mut linked_trial = clean_fh.clone();
        linked_trial
            .provenance
            .as_mut()
            .expect("prov")
            .used_linked_fallback = true;
        let lf_strict =
            audit_trials_provenance(&[linked_trial.clone()], ExecutionClass::StrictExclusive);
        assert!(!lf_strict.claim_eligible);
        assert!(
            lf_strict
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::LinkedFallbackDisallowed)
        );
        let lf_dev = audit_trials_provenance(&[linked_trial], ExecutionClass::DevIsolated);
        assert_eq!(lf_dev.preserved_exploratory_trials, 1);

        // Undeclared binary reuse across Base and Peak compile axes with the same binary sha256.
        let mut base_reuse = clean_fh.clone();
        base_reuse.key.compile_axis = CompileAxis::Base;
        base_reuse.key.attempt_id = "base-reuse".to_owned();
        let reuse_strict = audit_trials_provenance(
            &[clean_fh.clone(), base_reuse],
            ExecutionClass::StrictExclusive,
        );
        assert!(!reuse_strict.claim_eligible);
        assert!(
            reuse_strict
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::UndeclaredBinaryReuse),
            "reusing identical binary digest across Base and Peak must be rejected: {:?}",
            reuse_strict.violations
        );

        // Missing executable cache evidence when Cold page cache is requested.
        let mut missing_cache = clean_fh.clone();
        missing_cache
            .provenance
            .as_mut()
            .expect("prov")
            .executable_cache_evidence = ExecutableCacheEvidence::Missing {
            reason: "drop_caches not confirmed".to_owned(),
        };
        let mc_strict = audit_trials_provenance(&[missing_cache], ExecutionClass::StrictExclusive);
        assert!(!mc_strict.claim_eligible);
        assert!(
            mc_strict
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::MissingExecutableCacheEvidence)
        );

        // Mismatched browser sandbox between paired arms (Full vs Disabled).
        let mut sb_cand = make_trial(
            "rendered", "foxhound", "foxhound", 4, 0, "t0", 120.0, 120.0, 50,
        );
        let mut sb_cand_prov = musl_provenance(
            "sha256:2222222222222222222222222222222222222222222222222222222222222222",
            "/opt/goodfetch/bin/foxhound-peak-musl",
        );
        sb_cand_prov.expected_browser_sandbox = Some(SandboxCondition::Full);
        sb_cand_prov.observed_browser_sandbox = Some(SandboxCondition::Full);
        sb_cand.provenance = Some(sb_cand_prov);

        let mut sb_rival = make_trial(
            "rendered",
            "playwright",
            "playwright",
            4,
            0,
            "t0",
            110.0,
            110.0,
            50,
        );
        sb_rival.key.attempt_id = "playwright-sb-mismatch".to_owned();
        let mut sb_rival_prov = musl_provenance(
            "sha256:3333333333333333333333333333333333333333333333333333333333333333",
            "/opt/playwright/node",
        );
        sb_rival_prov.binary_target_triple = None;
        sb_rival_prov.expected_browser_sandbox = Some(SandboxCondition::Full);
        sb_rival_prov.observed_browser_sandbox = Some(SandboxCondition::Disabled);
        sb_rival.provenance = Some(sb_rival_prov);

        let sb_strict =
            audit_trials_provenance(&[sb_cand, sb_rival], ExecutionClass::StrictExclusive);
        assert!(!sb_strict.claim_eligible);
        assert!(
            sb_strict
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::MismatchedBrowserSandbox),
            "mismatched browser sandbox must fail closed: {:?}",
            sb_strict.violations
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end #4790 Spider test exercises build/guarantee separation, all three allocators, primary preselection, and cache independence"
    )]
    fn spider_build_separated_from_guarantees_shows_all_three_allocators_and_preselects_primary() {
        use goodfetch_bench::competitor::{
            GuaranteeAxis, RowClass, TargetOs, default_registry_dir, default_workspace_root,
            load_competitor_dir, validate_manifest,
        };
        use goodfetch_bench::stats::{
            ClaimsManifest, PreRegisteredClaim, PrimaryMetric, audit_spider_http_claims_primary,
        };
        use goodfetch_bench::views::spider_documented_primary_allocator;

        let ws = default_workspace_root();
        let spider =
            load_competitor_dir(&default_registry_dir(&ws).join("spider"), &ws).expect("spider");

        // 1. Build selection is strictly separated from guarantee selection:
        //    Peak x Default and Peak x Matched must share identical build settings.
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

        // Mutating peak_default to a different allocator than peak_matched must be rejected
        // by validate_manifest because guarantee selection must never switch builds.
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

        // 2. All three allocators (system, jemalloc, mimalloc) are declared as build variants
        //    under identical guarantees and resolve to distinct target directories.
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

        // 3. Workload-preselected documented primary: jemalloc for pure HTTP crawls,
        //    mimalloc for parsing/extraction HTTP crawls.
        assert_eq!(
            spider.manifest.documented_primary_allocator("raw"),
            Some("jemalloc")
        );
        assert_eq!(
            spider.manifest.documented_primary_allocator("polite"),
            Some("jemalloc")
        );
        assert_eq!(
            spider.manifest.documented_primary_allocator("handled"),
            Some("mimalloc")
        );
        assert_eq!(
            spider.manifest.documented_primary_allocator("extraction"),
            Some("mimalloc")
        );
        assert_eq!(spider_documented_primary_allocator("raw"), "jemalloc");
        assert_eq!(spider_documented_primary_allocator("handled"), "mimalloc");

        // 4. Claimed Spider HTTP rows lacking one of {system, jemalloc, mimalloc} under identical
        //    guarantees are rejected; showing all 3 under identical guarantees passes.
        let mk_spider = |alloc: &str, axis: CompileAxis, sha: &str| {
            let mut t = make_trial("raw", "spider", "spider", 4, 0, "t0", 100.0, 100.0, 100);
            t.key.compile_axis = axis;
            t.key.guarantee_axis = GuaranteeAxis::Matched;
            t.key.allocator = Some(alloc.to_owned());
            t.key.attempt_id = format!("spider-{alloc}");
            let mut p = musl_provenance(sha, &format!("/opt/spider-{alloc}"));
            p.binary_target_triple = None;
            t.provenance = Some(p);
            t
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

        let complete =
            audit_trials_provenance(&[sp_sys, sp_je, sp_mi], ExecutionClass::StrictExclusive);
        assert!(
            complete.claim_eligible,
            "all 3 spider allocators under identical guarantees must pass: {:?}",
            complete.violations
        );

        // 5. Primary Spider claim with wrong allocator (mimalloc on pure-crawl `raw`) is rejected.
        let wrong_primary_manifest = ClaimsManifest {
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
        let wrong_primary_violations = audit_spider_http_claims_primary(&wrong_primary_manifest);
        assert!(
            wrong_primary_violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::WrongSpiderPrimaryAllocator),
            "raw pure-crawl Spider primary must require jemalloc: {wrong_primary_violations:?}"
        );

        let mut right_primary_manifest = wrong_primary_manifest;
        right_primary_manifest.claims[0].rival_allocator = Some("jemalloc".to_owned());
        assert_eq!(
            audit_spider_http_claims_primary(&right_primary_manifest),
            Vec::new()
        );

        // 6. Cold, warm, and document-cache states stay independent (mixing cold vs warm
        //    document cache within the same paired block is rejected).
        let mut dc_cold = make_trial("raw", "foxhound", "foxhound", 4, 0, "t0", 100.0, 100.0, 100);
        dc_cold.provenance = Some(musl_provenance("sha256:dc1", "/opt/fh-peak"));
        let mut dc_warm = make_trial("raw", "scrapy", "scrapy", 4, 0, "t0", 100.0, 100.0, 100);
        let mut warm_prov = musl_provenance("sha256:dc2", "/opt/scrapy");
        warm_prov.binary_target_triple = None;
        warm_prov.document_cache_state = Some(DocumentCacheState::Warm);
        dc_warm.provenance = Some(warm_prov);
        let mixed_cache =
            audit_trials_provenance(&[dc_cold, dc_warm], ExecutionClass::StrictExclusive);
        assert!(!mixed_cache.claim_eligible);
        assert!(
            mixed_cache
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::MixedCacheStates)
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end #4790 guarantee test exercises declared guarantees, clean-stop totals, recovery exclusion, version tracks, and Default pacing override"
    )]
    fn guarantees_clean_stop_recovery_exclusion_version_tracks_and_default_pacing_override() {
        use goodfetch_bench::competitor::GuaranteeAxis;
        use goodfetch_bench::first_party::{
            EngineTransportMode, foxhound_settings_for_scenario,
            validate_foxhound_default_settings_preserve_normal_work,
        };
        use goodfetch_bench::types::{
            ComparisonVersionTrack, DefaultPacingOverride, RecoveryCapability,
            UnavoidableCleanStopWork,
        };

        // 1. Missing required guarantee fails closed.
        let mut missing_g = make_trial(
            "polite", "foxhound", "foxhound", 4, 0, "t0", 100.0, 100.0, 100,
        );
        let mut p_g = musl_provenance("sha256:g1", "/opt/fh-peak");
        p_g.required_guarantees = vec![
            "respects-robots-txt".to_owned(),
            "clean-stop-drain".to_owned(),
        ];
        p_g.declared_guarantees = vec!["respects-robots-txt".to_owned()];
        missing_g.provenance = Some(p_g);
        let g_audit = audit_trials_provenance(&[missing_g], ExecutionClass::StrictExclusive);
        assert!(
            g_audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::MissingDeclaredGuarantees)
        );

        // 2. Unavoidable extra clean-stop work in a simple visit must be counted in totals
        //    (included_in_totals == true and wall_ms >= extra_wall_ms).
        let mut counted_cs =
            make_trial("raw", "foxhound", "foxhound", 4, 0, "t0", 125.0, 125.0, 100);
        let mut p_cs_ok = musl_provenance("sha256:cs1", "/opt/fh-peak");
        p_cs_ok.unavoidable_clean_stop_work = Some(UnavoidableCleanStopWork {
            extra_wall_ms: 15.0,
            extra_cpu_seconds: 0.01,
            extra_io_ops: 2,
            included_in_totals: true,
            reason: "mandatory run-state batch flush on clean stop".to_owned(),
        });
        counted_cs.provenance = Some(p_cs_ok);
        assert!(
            audit_trials_provenance(&[counted_cs.clone()], ExecutionClass::StrictExclusive)
                .claim_eligible
        );

        let mut excluded_cs = counted_cs;
        excluded_cs
            .provenance
            .as_mut()
            .expect("prov")
            .unavoidable_clean_stop_work
            .as_mut()
            .expect("cs")
            .included_in_totals = false;
        let cs_audit = audit_trials_provenance(&[excluded_cs], ExecutionClass::StrictExclusive);
        assert!(
            cs_audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::ExcludedCleanStopWork)
        );

        // 3. Tool lacking required recovery is recorded in excluded_tools and rejected from ranking.
        let mut no_rec = make_trial(
            "recovery", "rival-x", "rival-x", 4, 0, "t0", 50.0, 50.0, 100,
        );
        let mut p_nr = musl_provenance("sha256:nr1", "/opt/rival-x");
        p_nr.binary_target_triple = None;
        p_nr.recovery_capability = Some(RecoveryCapability::Lacking {
            required: "crash-resume-checkpoint".to_owned(),
            reason: "in-memory frontier cannot resume after clean or crash stop".to_owned(),
        });
        no_rec.provenance = Some(p_nr);
        let rec_audit = audit_trials_provenance(&[no_rec], ExecutionClass::StrictExclusive);
        assert!(!rec_audit.claim_eligible);
        assert_eq!(rec_audit.excluded_tools.len(), 1);
        assert_eq!(rec_audit.excluded_tools[0].arm, "rival-x");
        assert!(
            rec_audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::LackingRequiredRecovery)
        );

        // 4. Mixing historical and functional versions is rejected fail-closed.
        let mut hist = make_trial("raw", "foxhound", "foxhound", 4, 0, "t0", 100.0, 100.0, 100);
        let mut p_hist = musl_provenance("sha256:v1", "/opt/fh-hist");
        p_hist.version_track = Some(ComparisonVersionTrack::Historical);
        hist.provenance = Some(p_hist);
        let mut func = make_trial("raw", "spider", "spider", 4, 0, "t0", 90.0, 90.0, 100);
        let mut p_func = musl_provenance("sha256:v2", "/opt/sp-func");
        p_func.binary_target_triple = None;
        p_func.version_track = Some(ComparisonVersionTrack::Functional);
        func.provenance = Some(p_func);
        let vt_audit = audit_trials_provenance(&[hist, func], ExecutionClass::StrictExclusive);
        assert!(
            vt_audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::MixedVersionTrack)
        );

        // 5. Default preserves all normal work with ONLY the declared pacing override.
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
        .expect(
            "Default Foxhound settings must preserve all normal work with pacing-only override",
        );

        // Weakening a non-pacing control (e.g. turning durability off at Default) must fail.
        let mut weakened_settings = default_settings.settings_json.clone();
        weakened_settings["run_state"]["durability"] = serde_json::json!("off");
        let weakened_errs = validate_foxhound_default_settings_preserve_normal_work(
            &weakened_settings,
            &pacing_only,
        )
        .expect_err("weakening run_state.durability at Default must fail closed");
        assert!(
            weakened_errs.iter().any(|e| e.contains("durability")),
            "expected durability diagnostic, got: {weakened_errs:?}"
        );

        let mut bad_default_trial = make_trial(
            "raw", "foxhound", "foxhound", 16, 0, "t0", 100.0, 100.0, 100,
        );
        bad_default_trial.key.guarantee_axis = GuaranteeAxis::Default;
        let mut p_def = musl_provenance("sha256:def1", "/opt/fh-peak");
        p_def.default_pacing_override = Some(DefaultPacingOverride {
            declared_delay_ms: Some(0),
            declared_domain_concurrency: Some(16),
            normal_work_preserved: false,
            weakened_non_pacing_controls: vec!["run_state.durability=off".to_owned()],
        });
        bad_default_trial.provenance = Some(p_def);
        let def_audit =
            audit_trials_provenance(&[bad_default_trial], ExecutionClass::StrictExclusive);
        assert!(
            def_audit
                .violations
                .iter()
                .any(|v| v.kind == ProvenanceViolationKind::UnauthorizedDefaultWorkWeakening)
        );
    }
}

mod reconcile_report_and_release_gate_4791 {
    use super::*;
    use goodfetch_bench::calibration::MarginConvention;
    use goodfetch_bench::release_gate::{
        InconclusivePromotionDecision, adverse_ci_endpoint_requires_owner_decision,
        inconclusive_previous_requires_owner_decision,
    };
    use goodfetch_bench::stats::StandingComparison;

    fn calibrated_config() -> CalibrationConfig {
        CalibrationConfig {
            calibrated: true,
            source: "ccx53-4791-fixture".to_owned(),
            blocks: 12,
            ..load_builtin_calibration()
        }
    }

    fn synthetic_previous_standing(
        metric: PrimaryMetric,
        ci95_log_low: f64,
        ci95_log_high: f64,
        verdict: StandingVerdict,
    ) -> StandingComparison {
        let bounds = goodfetch_bench::calibration::LiteralMarginBounds::from_relative_margin(
            0.05,
            metric.higher_is_better(),
        );
        StandingComparison {
            claim_id: Some("foxhound-vs-previous".to_owned()),
            campaign: "c-4791".to_owned(),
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
            candidate_completion_rate: 1.0,
            rival_completion_rate: 1.0,
            candidate_completion_ci95: None,
            rival_completion_ci95: None,
            candidate_feasibility: goodfetch_bench::stats::FeasibilityStatus::MeetsFloor,
            rival_feasibility: goodfetch_bench::stats::FeasibilityStatus::MeetsFloor,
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

    #[test]
    fn literal_adverse_endpoint_distinguishes_91_102_vs_95_102_throughput_and_above_105_vs_105_cost()
     {
        // Reference 100, 5% margin:
        // Throughput 91-102 -> adverse end 91 < 95 -> requires owner review.
        assert!(adverse_ci_endpoint_requires_owner_decision(
            PrimaryMetric::ThroughputVerifiedPerSec,
            0.05,
            (91.0_f64 / 100.0).ln(),
        ));
        let tp_91_102 = synthetic_previous_standing(
            PrimaryMetric::ThroughputVerifiedPerSec,
            (91.0_f64 / 100.0).ln(),
            (102.0_f64 / 100.0).ln(),
            StandingVerdict::Inconclusive,
        );
        assert!(inconclusive_previous_requires_owner_decision(&tp_91_102));

        // Throughput 95-102 -> adverse end == 95 (not strictly beyond 5%) -> NO owner review needed.
        assert!(!adverse_ci_endpoint_requires_owner_decision(
            PrimaryMetric::ThroughputVerifiedPerSec,
            0.05,
            (95.0_f64 / 100.0).ln(),
        ));
        let tp_95_102 = synthetic_previous_standing(
            PrimaryMetric::ThroughputVerifiedPerSec,
            (95.0_f64 / 100.0).ln(),
            (102.0_f64 / 100.0).ln(),
            StandingVerdict::Inconclusive,
        );
        assert!(!inconclusive_previous_requires_owner_decision(&tp_95_102));

        // Cost (lower-is-better): upper cost endpoint strictly above 105 (e.g. 105.5) ->
        // favorable log-ratio = ln(100 / 105.5) = -ln(1.055) < -ln(1.05) -> requires owner review.
        assert!(adverse_ci_endpoint_requires_owner_decision(
            PrimaryMetric::ComputeDensityUsdPer1k,
            0.05,
            (100.0_f64 / 105.5).ln(),
        ));
        let cost_above_105 = synthetic_previous_standing(
            PrimaryMetric::ComputeDensityUsdPer1k,
            (100.0_f64 / 105.5).ln(),
            (100.0_f64 / 98.0).ln(),
            StandingVerdict::Inconclusive,
        );
        assert!(inconclusive_previous_requires_owner_decision(
            &cost_above_105
        ));

        // Cost upper endpoint exactly 105 -> favorable log-ratio = ln(100 / 105) == -ln(1.05) -> NO review needed.
        assert!(!adverse_ci_endpoint_requires_owner_decision(
            PrimaryMetric::ComputeDensityUsdPer1k,
            0.05,
            (100.0_f64 / 105.0).ln(),
        ));
        let cost_exact_105 = synthetic_previous_standing(
            PrimaryMetric::ComputeDensityUsdPer1k,
            (100.0_f64 / 105.0).ln(),
            (100.0_f64 / 98.0).ln(),
            StandingVerdict::Inconclusive,
        );
        assert!(!inconclusive_previous_requires_owner_decision(
            &cost_exact_105
        ));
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
            let mut prev = make_trial(
                "raw", "foxhound", "foxhound", 16, block, "t0", 1000.0, 1000.0, 100,
            );
            prev.usage.cpu = Metric::Measured(CpuUsage {
                user_seconds: 8.0,
                system_seconds: 2.0,
            });
            prev.usage.ram_gb_seconds = Metric::Measured(1.0);

            let mut cand = prev.clone();
            match metric {
                PrimaryMetric::ThroughputVerifiedPerSec => {
                    // Throughput ratio = prev_window / cand_window = scale.
                    cand.window_ms = 1000.0 / scale;
                    cand.wall_ms = cand.window_ms;
                }
                PrimaryMetric::ComputeDensityUsdPer1k => {
                    // Cost ratio = cand_cost / prev_cost = scale.
                    cand.usage.cpu = Metric::Measured(CpuUsage {
                        user_seconds: 8.0 * scale,
                        system_seconds: 2.0 * scale,
                    });
                    cand.usage.ram_gb_seconds = Metric::Measured(1.0 * scale);
                }
                _ => {}
            }
            planned_blocks.push(cand.planned_block_join_key());
            candidate_trials.push(cand);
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

        ReleaseGateInput {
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
            calibration: Some(calibrated_config()),
            calibration_path: None,
            regression_waivers: Vec::new(),
            inconclusive_promotion_decisions: Vec::new(),
            evaluated_on: Some("2026-12-13".to_owned()),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "exercises throughput/cost adverse CI boundaries, owner approval/expiry, first baseline, and uncalibrated separation end-to-end"
    )]
    #[test]
    fn release_gate_inconclusive_previous_requires_dated_owner_decision_only_when_adverse_ci_exceeds_margin()
     {
        // Throughput blocks producing Inconclusive Standing whose 95% CI adverse end drops below 95% (~0.91..1.02).
        let tp_adverse = make_paired_previous_input(
            PrimaryMetric::ThroughputVerifiedPerSec,
            &[
                0.88, 0.90, 0.92, 0.94, 0.96, 0.97, 0.99, 1.00, 1.01, 1.02, 1.03, 1.04,
            ],
        );
        let blocked = evaluate_release_gate_input(&tp_adverse, ReleaseGateMode::Release);
        assert_eq!(blocked.standings.len(), 1);
        assert_eq!(blocked.standings[0].verdict, StandingVerdict::Inconclusive);
        assert!(
            blocked.standings[0].ci95_log_low.expect("ci95_log_low") < 0.95_f64.ln(),
            "expected adverse CI endpoint strictly below 0.95, got {:?}",
            blocked.standings[0].ci95_log_low
        );
        assert_eq!(blocked.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            blocked
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "inconclusive_promotion_decision_required"),
            "expected inconclusive_promotion_decision_required blocker, got {:?}",
            blocked.blocking_reasons
        );

        // Supplying a valid dated owner decision authorizes promotion while preserving Inconclusive Standing.
        let mut approved = tp_adverse.clone();
        approved
            .inconclusive_promotion_decisions
            .push(InconclusivePromotionDecision {
                product: "foxhound".to_owned(),
                family: "raw".to_owned(),
                primary_metric: Some(PrimaryMetric::ThroughputVerifiedPerSec),
                approved_by: "Jbmanllr".to_owned(),
                approved_on: "2026-12-12".to_owned(),
                expires_on: "2026-12-20".to_owned(),
                reason: "variance reviewed under #4791; promoting rc".to_owned(),
            });
        let passed = evaluate_release_gate_input(&approved, ReleaseGateMode::Release);
        assert_eq!(
            passed.decision,
            ReleaseGateDecisionKind::Pass,
            "valid dated owner decision should unblock promotion: {:?}",
            passed.blocking_reasons
        );
        assert_eq!(
            passed.standings[0].verdict,
            StandingVerdict::Inconclusive,
            "Standing must remain Inconclusive even after owner decision"
        );

        // An expired owner decision must be rejected.
        let mut expired = approved.clone();
        expired.inconclusive_promotion_decisions[0].expires_on = "2026-12-12".to_owned();
        let expired_res = evaluate_release_gate_input(&expired, ReleaseGateMode::Release);
        assert_eq!(expired_res.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            expired_res
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "inconclusive_promotion_decision_required"
                    && r.message.contains("expired")),
            "expected expired owner decision rejection, got {:?}",
            expired_res.blocking_reasons
        );

        // Throughput blocks producing Inconclusive Standing (TOST crosses +5%) whose 95% CI adverse end stays >= 0.95:
        // NO owner decision required!
        let tp_safe = make_paired_previous_input(
            PrimaryMetric::ThroughputVerifiedPerSec,
            &[
                0.96, 0.97, 0.99, 1.01, 1.03, 1.04, 1.05, 1.06, 1.07, 1.08, 1.09, 1.10,
            ],
        );
        let safe_res = evaluate_release_gate_input(&tp_safe, ReleaseGateMode::Release);
        assert_eq!(safe_res.standings[0].verdict, StandingVerdict::Inconclusive);
        assert!(
            safe_res.standings[0].ci95_log_low.expect("ci95_log_low") >= 0.95_f64.ln(),
            "expected adverse CI endpoint >= 0.95, got {:?}",
            safe_res.standings[0].ci95_log_low
        );
        assert_eq!(
            safe_res.decision,
            ReleaseGateDecisionKind::Pass,
            "inconclusive standing with adverse endpoint >= 95% must not require owner decision: {:?}",
            safe_res.blocking_reasons
        );

        // Cost (lower-is-better) blocks producing Inconclusive Standing whose upper cost endpoint exceeds 105%:
        let cost_adverse = make_paired_previous_input(
            PrimaryMetric::ComputeDensityUsdPer1k,
            &[
                1.12, 1.10, 1.08, 1.06, 1.04, 1.03, 1.01, 1.00, 0.99, 0.98, 0.97, 0.96,
            ],
        );
        let cost_blocked = evaluate_release_gate_input(&cost_adverse, ReleaseGateMode::Release);
        assert_eq!(
            cost_blocked.standings[0].verdict,
            StandingVerdict::Inconclusive
        );
        assert!(
            cost_blocked.standings[0]
                .ci95_log_low
                .expect("ci95_log_low")
                < -(1.05_f64.ln()),
            "expected adverse cost CI endpoint strictly above 105%, got {:?}",
            cost_blocked.standings[0].ci95_log_low
        );
        assert_eq!(cost_blocked.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            cost_blocked
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "inconclusive_promotion_decision_required")
        );

        // Cost (lower-is-better) blocks producing Inconclusive Standing whose upper cost endpoint stays <= 105%:
        let cost_safe = make_paired_previous_input(
            PrimaryMetric::ComputeDensityUsdPer1k,
            &[
                1.04, 1.03, 1.01, 0.99, 0.97, 0.96, 0.95, 0.94, 0.93, 0.92, 0.91, 0.90,
            ],
        );
        let cost_safe_res = evaluate_release_gate_input(&cost_safe, ReleaseGateMode::Release);
        assert_eq!(
            cost_safe_res.standings[0].verdict,
            StandingVerdict::Inconclusive
        );
        assert!(
            cost_safe_res.standings[0]
                .ci95_log_low
                .expect("ci95_log_low")
                >= -(1.05_f64.ln()),
            "expected adverse cost CI endpoint <= 105%, got {:?}",
            cost_safe_res.standings[0].ci95_log_low
        );
        assert_eq!(
            cost_safe_res.decision,
            ReleaseGateDecisionKind::Pass,
            "inconclusive cost standing with upper endpoint <= 105% must not require owner decision: {:?}",
            cost_safe_res.blocking_reasons
        );

        // First baseline (no @previous trials): passes with baseline_established and no previous comparison.
        let mut first_baseline = tp_adverse.clone();
        first_baseline.previous_release_trials.clear();
        first_baseline.claims_manifest = None;
        let baseline_res = evaluate_release_gate_input(&first_baseline, ReleaseGateMode::Release);
        assert_eq!(baseline_res.decision, ReleaseGateDecisionKind::Pass);
        assert_eq!(baseline_res.standings, Vec::new());
        assert!(baseline_res.baseline_established.is_some());

        // Uncalibrated config remains a separate blocker without conflating inconclusive decision checkpoint.
        let mut uncal = tp_adverse.clone();
        uncal.calibration = Some(load_builtin_calibration());
        let uncal_res = evaluate_release_gate_input(&uncal, ReleaseGateMode::Release);
        assert_eq!(
            uncal_res.decision,
            ReleaseGateDecisionKind::InsufficientData
        );
        assert!(
            uncal_res
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "uncalibrated_config")
        );
        assert!(
            !uncal_res
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "inconclusive_promotion_decision_required"),
            "uncalibrated evidence must report its own calibration blocker rather than asking for inconclusive owner review"
        );
    }

    #[expect(
        clippy::too_many_lines,
        reason = "verifies rival-only trial/action failures, invalid witness blocking, non-blocking rival timing miss, and proven regression waiver separation"
    )]
    #[test]
    fn rival_only_failures_remove_eligibility_without_vetoing_goodfetch_while_real_blockers_hold() {
        use goodfetch_bench::witness::action::evaluate_action_witness_file;

        // 1. Rival fails trials (0 verified + false_success + !same_work_ok) while Goodfetch passes cleanly:
        //    must NOT block Goodfetch release, must surface non-blocking rival_failures with eligible_for_ranking=false.
        let mut trials = Vec::new();
        let mut planned_blocks = Vec::new();
        for block in 0..12u32 {
            let fox = make_trial(
                "raw", "foxhound", "foxhound", 16, block, "t0", 200.0, 200.0, 100,
            );
            let mut spider =
                make_trial("raw", "spider", "spider", 16, block, "t0", 120.0, 120.0, 0);
            spider.same_work_ok = false;
            spider.oracle_ok = false;
            spider.false_success_count = 3;
            spider.failed_reason = Some("rival crashed before delivery".to_owned());
            planned_blocks.push(fox.planned_block_join_key());
            trials.push(fox);
            trials.push(spider);
        }

        let claim = PreRegisteredClaim {
            id: Some("foxhound-vs-spider-raw".to_owned()),
            candidate_arm: "foxhound".to_owned(),
            rival_arm: "spider".to_owned(),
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

        let rival_fail_input = ReleaseGateInput {
            candidate_version: "0.2.0".to_owned(),
            required_products: vec!["foxhound".to_owned()],
            required_families: BTreeMap::from([("foxhound".to_owned(), vec!["raw".to_owned()])]),
            candidate_trials: trials,
            candidate_trials_path: None,
            previous_release_trials: Vec::new(),
            previous_release_trials_path: None,
            claims: vec!["foxhound-vs-spider-raw".to_owned()],
            claims_manifest: Some(ClaimsManifest {
                claims: vec![claim.clone()],
                planned_blocks: planned_blocks.clone(),
            }),
            claims_manifest_path: None,
            rate_card: ComputeRateCard::default_public(),
            rope_delta: 0.05,
            declared_views_valid: Some(true),
            calibration: Some(calibrated_config()),
            calibration_path: None,
            regression_waivers: Vec::new(),
            inconclusive_promotion_decisions: Vec::new(),
            evaluated_on: Some("2026-12-13".to_owned()),
        };

        let res = evaluate_release_gate_input(&rival_fail_input, ReleaseGateMode::Release);
        assert_eq!(
            res.decision,
            ReleaseGateDecisionKind::Pass,
            "rival-only failure must NOT veto Goodfetch release: {:?}",
            res.blocking_reasons
        );
        assert_eq!(res.blocking_reasons, Vec::new());
        assert!(
            !res.rival_failures.is_empty(),
            "rival-only failures must be surfaced in rival_failures"
        );
        assert!(
            res.rival_failures
                .iter()
                .all(|f| f.competitor == "spider" && !f.eligible_for_ranking),
            "every rival failure must name spider and remove ranking eligibility: {:?}",
            res.rival_failures
        );
        assert_eq!(
            res.standings[0].rival_feasibility,
            goodfetch_bench::stats::FeasibilityStatus::BelowFloor
        );
        assert_ne!(res.standings[0].verdict, StandingVerdict::Behind);

        // 2. Rival action failure (tool_failed + contradicted success, zero invalid observations)
        //    alongside passing Collie must NOT block Goodfetch; invalid observation STILL blocks!
        let fixtures = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/action_witness");
        let collie_pos = evaluate_action_witness_file(&fixtures.join("positive_guard_on.json"))
            .expect("positive fixture");
        let mut rival_mixed = evaluate_action_witness_file(
            &fixtures.join("negative_mixed_outcomes_and_invalid_observation.json"),
        )
        .expect("mixed fixture");
        // Clear invalid_observation first so it is a pure rival tool/false-success failure.
        rival_mixed.totals.invalid_observation = 0;
        rival_mixed.totals.planned_tasks = rival_mixed.totals.accounted_tasks();
        rival_mixed.task_outcomes.retain(|o| {
            o.kind != goodfetch_bench::collie_actions::ActionTaskOutcomeKind::InvalidObservation
        });

        let mut action_trials = Vec::new();
        for block in 0..12u32 {
            let mut c = make_trial(
                "collie", "collie", "collie", 1, block, "t0", 300.0, 300.0, 5,
            );
            c.action_witness = Some(collie_pos.clone());
            let mut pw = make_trial(
                "collie",
                "playwright",
                "playwright",
                1,
                block,
                "t0",
                250.0,
                250.0,
                2,
            );
            pw.false_success_count = rival_mixed.totals.reported_success_contradicted_by_site;
            pw.action_witness = Some(rival_mixed.clone());
            action_trials.push(c);
            action_trials.push(pw);
        }
        let action_input = ReleaseGateInput {
            candidate_version: "0.2.0".to_owned(),
            required_products: vec!["collie".to_owned()],
            required_families: BTreeMap::from([("collie".to_owned(), vec!["collie".to_owned()])]),
            candidate_trials: action_trials.clone(),
            candidate_trials_path: None,
            previous_release_trials: Vec::new(),
            previous_release_trials_path: None,
            claims: vec!["collie-actions".to_owned()],
            claims_manifest: None,
            claims_manifest_path: None,
            rate_card: ComputeRateCard::default_public(),
            rope_delta: 0.05,
            declared_views_valid: Some(true),
            calibration: Some(calibrated_config()),
            calibration_path: None,
            regression_waivers: Vec::new(),
            inconclusive_promotion_decisions: Vec::new(),
            evaluated_on: Some("2026-12-13".to_owned()),
        };
        let action_res =
            evaluate_release_gate_input(&action_input, ReleaseGateMode::PatchCorrectnessOnly);
        assert_eq!(
            action_res.decision,
            ReleaseGateDecisionKind::Pass,
            "rival-only action failure must not block Goodfetch: {:?}",
            action_res.blocking_reasons
        );
        assert!(
            action_res
                .rival_failures
                .iter()
                .any(|f| f.competitor == "playwright" && !f.eligible_for_ranking),
            "expected playwright rival failure surfaced: {:?}",
            action_res.rival_failures
        );

        // Now re-introduce an invalid observation on the rival witness -> invalid evidence MUST block!
        let mut invalid_witness_trials = action_trials;
        let raw_mixed = evaluate_action_witness_file(
            &fixtures.join("negative_mixed_outcomes_and_invalid_observation.json"),
        )
        .expect("mixed fixture");
        invalid_witness_trials[1].action_witness = Some(raw_mixed);
        let mut invalid_witness_input = action_input;
        invalid_witness_input.candidate_trials = invalid_witness_trials;
        let invalid_res = evaluate_release_gate_input(
            &invalid_witness_input,
            ReleaseGateMode::PatchCorrectnessOnly,
        );
        assert_eq!(
            invalid_res.decision,
            ReleaseGateDecisionKind::InsufficientData
        );
        assert!(
            invalid_res
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "action_invalid_observation"),
            "invalid witness observation must remain blocking: {:?}",
            invalid_res.blocking_reasons
        );

        // 3. Rival faster than Goodfetch (timing miss against rival): stays visible in behind_competitors
        //    WITHOUT blocking release!
        let mut timing_trials = Vec::new();
        for block in 0..12u32 {
            let fox = make_trial(
                "raw", "foxhound", "foxhound", 16, block, "t0", 250.0, 250.0, 100,
            );
            let spider = make_trial(
                "raw", "spider", "spider", 16, block, "t0", 100.0, 100.0, 100,
            );
            timing_trials.push(fox);
            timing_trials.push(spider);
        }
        let timing_input = ReleaseGateInput {
            candidate_trials: timing_trials,
            claims_manifest: Some(ClaimsManifest {
                claims: vec![claim],
                planned_blocks,
            }),
            ..rival_fail_input
        };
        let timing_res = evaluate_release_gate_input(&timing_input, ReleaseGateMode::Release);
        assert_eq!(
            timing_res.decision,
            ReleaseGateDecisionKind::Pass,
            "rival timing miss must NOT veto release: {:?}",
            timing_res.blocking_reasons
        );
        assert_eq!(timing_res.behind_competitors.len(), 1);
        assert_eq!(timing_res.behind_competitors[0].competitor, "spider");

        // 4. Proven @previous regression is NOT waived by an InconclusivePromotionDecision alone.
        let mut regressed =
            make_paired_previous_input(PrimaryMetric::ThroughputVerifiedPerSec, &[0.80; 12]);
        regressed
            .inconclusive_promotion_decisions
            .push(InconclusivePromotionDecision {
                product: "foxhound".to_owned(),
                family: "raw".to_owned(),
                primary_metric: None,
                approved_by: "Jbmanllr".to_owned(),
                approved_on: "2026-12-12".to_owned(),
                expires_on: "2026-12-20".to_owned(),
                reason: "inconclusive decision cannot waive a proven regression".to_owned(),
            });
        let reg_res = evaluate_release_gate_input(&regressed, ReleaseGateMode::Release);
        assert_eq!(reg_res.standings[0].verdict, StandingVerdict::Behind);
        assert_eq!(reg_res.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            reg_res
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "performance_regression"),
            "proven regression must still require a RegressionWaiver: {:?}",
            reg_res.blocking_reasons
        );
    }

    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end offline fixture suite reconciles all 5 required workloads and all 6 failure modes through real publish and release-gate file entry points"
    )]
    #[test]
    fn offline_fixture_reports_reconcile_all_five_workloads_and_six_failure_modes_across_publish_and_release_gate()
     {
        use std::collections::BTreeSet;
        use std::path::Path;

        use goodfetch_bench::calibration::CalibrationConfigError;
        use goodfetch_bench::compare::{
            COMPETITIVE_REPORT_SCHEMA_VERSION, CompetitiveReport, TargetsSummary,
        };
        use goodfetch_bench::identity::{
            HostIdentity, HostIdentityBuildParams, HostSystemMetadata,
        };
        use goodfetch_bench::publish::{
            DependentConclusionStatus, GitInspector, IsoDate, PublishError, PublishRequest,
            PublishVersion, REVIEW_WINDOWS_REL_PATH, compute_config_digest_from_parts,
            publish_run_with_git,
        };
        use goodfetch_bench::types::{
            CoreIsolationMode, DeliveryTiming, ExecutionClass, HostCapabilities, NetworkShaperMode,
            OptimizationFlag, OptionalCapabilities, OptionalCapabilityState, PageCacheMode,
            PgoDisclosure, RecoveryCapability, TransparentHugePagesState, TrialProvenance,
        };
        use goodfetch_bench::views::{
            OriginDispatchTimestamp, OriginPacingPolicy, evaluate_fixed_rate_work,
        };
        use goodfetch_bench::witness::action::evaluate_action_witness_file;

        const FIXTURE_COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

        struct FixtureGit {
            files: BTreeMap<(String, String), String>,
        }
        impl FixtureGit {
            fn new() -> Self {
                let mut files = BTreeMap::new();
                files.insert(
                    (
                        FIXTURE_COMMIT.to_owned(),
                        "goodfetch-bench/competitors/spider/competitor.toml".to_owned(),
                    ),
                    "name = \"spider\"\nversion = \"2.53.9\"\nlockfile = \"Cargo.lock\"\n"
                        .to_owned(),
                );
                files.insert(
                    (
                        FIXTURE_COMMIT.to_owned(),
                        "goodfetch-bench/competitors/spider/Cargo.lock".to_owned(),
                    ),
                    "[[package]]\nname = \"spider\"\nversion = \"2.53.9\"\n".to_owned(),
                );
                files.insert(
                    (
                        FIXTURE_COMMIT.to_owned(),
                        "goodfetch-bench/competitors/spider/adapter.rs".to_owned(),
                    ),
                    "fn main() {}\n".to_owned(),
                );
                files.insert(
                    (
                        FIXTURE_COMMIT.to_owned(),
                        "goodfetch-bench/competitors/playwright/competitor.toml".to_owned(),
                    ),
                    "name = \"playwright\"\nversion = \"1.64.1\"\nlockfile = \"pnpm-lock.yaml\"\n"
                        .to_owned(),
                );
                files.insert(
                    (
                        FIXTURE_COMMIT.to_owned(),
                        "goodfetch-bench/competitors/playwright/pnpm-lock.yaml".to_owned(),
                    ),
                    "'playwright@1.64.1':\n  version: 1.64.1\n".to_owned(),
                );
                files.insert(
                    (
                        FIXTURE_COMMIT.to_owned(),
                        "goodfetch-bench/competitors/playwright/adapter.mjs".to_owned(),
                    ),
                    "console.log('pw');\n".to_owned(),
                );
                Self { files }
            }
        }
        impl GitInspector for FixtureGit {
            fn version_commit(
                &self,
                _repo_root: &Path,
                _version: &PublishVersion,
            ) -> Result<String, PublishError> {
                Ok(FIXTURE_COMMIT.to_owned())
            }
            fn diff_files(
                &self,
                _repo_root: &Path,
                _from_commit: &str,
                _to_commit: &str,
            ) -> Result<Vec<String>, PublishError> {
                Ok(Vec::new())
            }
            fn is_on_main(&self, _repo_root: &Path, commit: &str) -> Result<bool, PublishError> {
                Ok(commit == FIXTURE_COMMIT)
            }
            fn file_at_commit(
                &self,
                _repo_root: &Path,
                commit: &str,
                rel_path: &str,
            ) -> Result<Option<String>, PublishError> {
                Ok(self
                    .files
                    .get(&(commit.to_owned(), rel_path.to_owned()))
                    .cloned())
            }
            fn list_dir_at_commit(
                &self,
                _repo_root: &Path,
                commit: &str,
                rel_dir: &str,
            ) -> Result<Vec<String>, PublishError> {
                let prefix = format!("{rel_dir}/");
                let mut out: Vec<String> = self
                    .files
                    .keys()
                    .filter(|(c, p)| c == commit && p.starts_with(&prefix))
                    .map(|(_, p)| p.clone())
                    .collect();
                out.sort();
                Ok(out)
            }
            fn dirty_files(&self, _repo_root: &Path) -> Result<Vec<String>, PublishError> {
                Ok(Vec::new())
            }
        }

        let fixture_host = || -> HostIdentity {
            let mut pinned = BTreeMap::new();
            pinned.insert("foxhound".to_owned(), "0.2.0".to_owned());
            pinned.insert("collie".to_owned(), "0.2.0".to_owned());
            pinned.insert("spider".to_owned(), "2.53.9".to_owned());
            pinned.insert("playwright".to_owned(), "1.64.1".to_owned());
            HostIdentity::from_parts(
                HostSystemMetadata {
                    hardware: "Hetzner CCX53".to_owned(),
                    os: "Ubuntu 24.04".to_owned(),
                    kernel: "6.8.0-generic".to_owned(),
                    arch: "x86_64".to_owned(),
                    cpu_model: "AMD EPYC-Milan".to_owned(),
                    cpu_stepping: Some("1".to_owned()),
                    cpu_microcode: Some("0xa0011d5".to_owned()),
                    logical_cpus: 32,
                    physical_memory_bytes: Some(128 * 1024 * 1024 * 1024),
                    smt_enabled: Some(false),
                    numa_nodes: Some(1),
                    cpu_governor: Some("performance".to_owned()),
                    turbo_enabled: Some(false),
                    hostname: Some("ccx53-fixture".to_owned()),
                    captured_at: Some("2026-12-13T00:00:00Z".to_owned()),
                    transient_notes: BTreeMap::new(),
                },
                HostCapabilities {
                    os: "linux".to_owned(),
                    core_isolation: CoreIsolationMode::LinuxCgroupCpuset,
                    can_evict_executable_page_cache: true,
                    can_use_tc_netem: true,
                    supports_uncached_data_reads: true,
                    optional: OptionalCapabilities {
                        perf_event_paranoid: OptionalCapabilityState::Available {
                            detail: "1".to_owned(),
                        },
                        cgroup_v2: OptionalCapabilityState::Available {
                            detail: "delegated".to_owned(),
                        },
                        tc_netem: OptionalCapabilityState::Available {
                            detail: "tc".to_owned(),
                        },
                        valgrind: OptionalCapabilityState::Available {
                            detail: "3.24".to_owned(),
                        },
                        samply: OptionalCapabilityState::Available {
                            detail: "0.13".to_owned(),
                        },
                    },
                },
                TransparentHugePagesState::Madvise,
                HostIdentityBuildParams {
                    allocator: "mimalloc".to_owned(),
                    build_profile: "release".to_owned(),
                    pgo: PgoDisclosure::Disabled,
                    symbol_ordering: OptimizationFlag::Disabled,
                    pinned_versions: pinned,
                    execution_class: ExecutionClass::StrictExclusive,
                    core_assignment: None,
                    page_cache_mode: PageCacheMode::Unchanged,
                    network_shaper_mode: NetworkShaperMode::KernelTcNetem,
                    reproduction_command: "just bench compare --tier core".to_owned(),
                },
            )
        };

        let make_fixture_trial = |family: &str,
                                  product: &str,
                                  arm: &str,
                                  ver: &str,
                                  block: u32,
                                  window_ms: f64,
                                  cpu_s: f64,
                                  pss_bytes: u64,
                                  verified: u64,
                                  ok: bool|
         -> Layer3TrialRecord {
            let mut rec = make_trial(
                family, product, arm, 16, block, "t0", window_ms, window_ms, verified,
            );
            rec.key.campaign = "offline-4791".to_owned();
            rec.key.commit = FIXTURE_COMMIT.to_owned();
            rec.key.product_version = ver.to_owned();
            rec.key.host_id = "ccx53-quiet".to_owned();
            rec.same_work_ok = ok;
            rec.oracle_ok = ok;
            rec.usage.cpu = Metric::Measured(CpuUsage {
                user_seconds: cpu_s * 0.8,
                system_seconds: cpu_s * 0.2,
            });
            rec.usage.ram_gb_seconds = Metric::Measured(0.05 * (window_ms / 1000.0));
            rec.usage.peak_memory_bytes = Metric::Measured(pss_bytes);
            rec.usage.memory_sample.sum_pss_bytes = Metric::Measured(pss_bytes);
            rec
        };

        // Build all 5 required offline fixture workloads (12 blocks each):
        // 1. finite-delivery (foxhound vs spider, throughput, with DeliveryTiming)
        // 2. fixed-pace (foxhound vs spider, compute-density cost at equal useful flow)
        // 3. scale (foxhound vs spider, simultaneous sum(PSS) PeakMemoryBytes)
        // 4. rendered (collie vs playwright, throughput)
        // 5. recovery (foxhound vs spider, equal loss 11/12 on both arms with verified recovery provenance)
        let mut trials = Vec::new();
        let mut planned_blocks = Vec::new();
        for b in 0..12u32 {
            let jitter = f64::from(b % 3) * 0.5;
            // 1. Finite delivery (with mandatory close timing)
            let mut fd_fox = make_fixture_trial(
                "finite-delivery",
                "foxhound",
                "foxhound",
                "0.2.0",
                b,
                100.0 + jitter,
                0.5,
                40_000_000,
                100,
                true,
            );
            fd_fox.delivery_timing = Some(DeliveryTiming {
                first_result_ms: Some(10.0),
                last_consumed_ms: Some(92.0 + jitter),
                close_completed_ms: 100.0 + jitter,
                steady_rate_per_sec: Some(1200.0),
            });
            let mut fd_spi = make_fixture_trial(
                "finite-delivery",
                "spider",
                "spider",
                "2.53.9",
                b,
                160.0 + jitter,
                0.9,
                55_000_000,
                100,
                true,
            );
            fd_spi.delivery_timing = Some(DeliveryTiming {
                first_result_ms: Some(15.0),
                last_consumed_ms: Some(148.0 + jitter),
                close_completed_ms: 160.0 + jitter,
                steady_rate_per_sec: Some(740.0),
            });
            planned_blocks.push(fd_fox.planned_block_join_key());
            trials.push(fd_fox);
            trials.push(fd_spi);

            // 2. Fixed pace (equal useful flow 1000ms / 100 verified, compare CPU/RAM cost)
            let pace_fox = make_fixture_trial(
                "fixed-pace",
                "foxhound",
                "foxhound",
                "0.2.0",
                b,
                1000.0,
                0.40 + jitter * 0.01,
                42_000_000,
                100,
                true,
            );
            let pace_spi = make_fixture_trial(
                "fixed-pace",
                "spider",
                "spider",
                "2.53.9",
                b,
                1000.0,
                0.90 + jitter * 0.01,
                60_000_000,
                100,
                true,
            );
            planned_blocks.push(pace_fox.planned_block_join_key());
            trials.push(pace_fox);
            trials.push(pace_spi);

            // 3. Scale (simultaneous sum(PSS) ranking)
            let sc_fox = make_fixture_trial(
                "scale",
                "foxhound",
                "foxhound",
                "0.2.0",
                b,
                200.0 + jitter,
                1.0,
                48_000_000 + u64::from(b) * 100_000,
                100,
                true,
            );
            let sc_spi = make_fixture_trial(
                "scale",
                "spider",
                "spider",
                "2.53.9",
                b,
                200.0 + jitter,
                1.2,
                96_000_000 + u64::from(b) * 100_000,
                100,
                true,
            );
            planned_blocks.push(sc_fox.planned_block_join_key());
            trials.push(sc_fox);
            trials.push(sc_spi);

            // 4. Rendering (collie vs playwright)
            let rn_col = make_fixture_trial(
                "rendered",
                "collie",
                "collie",
                "0.2.0",
                b,
                220.0 + jitter,
                1.1,
                140_000_000,
                100,
                true,
            );
            let rn_pw = make_fixture_trial(
                "rendered",
                "playwright",
                "playwright",
                "1.64.1",
                b,
                340.0 + jitter,
                1.8,
                220_000_000,
                100,
                true,
            );
            planned_blocks.push(rn_col.planned_block_join_key());
            trials.push(rn_col);
            trials.push(rn_pw);

            // 5. Recovery at equal loss (block 11 fails on BOTH arms -> equal 11/12 loss;
            //    verify equal-loss handling + verified recovery provenance).
            let mut rec_fox = make_fixture_trial(
                "recovery",
                "foxhound",
                "foxhound",
                "0.2.0",
                b,
                150.0 + jitter,
                0.8,
                52_000_000,
                100,
                true,
            );
            let mut rec_spi = make_fixture_trial(
                "recovery",
                "spider",
                "spider",
                "2.53.9",
                b,
                150.0 + jitter,
                0.8,
                52_000_000,
                100,
                true,
            );
            let p_rec = TrialProvenance {
                recovery_capability: Some(RecoveryCapability::Supported {
                    mode: "checkpoint-resume".to_owned(),
                }),
                ..TrialProvenance::default()
            };
            rec_fox.provenance = Some(p_rec.clone());
            rec_spi.provenance = Some(p_rec);
            if b == 11 {
                // Simulate equal-loss block with reduced verified deliveries (95 of 100) on both sides.
                rec_fox.verified_results = 95;
                rec_spi.verified_results = 95;
            }
            planned_blocks.push(rec_fox.planned_block_join_key());
            trials.push(rec_fox);
            trials.push(rec_spi);
        }

        // Cross-check fixed-pace work evaluation directly at equal useful flow.
        let fp_trials: Vec<Layer3TrialRecord> = trials
            .iter()
            .filter(|t| t.family == "fixed-pace" && t.key.arm == "foxhound")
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

        let claim = |id: &str, cand: &str, rival: &str, family: &str, metric: PrimaryMetric| {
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
                host_hard_hash: Some("ccx53-quiet".to_owned()),
                settings_profile: None,
                candidate_allocator: None,
                rival_allocator: None,
                candidate_build: None,
                rival_build: None,
            }
        };
        let manifest = ClaimsManifest {
            claims: vec![
                claim(
                    "fd",
                    "foxhound",
                    "spider",
                    "finite-delivery",
                    PrimaryMetric::ThroughputVerifiedPerSec,
                ),
                claim(
                    "fp",
                    "foxhound",
                    "spider",
                    "fixed-pace",
                    PrimaryMetric::ComputeDensityUsdPer1k,
                ),
                claim(
                    "sc",
                    "foxhound",
                    "spider",
                    "scale",
                    PrimaryMetric::PeakMemoryBytes,
                ),
                claim(
                    "rn",
                    "collie",
                    "playwright",
                    "rendered",
                    PrimaryMetric::ThroughputVerifiedPerSec,
                ),
                claim(
                    "rc",
                    "foxhound",
                    "spider",
                    "recovery",
                    PrimaryMetric::ThroughputVerifiedPerSec,
                ),
            ],
            planned_blocks: planned_blocks.clone(),
        };

        let tmp = TempDir::new().expect("tempdir");
        let repo_root = tmp.path().join("repo");
        let run_dir = tmp.path().join("run-clean");
        std::fs::create_dir_all(&repo_root).expect("mkdir repo");
        std::fs::create_dir_all(&run_dir).expect("mkdir run");

        let spider_digest = compute_config_digest_from_parts(
            "name = \"spider\"\nversion = \"2.53.9\"\nlockfile = \"Cargo.lock\"\n",
            &BTreeMap::from([("adapter.rs".to_owned(), b"fn main() {}\n".to_vec())]),
        )
        .expect("spider digest");
        let pw_digest = compute_config_digest_from_parts(
            "name = \"playwright\"\nversion = \"1.64.1\"\nlockfile = \"pnpm-lock.yaml\"\n",
            &BTreeMap::from([("adapter.mjs".to_owned(), b"console.log('pw');\n".to_vec())]),
        )
        .expect("pw digest");
        let rw_path = repo_root.join(REVIEW_WINDOWS_REL_PATH);
        std::fs::create_dir_all(rw_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(
            &rw_path,
            format!(
                r#"repository_public_date = "2026-11-01"
[[competitor]]
name = "spider"
config_digest = "{spider_digest}"
announced_date = "2026-11-01"

[[competitor]]
name = "playwright"
config_digest = "{pw_digest}"
announced_date = "2026-11-01"
"#
            ),
        )
        .expect("write review windows");

        let write_fixture_bundle = |dir: &Path,
                                    bundle_trials: &[Layer3TrialRecord],
                                    bundle_manifest: &ClaimsManifest,
                                    cal: &CalibrationConfig| {
            std::fs::create_dir_all(dir).expect("mkdir bundle");
            let rate_card = ComputeRateCard::default_public();
            let views = build_views(bundle_trials, &rate_card).expect("views");
            let report = CompetitiveReport {
                schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
                campaign: "offline-4791".to_owned(),
                commit: FIXTURE_COMMIT.to_owned(),
                execution_class: ExecutionClass::StrictExclusive,
                publishable: true,
                host: fixture_host(),
                axes: vec![(CompileAxis::Peak, GuaranteeAxis::Matched)],
                rate_card: rate_card.clone(),
                views,
                standings: Vec::new(),
                claims_manifest: Some(bundle_manifest.clone()),
                unsupported_rivals: Vec::new(),
                defaults_settlement: None,
                marginal_callgrind: Vec::new(),
                targets_summary: TargetsSummary::default(),
                collie_scenario: None,
                site_ledger: None,
                total_trial_records: bundle_trials.len(),
                warmup_iterations_configured: 0,
                warmup_iterations_discarded: 0,
            };
            std::fs::write(
                dir.join("report.json"),
                serde_json::to_string_pretty(&report).expect("report json"),
            )
            .expect("write report.json");
            std::fs::write(
                dir.join("trials.ndjson"),
                serialize_ndjson(bundle_trials).expect("ndjson"),
            )
            .expect("write trials.ndjson");
            std::fs::write(
                dir.join("claims-manifest.json"),
                serde_json::to_string_pretty(bundle_manifest).expect("manifest json"),
            )
            .expect("write claims-manifest.json");
            save_calibration_to_path(&dir.join("calibration.toml"), cal).expect("write cal");

            let gate_input = ReleaseGateInput {
                candidate_version: "0.2.0".to_owned(),
                required_products: vec!["foxhound".to_owned(), "collie".to_owned()],
                required_families: BTreeMap::from([
                    (
                        "foxhound".to_owned(),
                        vec![
                            "finite-delivery".to_owned(),
                            "fixed-pace".to_owned(),
                            "scale".to_owned(),
                            "recovery".to_owned(),
                        ],
                    ),
                    ("collie".to_owned(), vec!["rendered".to_owned()]),
                ]),
                candidate_trials: Vec::new(),
                candidate_trials_path: Some(std::path::PathBuf::from("trials.ndjson")),
                previous_release_trials: Vec::new(),
                previous_release_trials_path: None,
                claims: vec!["offline-4791".to_owned()],
                claims_manifest: None,
                claims_manifest_path: Some(std::path::PathBuf::from("claims-manifest.json")),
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
                dir.join("gate-input.json"),
                serde_json::to_string_pretty(&gate_input).expect("gate input json"),
            )
            .expect("write gate-input.json");
        };

        let cal_ok = calibrated_config();
        let git = FixtureGit::new();
        write_fixture_bundle(&run_dir, &trials, &manifest, &cal_ok);

        // Run BOTH real offline entry points on identical raw NDJSON files and compare decisions!
        let gate_clean = evaluate_release_gate_path(&run_dir, ReleaseGateMode::Release);
        assert_eq!(
            gate_clean.decision,
            ReleaseGateDecisionKind::Pass,
            "clean 5-workload offline fixture must pass release-gate: {:?}",
            gate_clean.blocking_reasons
        );
        let mut pub_req = PublishRequest::new(run_dir.clone(), repo_root.clone());
        pub_req.version = Some("0.2.0".to_owned());
        pub_req.publish_date = Some(IsoDate::parse("2026-12-13").expect("date"));
        let pub_clean = publish_run_with_git(&pub_req, &git)
            .expect("clean 5-workload offline fixture must publish");
        assert_eq!(pub_clean.summary.holm_family_size, 5);
        assert_eq!(gate_clean.standings.len(), 5);
        assert_eq!(pub_clean.summary.standings.len(), 5);
        for g_st in &gate_clean.standings {
            let p_st = pub_clean
                .summary
                .standings
                .iter()
                .find(|s| s.family == g_st.family && s.rival_arm == g_st.rival_arm)
                .and_then(|s| s.standing.as_ref())
                .expect("matching published standing");
            assert_eq!(
                g_st.verdict, p_st.verdict,
                "release-gate and publish must agree on verdict for `{}`",
                g_st.family
            );
            assert_eq!(g_st.adjusted_p_value, p_st.adjusted_p_value);
        }
        // Recovery at equal loss must NOT claim a directional win.
        let rec_st = gate_clean
            .standings
            .iter()
            .find(|s| s.family == "recovery")
            .expect("recovery standing");
        assert_eq!(rec_st.verdict, StandingVerdict::Equivalent);

        // Failure mode 1: Missing coverage (drop `rendered` trials).
        let miss_dir = tmp.path().join("run-missing-coverage");
        let missing_trials: Vec<Layer3TrialRecord> = trials
            .iter()
            .filter(|t| t.family != "rendered")
            .cloned()
            .collect();
        write_fixture_bundle(&miss_dir, &missing_trials, &manifest, &cal_ok);
        let gate_miss = evaluate_release_gate_path(&miss_dir, ReleaseGateMode::Release);
        assert_eq!(
            gate_miss.decision,
            ReleaseGateDecisionKind::InsufficientData
        );
        assert!(
            gate_miss.blocking_reasons.iter().any(
                |r| r.kind == "missing_required_family" || r.kind == "missing_required_product"
            )
        );
        let mut pub_miss_req = PublishRequest::new(miss_dir, repo_root.clone());
        pub_miss_req.version = Some("0.2.0".to_owned());
        pub_miss_req.publish_date = Some(IsoDate::parse("2026-12-13").expect("date"));
        assert!(matches!(
            publish_run_with_git(&pub_miss_req, &git),
            Err(PublishError::InvalidClaimsEvidence { .. })
        ));

        // Failure mode 2: Rival-only failure (spider fails every scale block -> ineligible, NO Goodfetch veto).
        let rival_dir = tmp.path().join("run-rival-failure");
        let mut rival_trials = trials.clone();
        for rec in &mut rival_trials {
            if rec.family == "scale" && rec.key.arm == "spider" {
                rec.same_work_ok = false;
                rec.oracle_ok = false;
                rec.verified_results = 0;
                rec.false_success_count = 2;
            }
        }
        write_fixture_bundle(&rival_dir, &rival_trials, &manifest, &cal_ok);
        let gate_rival = evaluate_release_gate_path(&rival_dir, ReleaseGateMode::Release);
        assert_eq!(
            gate_rival.decision,
            ReleaseGateDecisionKind::Pass,
            "rival-only failure must not veto Goodfetch: {:?}",
            gate_rival.blocking_reasons
        );
        assert!(
            gate_rival
                .rival_failures
                .iter()
                .any(|f| f.competitor == "spider"
                    && f.family == "scale"
                    && !f.eligible_for_ranking)
        );
        let mut pub_rival_req = PublishRequest::new(rival_dir, tmp.path().join("repo-rival"));
        std::fs::create_dir_all(pub_rival_req.repo_root.join("bench")).expect("mkdir");
        std::fs::copy(
            &rw_path,
            pub_rival_req.repo_root.join(REVIEW_WINDOWS_REL_PATH),
        )
        .expect("copy rw");
        pub_rival_req.version = Some("0.2.0".to_owned());
        pub_rival_req.publish_date = Some(IsoDate::parse("2026-12-13").expect("date"));
        let pub_rival = publish_run_with_git(&pub_rival_req, &git)
            .expect("rival-only failure publishes with rival marked ineligible");
        let scale_best = pub_rival
            .summary
            .best_rival_conclusions
            .iter()
            .find(|c| c.family == "scale")
            .expect("scale best-rival");
        assert_eq!(scale_best.status, DependentConclusionStatus::Published);
        assert!(scale_best.best_rival_arm.is_none());
        assert!(scale_best.ineligible_rivals.contains(&"spider".to_owned()));

        // Failure mode 3: Invalid witness (`InvalidatedOracle`).
        let inv_dir = tmp.path().join("run-invalid-witness");
        let mut inv_trials = trials.clone();
        inv_trials[0].invalidation = InvalidationState::InvalidatedOracle {
            reason: "oracle checksum mismatch".to_owned(),
        };
        write_fixture_bundle(&inv_dir, &inv_trials, &manifest, &cal_ok);
        let gate_inv = evaluate_release_gate_path(&inv_dir, ReleaseGateMode::Release);
        assert_eq!(gate_inv.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            gate_inv
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "invalidated_oracle")
        );
        let mut pub_inv_req = PublishRequest::new(inv_dir, repo_root.clone());
        pub_inv_req.version = Some("0.2.0".to_owned());
        pub_inv_req.publish_date = Some(IsoDate::parse("2026-12-13").expect("date"));
        assert!(matches!(
            publish_run_with_git(&pub_inv_req, &git),
            Err(PublishError::FailedSameWork { .. })
        ));

        // Failure mode 4: Uncalibrated claim (`calibrated = false`).
        let uncal_dir = tmp.path().join("run-uncalibrated");
        let mut cal_false = cal_ok.clone();
        cal_false.calibrated = false;
        write_fixture_bundle(&uncal_dir, &trials, &manifest, &cal_false);
        let gate_uncal = evaluate_release_gate_path(&uncal_dir, ReleaseGateMode::Release);
        assert_eq!(
            gate_uncal.decision,
            ReleaseGateDecisionKind::InsufficientData
        );
        assert!(
            gate_uncal
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "uncalibrated_config")
        );
        let mut pub_uncal_req = PublishRequest::new(uncal_dir, repo_root.clone());
        pub_uncal_req.version = Some("0.2.0".to_owned());
        pub_uncal_req.publish_date = Some(IsoDate::parse("2026-12-13").expect("date"));
        assert!(matches!(
            publish_run_with_git(&pub_uncal_req, &git),
            Err(PublishError::Calibration(
                CalibrationConfigError::Uncalibrated { .. }
            ))
        ));

        // Failure mode 5: Forced dispatch violation on Goodfetch Collie blocks release-gate.
        let fd_dir = tmp.path().join("run-forced-dispatch");
        let fixtures = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/action_witness");
        let mut forced_verdict =
            evaluate_action_witness_file(&fixtures.join("positive_guard_on.json"))
                .expect("positive action witness");
        forced_verdict.forced_dispatch_contract_ok = false;
        let mut forced_trials = trials.clone();
        let col_trial = forced_trials
            .iter_mut()
            .find(|t| t.family == "rendered" && t.key.arm == "collie")
            .expect("collie rendered trial");
        col_trial.action_witness = Some(forced_verdict);
        write_fixture_bundle(&fd_dir, &forced_trials, &manifest, &cal_ok);
        let gate_fd = evaluate_release_gate_path(&fd_dir, ReleaseGateMode::Release);
        assert_eq!(gate_fd.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            gate_fd
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "forced_dispatch_contract_violation")
        );

        // Failure mode 6: Genuine Goodfetch product failure blocks release-gate.
        let prod_dir = tmp.path().join("run-product-failure");
        let mut prod_trials = trials;
        prod_trials[0].same_work_ok = false;
        prod_trials[0].oracle_ok = false;
        write_fixture_bundle(&prod_dir, &prod_trials, &manifest, &cal_ok);
        let gate_prod = evaluate_release_gate_path(&prod_dir, ReleaseGateMode::Release);
        assert_eq!(gate_prod.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            gate_prod
                .blocking_reasons
                .iter()
                .any(|r| r.kind == "product_correctness_failure")
        );
        let covered_families: BTreeSet<&str> = gate_clean
            .standings
            .iter()
            .map(|s| s.family.as_str())
            .collect();
        assert_eq!(
            covered_families,
            BTreeSet::from([
                "finite-delivery",
                "fixed-pace",
                "recovery",
                "rendered",
                "scale"
            ])
        );
    }
}
