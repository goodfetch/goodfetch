//! Hermetic integration tests for benchmark result and comparison report
//! publication (ADRs 0025, 0032, 0072, 0075, 0094, 0097; tickets #2452, #179).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use crate::common::{evaluate_fixture_input, evaluate_fixture_path};
use goodfetch_bench::calibration::{
    CalibrationConfigError, load_builtin_calibration, save_calibration_to_path,
};
use goodfetch_bench::compare::{
    COMPETITIVE_REPORT_SCHEMA_VERSION, CompetitiveReport, TargetsSummary,
};
use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use goodfetch_bench::identity::HostIdentity;
use goodfetch_bench::publish::{
    BENCHMARKS_DOC_REL_PATH, ClaimDirection, GitInspector, HoldStatus, IsoDate, PublishError,
    PublishRequest, PublishedCompareReport, PublishedSummary, PublishedVerdicts,
    REVIEW_WINDOWS_REL_PATH, ReleaseAssetManifest, SystemGitInspector,
    compute_config_digest_from_parts, publish_run_with_git, redact_trace_content, sha256_prefixed,
};
use goodfetch_bench::release_gate::{ReleaseGateDecisionKind, ReleaseGateInput, ReleaseGateMode};
use goodfetch_bench::stats::{
    ClaimsManifest, PairedStatsConfig, PreRegisteredClaim, PrimaryMetric, StandingVerdict,
    compare_campaign_arms, wilson_ci95,
};
use goodfetch_bench::trial_schema::{
    InvalidationState, Layer3TrialRecord, RedoInvalidationReason, apply_interleaved_redo,
    serialize_ndjson,
};
use goodfetch_bench::types::{
    DocumentCacheState, ExecutionClass, HttpClientEvidence, HttpClientSettings, HttpScope,
};
use goodfetch_bench::views::{ComputeRateCard, build_views};

use crate::common::{
    FakeGitInspector, FixtureSelection, HARNESS_FIX_COMMIT, INTER_VERSION_COMMIT,
    PRODUCT_CHANGE_COMMIT, TrialBuilder, VERSION_COMMIT, crawlee_manifest,
    manifest_from_fixture_standings, playwright_manifest, sample_host, spider_manifest,
};

mod capabilities;
mod coverage;
mod diagnostics;
mod history;
mod memory;
mod previous;

#[expect(
    clippy::too_many_arguments,
    reason = "synthetic Layer 3 trial factory parameterizes legacy publish_results fixtures cleanly"
)]
fn make_trial(
    commit: &str,
    family: &str,
    arm: &str,
    product_version: &str,
    block: u32,
    window_ms: f64,
    verified_results: u64,
    same_work_ok: bool,
) -> Layer3TrialRecord {
    let mut rec = TrialBuilder::new(family, arm, arm, block)
        .campaign("release-0.2.0")
        .commit(commit)
        .product_version(product_version)
        .host_id(&sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive).host_hard_hash)
        .workload_digest(&format!("workload-{family}"))
        .task("site-1000")
        .window_and_wall_ms(window_ms, window_ms)
        .verified(verified_results)
        .same_work_ok(same_work_ok)
        .cpu_seconds(window_ms / 1000.0)
        .ram_gb_seconds(0.05)
        .build();
    rec.key.attempt_id = format!("{family}-{arm}-b{block}");
    rec
}

fn build_synthetic_run(
    run_dir: &Path,
    commit: &str,
    blocks: u32,
    host: HostIdentity,
    same_work_ok: bool,
) -> (CompetitiveReport, Vec<Layer3TrialRecord>) {
    let effective_blocks = if blocks >= 5 { blocks.max(12) } else { blocks };
    let mut trials = Vec::new();
    let mut planned_blocks = Vec::new();
    for b in 0..effective_blocks {
        // Foxhound ahead of spider on `raw` with full #4790 Spider allocator triad
        // (`system` Base + `jemalloc` Peak + `mimalloc` Peak under identical guarantees).
        let mut fox_base = make_trial(
            commit,
            "raw",
            "foxhound",
            "0.2.0",
            b,
            450.0 + f64::from(b),
            1000,
            same_work_ok,
        );
        fox_base.key.compile_axis = CompileAxis::Base;
        fox_base.key.allocator = Some("mimalloc".to_owned());
        fox_base.key.attempt_id = format!("{}-base", fox_base.key.attempt_id);
        fox_base.provenance = Some(crate::common::valid_trial_provenance(
            "foxhound",
            CompileAxis::Base,
        ));
        let mut spi_sys = make_trial(
            commit,
            "raw",
            "spider",
            "2.53.9",
            b,
            950.0 + f64::from(b),
            1000,
            true,
        );
        spi_sys.key.compile_axis = CompileAxis::Base;
        spi_sys.key.allocator = Some("system".to_owned());
        spi_sys.key.attempt_id = format!("{}-sys", spi_sys.key.attempt_id);
        spi_sys.provenance = Some(crate::common::valid_trial_provenance(
            "spider",
            CompileAxis::Base,
        ));
        if let Some(p) = spi_sys.provenance.as_mut() {
            p.binary_sha256 = Some("sha256:spider-raw-base-system".to_owned());
        }
        planned_blocks.push(fox_base.planned_block_join_key());
        trials.extend([fox_base, spi_sys]);

        let mut fox_peak = make_trial(
            commit,
            "raw",
            "foxhound",
            "0.2.0",
            b,
            400.0 + f64::from(b),
            1000,
            same_work_ok,
        );
        fox_peak.key.allocator = Some("mimalloc".to_owned());
        let mut spi_je = make_trial(
            commit,
            "raw",
            "spider",
            "2.53.9",
            b,
            900.0 + f64::from(b),
            1000,
            true,
        );
        spi_je.key.allocator = Some("jemalloc".to_owned());
        spi_je.key.attempt_id = format!("{}-je", spi_je.key.attempt_id);
        if let Some(p) = spi_je.provenance.as_mut() {
            p.binary_sha256 = Some("sha256:spider-raw-peak-jemalloc".to_owned());
        }
        let mut spi_mi = make_trial(
            commit,
            "raw",
            "spider",
            "2.53.9",
            b,
            920.0 + f64::from(b),
            1000,
            true,
        );
        spi_mi.key.allocator = Some("mimalloc".to_owned());
        spi_mi.key.attempt_id = format!("{}-mi", spi_mi.key.attempt_id);
        if let Some(p) = spi_mi.provenance.as_mut() {
            p.binary_sha256 = Some("sha256:spider-raw-peak-mimalloc".to_owned());
        }
        planned_blocks.push(fox_peak.planned_block_join_key());
        trials.extend([fox_peak, spi_je, spi_mi]);

        // Foxhound behind crawlee-js on `polite` (loss) to verify losses are published too.
        let polite_fox = make_trial(
            commit,
            "polite",
            "foxhound",
            "0.2.0",
            b,
            1200.0 + f64::from(b),
            10,
            true,
        );
        let polite_crw = make_trial(
            commit,
            "polite",
            "crawlee-js",
            "3.18.2",
            b,
            500.0 + f64::from(b),
            10,
            true,
        );
        planned_blocks.push(polite_fox.planned_block_join_key());
        trials.extend([polite_fox, polite_crw]);

        // Collie inconclusive vs Playwright on `browser` (alternating blocks).
        let collie_ms = if b % 2 == 0 { 400.0 } else { 1400.0 };
        let rival_ms = if b % 2 == 0 { 1400.0 } else { 400.0 };
        let br_col = make_trial(commit, "browser", "collie", "0.2.0", b, collie_ms, 1, true);
        let playwright = make_trial(
            commit,
            "browser",
            "playwright",
            "1.64.1",
            b,
            rival_ms,
            1,
            true,
        );
        planned_blocks.push(br_col.planned_block_join_key());
        trials.extend([br_col, playwright]);
    }

    let mk_claim = |cand: &str,
                    rival: &str,
                    fam: &str,
                    axis: CompileAxis,
                    c_alloc: Option<&str>,
                    r_alloc: Option<&str>| PreRegisteredClaim {
        id: None,
        candidate_arm: cand.to_owned(),
        rival_arm: rival.to_owned(),
        family: fam.to_owned(),
        compile_axis: axis,
        guarantee_axis: GuaranteeAxis::Matched,
        concurrency: 16,
        primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
        workload_size: None,
        workload_digest: Some(format!("workload-{fam}")),
        lifecycle: Some(LifecycleKind::Warm),
        host_hard_hash: Some(host.host_hard_hash.clone()),
        settings_profile: None,
        candidate_allocator: c_alloc.map(str::to_owned),
        rival_allocator: r_alloc.map(str::to_owned),
        candidate_build: None,
        rival_build: None,
    };
    let mut manifest = ClaimsManifest {
        claims: vec![
            mk_claim(
                "foxhound",
                "spider",
                "raw",
                CompileAxis::Base,
                Some("mimalloc"),
                Some("system"),
            ),
            mk_claim(
                "foxhound",
                "spider",
                "raw",
                CompileAxis::Peak,
                Some("mimalloc"),
                Some("jemalloc"),
            ),
            mk_claim(
                "foxhound",
                "spider",
                "raw",
                CompileAxis::Peak,
                Some("mimalloc"),
                Some("mimalloc"),
            ),
            mk_claim(
                "foxhound",
                "crawlee-js",
                "polite",
                CompileAxis::Peak,
                None,
                None,
            ),
            mk_claim(
                "collie",
                "playwright",
                "browser",
                CompileAxis::Peak,
                None,
                None,
            ),
        ],
        planned_blocks,
    };
    crate::common::plan_fixture_workloads(&mut trials, &mut manifest);
    let rate_card = ComputeRateCard::default_public();
    let views = build_views(&trials, &rate_card).expect("build views");
    let standings = goodfetch_bench::stats::compare_campaign_claims(
        &trials,
        &manifest,
        &PairedStatsConfig::confirmatory("foxhound"),
    )
    .expect("fixture claims standings");

    let publishable = host.is_publishable();
    let report = CompetitiveReport {
        schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
        commit: commit.to_owned(),
        campaign: "release-0.2.0".to_owned(),
        execution_class: host.execution_class,
        publishable,
        host,
        axes: vec![(CompileAxis::Peak, GuaranteeAxis::Matched)],
        rate_card,
        views,
        standings,
        claims_manifest: Some(manifest),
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

    write_campaign(run_dir, &report, &trials);
    (report, trials)
}

fn write_campaign(run: &Path, report: &CompetitiveReport, trials: &[Layer3TrialRecord]) {
    let git = standard_competitors(FakeGitInspector::default(), &report.commit);
    write_campaign_with_selection(run, report, trials, &git.selection(&report.commit, trials));
}

fn write_campaign_with_selection(
    run: &Path,
    report: &CompetitiveReport,
    trials: &[Layer3TrialRecord],
    selection: &FixtureSelection,
) {
    std::fs::create_dir_all(run).expect("mkdir run");
    selection.write(run);
    let empty_plan = ClaimsManifest::default();
    let plan = report.claims_manifest.as_ref().unwrap_or(&empty_plan);
    std::fs::write(
        run.join("trials.claims.json"),
        serde_json::to_vec_pretty(plan).unwrap(),
    )
    .unwrap();
    std::fs::write(run.join("trials.ndjson"), serialize_ndjson(trials).unwrap()).unwrap();
    std::fs::write(
        run.join("report.json"),
        serde_json::to_vec_pretty(report).unwrap(),
    )
    .unwrap();
    let cal = crate::common::calibrated_config(12);
    save_calibration_to_path(&run.join("calibration.toml"), &cal).expect("write calibration");
}

const PUBLIC_WITHOUT_ANNOUNCEMENTS: &str = r#"repository_public_date = "2026-11-01""#;

fn setup_repo_competitors(
    repo_root: &Path,
    git: FakeGitInspector,
    commit: &str,
) -> FakeGitInspector {
    write_review_windows(repo_root, PUBLIC_WITHOUT_ANNOUNCEMENTS);
    let git = standard_competitors(git, commit);
    for ((revision, path), contents) in &git.files {
        if revision == commit {
            let file = repo_root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, contents).unwrap();
        }
    }
    git
}

fn standard_competitors(git: FakeGitInspector, commit: &str) -> FakeGitInspector {
    let git = git.with_products(commit, "0.2.0");
    let spider_toml = spider_manifest("2.53.9");
    let spider_lock = "[[package]]\nname = \"spider\"\nversion = \"2.53.9\"\n";
    let crawlee_toml = crawlee_manifest("3.18.2");
    let crawlee_lock = "packages:\n  '@crawlee/cheerio@3.18.2':\n    version: 3.18.2\n";
    let playwright = playwright_manifest("1.64.1");
    let playwright_lock = "packages:\n  'playwright@1.64.1':\n    version: 1.64.1\n";

    git.with_competitor(commit, "spider", &spider_toml, "Cargo.lock", spider_lock)
        .with_competitor(
            commit,
            "playwright",
            &playwright,
            "pnpm-lock.yaml",
            playwright_lock,
        )
        .with_file(
            commit,
            "goodfetch-bench/competitors/spider/adapter.rs",
            "fn main() {}\n",
        )
        .with_competitor(
            commit,
            "crawlee-js",
            &crawlee_toml,
            "pnpm-lock.yaml",
            crawlee_lock,
        )
        .with_file(
            commit,
            "goodfetch-bench/competitors/crawlee-js/adapter.mjs",
            "console.log('ok');\n",
        )
}

fn write_review_windows(repo_root: &Path, toml_text: &str) {
    let path = repo_root.join(REVIEW_WINDOWS_REL_PATH);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir bench");
    std::fs::write(path, toml_text).expect("write review-windows.toml");
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::campaign("campaign")]
#[case::host("host")]
#[case::seed("seed")]
#[case::warmup("warmup")]
#[case::missing_dispatches("warmup evidence")]
fn publication_binds_machine_campaign_and_seed_to_measured_work(#[case] mismatch: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (mut report, trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut req = PublishRequest::new(run.clone(), root.clone());
    req.version = Some("0.2.0".to_owned());
    match mismatch {
        "host" => {
            report.host.hard.cpu_model = "Other machine".to_owned();
            report.host.host_hard_hash = report.host.hard.host_hard_hash();
        }
        "campaign" => report.campaign.push_str("-unrelated"),
        "warmup" => report.warmup_iterations_configured += 1,
        "warmup evidence" => report.warmup_iterations_discarded = 0,
        _ => req.proving_ground_seed = Some(91),
    }
    write_campaign(&run, &report, &trials);
    let Err(error) = publish_run_with_git(&req, &git) else {
        panic!("unrelated provenance accepted for {mismatch}");
    };
    assert!(
        matches!(error, PublishError::InvalidRunData { .. }),
        "{error:?}"
    );
    assert!(error.to_string().contains(mismatch), "{error}");
    assert!(!root.join("bench/results").exists());
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::different_workers(|c: &mut HttpClientEvidence| c.settings.worker_limit = Some(8), None)]
#[case::short_deadline(|c: &mut HttpClientEvidence| c.settings.request_timeout_ms = Some(60), None)]
#[case::unreported_warm_cache(|c: &mut HttpClientEvidence| {
    c.settings.document_cache = Some(DocumentCacheState::Bypassed);
}, Some(DocumentCacheState::Warm))]
#[case::dispatch_shortfall(|c: &mut HttpClientEvidence| c.page_attempts = Some(999), None)]
#[case::shared_policy(|c: &mut HttpClientEvidence| {
    c.settings.policy_scope = Some(HttpScope::Process);
}, None)]
fn incompatible_http_controls_block_saved_claims_and_release(
    #[case] change: fn(&mut HttpClientEvidence),
    #[case] cache: Option<DocumentCacheState>,
) {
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
        .find(|row| row.family == "raw" && row.key.arm == "spider")
        .unwrap();
    let proof = row.provenance.as_mut().unwrap();
    let mut client = HttpClientEvidence {
        page_attempts: Some(1_000),
        budget_rejections: None,
        settings: HttpClientSettings {
            worker_limit: Some(16),
            page_budget: Some(1_000),
            request_timeout_ms: Some(30_000),
            retry_limit: Some(0),
            transport_retry_limit: None,
            client_scope: Some(HttpScope::Job),
            policy_scope: Some(HttpScope::Disabled),
            document_cache: None,
        },
    };
    change(&mut client);
    proof.document_cache_state = cache;
    proof.workload.as_mut().unwrap().http_client = Some(Box::new(client));
    write_campaign(&run, &report, &trials);
    let mut req = PublishRequest::new(run, root.clone());
    req.version = Some("0.2.0".to_owned());
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::InvalidClaimsEvidence { .. })
    ));
    assert!(!root.join("bench/results").exists());
    let decision =
        evaluate_fixture_input(&release_input(&report, &trials), ReleaseGateMode::Release);
    assert!(
        decision
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "invalid_claims_manifest")
    );
    assert!(decision.standings.is_empty());
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::inflated_results("raw", "count")]
#[case::missing_requests("raw", "traffic")]
#[case::missing_policies("polite", "policies")]
#[case::repeated_policy("polite", "repeated")]
#[case::short_browser_load("browser", "short")]
#[case::reused_driver("browser", "reuse")]
#[case::wrong_version("browser", "version")]
#[case::missing_browser("browser", "lifetime")]
fn verified_adapter_results_must_match_size_and_independent_evidence(
    #[case] family: &str,
    #[case] mismatch: &str,
) {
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
    let mut req = PublishRequest::new(run.clone(), root);
    req.version = Some("0.2.0".to_owned());
    let row = trials.iter_mut().find(|row| row.family == family).unwrap();
    let work = row.provenance.as_mut().unwrap().workload.as_mut().unwrap();
    match mismatch {
        "count" => row.verified_results += 1,
        "lifetime" => row.rendered_lifetime = None,
        "version" => {
            row.rendered_lifetime.as_mut().unwrap().chrome_version = Some("1.2.3.4".into());
        }
        "reuse" => {
            let first = row.rendered_lifetime.clone();
            trials
                .iter_mut()
                .find(|r| r.family == "browser" && r.key.arm == "collie" && r.key.block == 1)
                .unwrap()
                .rendered_lifetime = first;
        }
        "policies" => work.traffic.as_mut().unwrap().robots_by_host.clear(),
        "repeated" => {
            let t = work.traffic.as_mut().unwrap();
            *t.robots_by_host.get_mut("polite-1.localhost").unwrap() += 1;
            *t.requests_by_host.get_mut("polite-1.localhost").unwrap() += 1;
            t.total_requests += 1;
        }
        "short" => {
            let t = work.traffic.as_mut().unwrap();
            // An icon replaced an asset, so the total still looks right.
            t.case_requests -= 1;
        }
        _ => work.traffic = None,
    }
    write_campaign(&run, &report, &trials);
    let Err(error) = publish_run_with_git(&req, &git) else {
        panic!("inconsistent {mismatch} accepted");
    };
    assert!(
        matches!(error, PublishError::InvalidClaimsEvidence { .. }),
        "{error:?}"
    );
    let detail = match mismatch {
        "policies" | "repeated" | "short" => "traffic",
        "reuse" => "lifetime",
        _ => mismatch,
    };
    assert!(error.to_string().contains(detail), "{error}");
    let gate = evaluate_fixture_input(&release_input(&report, &trials), ReleaseGateMode::Release);
    assert!(
        gate.blocking_reasons
            .iter()
            .any(|r| r.kind == "invalid_claims_manifest")
    );
    assert_eq!(gate.standings, []);
}

#[test]
fn version_accepts_minor_major_preview_and_refuses_patch_and_nightly() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path().join("run");
    let repo_root = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    let git = setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT);
    build_synthetic_run(
        &run_dir,
        VERSION_COMMIT,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );

    for bad in [
        "0.2.1",
        "1.0.1",
        "0.2.0-nightly.20261201",
        "nightly",
        "0.0.0",
        "1.0.0-rc.1",
    ] {
        let mut req = PublishRequest::new(run_dir.clone(), repo_root.clone());
        req.version = Some(bad.to_owned());
        req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        let err = publish_run_with_git(&req, &git).expect_err("must refuse patch/nightly");
        assert!(
            matches!(err, PublishError::InvalidVersion { .. }),
            "expected InvalidVersion for `{bad}`, got {err:?}"
        );
        assert!(
            !repo_root.join("bench/results").exists(),
            "nothing must be written for refused version `{bad}`"
        );
    }

    for good in ["0.2.0", "1.0.0"] {
        let mut req = PublishRequest::new(run_dir.clone(), repo_root.clone());
        req.version = Some(good.to_owned());
        req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        let outcome = publish_run_with_git(&req, &git).expect("minor/major/preview accepted");
        assert_eq!(outcome.summary.proving_ground_seed, 4172);
        assert_eq!(
            outcome
                .reproducibility_bundle
                .exact_commands
                .proving_ground_seed,
            4172
        );
        assert_eq!(
            outcome.result_dir,
            repo_root.join("bench/results").join(good)
        );
        assert!(outcome.compare_dir.join("report.md").is_file());
        assert!(outcome.compare_dir.join("report.json").is_file());
        assert!(outcome.compare_dir.join("trials.json").is_file());
    }
}

#[test]
fn commit_diff_accepts_same_commit_and_harness_only_correction_refuses_other_files() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_root = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    // 1. Disallowed diff (touches Product crate) -> refused, writes nothing.
    let bad_run = tmp.path().join("bad-run");
    let git = setup_repo_competitors(
        &repo_root,
        FakeGitInspector::standard(),
        PRODUCT_CHANGE_COMMIT,
    );
    build_synthetic_run(
        &bad_run,
        PRODUCT_CHANGE_COMMIT,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut bad_req = PublishRequest::new(bad_run, repo_root.clone());
    bad_req.version = Some("0.2.0".to_owned());
    bad_req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    let err = publish_run_with_git(&bad_req, &git).expect_err("non-harness diff must fail");
    assert!(matches!(err, PublishError::DisallowedCommitDiff { .. }));
    assert!(!repo_root.join("bench/results").exists());

    // 2. Harness-only diff (only goodfetch-bench/src/compare.rs) -> accepted & annotated with date + link.
    let fix_run = tmp.path().join("fix-run");
    let git = setup_repo_competitors(&repo_root, git, HARNESS_FIX_COMMIT);
    build_synthetic_run(
        &fix_run,
        HARNESS_FIX_COMMIT,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut fix_req = PublishRequest::new(fix_run, repo_root.clone());
    fix_req.version = Some("0.2.0".to_owned());
    fix_req.publish_date = Some(IsoDate::parse("2026-12-22").expect("date"));
    fix_req.correction_link = Some("https://github.com/goodfetch/goodfetch/pull/9999".to_owned());
    let outcome = publish_run_with_git(&fix_req, &git).expect("harness-only diff accepted");
    let correction = outcome
        .summary
        .harness_correction
        .as_ref()
        .expect("harness correction recorded");
    assert_eq!(correction.date.to_string(), "2026-12-22");
    assert_eq!(
        correction.link,
        "https://github.com/goodfetch/goodfetch/pull/9999"
    );
    let report_md =
        std::fs::read_to_string(outcome.compare_dir.join("report.md")).expect("read report.md");
    assert!(report_md.contains("Harness correction"));
    assert!(report_md.contains("2026-12-22"));
    assert!(report_md.contains("https://github.com/goodfetch/goodfetch/pull/9999"));
}

#[test]
fn inter_version_commit_writes_dated_folder_and_missing_target_writes_nothing() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path().join("run");
    let repo_root = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    let git = setup_repo_competitors(
        &repo_root,
        FakeGitInspector::standard(),
        INTER_VERSION_COMMIT,
    );
    build_synthetic_run(
        &run_dir,
        INTER_VERSION_COMMIT,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );

    // Neither --version nor --commit -> refused, writes nothing.
    let missing_req = PublishRequest::new(run_dir.clone(), repo_root.clone());
    let err = publish_run_with_git(&missing_req, &git).expect_err("neither flag must fail");
    assert!(matches!(err, PublishError::MissingTarget));
    assert!(!repo_root.join("bench/results").exists());

    // Both --version and --commit -> refused, writes nothing.
    let mut both_req = PublishRequest::new(run_dir.clone(), repo_root.clone());
    both_req.version = Some("0.2.0".to_owned());
    both_req.commit = Some(INTER_VERSION_COMMIT.to_owned());
    let err = publish_run_with_git(&both_req, &git).expect_err("both flags must fail");
    assert!(matches!(err, PublishError::ConflictingTargets));
    assert!(!repo_root.join("bench/results").exists());

    // Valid --commit on main -> writes bench/results/<date>-<commit>/compare/.
    let mut commit_req = PublishRequest::new(run_dir, repo_root.clone());
    commit_req.commit = Some(INTER_VERSION_COMMIT.to_owned());
    commit_req.publish_date = Some(IsoDate::parse("2026-12-18").expect("date"));
    let outcome = publish_run_with_git(&commit_req, &git).expect("inter-version commit accepted");
    assert_eq!(
        outcome.result_dir,
        repo_root.join("bench/results/2026-12-18-444444444444")
    );
    assert!(outcome.compare_dir.join("report.md").is_file());
    assert!(outcome.summary.version.is_none());
}

#[test]
fn refuses_incomplete_unnamed_machine_missing_report_and_failed_same_work() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_root = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");
    let git = setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT);

    // 1. Fewer than 5 blocks (incomplete matrix).
    let short_run = tmp.path().join("short-run");
    build_synthetic_run(
        &short_run,
        VERSION_COMMIT,
        3,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut req = PublishRequest::new(short_run, repo_root.clone());
    req.version = Some("0.2.0".to_owned());
    assert!(matches!(
        publish_run_with_git(&req, &git).expect_err("fewer than 12 calibrated blocks must fail"),
        PublishError::InsufficientTrials {
            found_blocks: 3,
            required_blocks: 12,
            ..
        }
    ));

    // 2. Unnamed machine.
    let unnamed_run = tmp.path().join("unnamed-run");
    build_synthetic_run(
        &unnamed_run,
        VERSION_COMMIT,
        5,
        sample_host("unknown", ExecutionClass::StrictExclusive),
        true,
    );
    let mut req = PublishRequest::new(unnamed_run, repo_root.clone());
    req.version = Some("0.2.0".to_owned());
    assert!(matches!(
        publish_run_with_git(&req, &git).expect_err("unnamed machine must fail"),
        PublishError::UnnamedMachine { .. }
    ));

    // 3. Missing report.json (same-work check failed -> no report produced).
    let no_report_run = tmp.path().join("no-report-run");
    std::fs::create_dir_all(&no_report_run).expect("mkdir");
    let mut req = PublishRequest::new(no_report_run, repo_root.clone());
    req.version = Some("0.2.0".to_owned());
    assert!(matches!(
        publish_run_with_git(&req, &git).expect_err("missing report must fail"),
        PublishError::MissingRunArtifact { .. }
    ));

    // 4. Oracle invalidation recorded in trials -> fails closed.
    let invalidated_run = tmp.path().join("invalidated-run");
    let (_, mut inv_trials) = build_synthetic_run(
        &invalidated_run,
        VERSION_COMMIT,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    inv_trials[0].invalidation = InvalidationState::InvalidatedOracle {
        reason: "oracle checksum mismatch".to_owned(),
    };
    std::fs::write(
        invalidated_run.join("trials.ndjson"),
        serialize_ndjson(&inv_trials).expect("serialize invalidated trials"),
    )
    .expect("write invalidated trials.ndjson");
    let mut req = PublishRequest::new(invalidated_run, repo_root.clone());
    req.version = Some("0.2.0".to_owned());
    assert!(matches!(
        publish_run_with_git(&req, &git).expect_err("oracle-invalidated trial must fail"),
        PublishError::FailedSameWork { .. }
    ));

    // 5. dev-isolated (not publishable).
    let dev_run = tmp.path().join("dev-run");
    build_synthetic_run(
        &dev_run,
        VERSION_COMMIT,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::DevIsolated),
        true,
    );
    let mut req = PublishRequest::new(dev_run, repo_root.clone());
    req.version = Some("0.2.0".to_owned());
    assert!(matches!(
        publish_run_with_git(&req, &git).expect_err("dev-isolated must fail"),
        PublishError::NotPublishable { .. }
    ));

    assert!(!repo_root.join("bench/results").exists());
}

#[test]
fn refuses_mismatched_competitor_lockfile_versions() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path().join("run");
    let repo_root = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    // Committed spider lockfile pins 2.50.0 while run recorded 2.53.9.
    let git = FakeGitInspector::standard()
        .with_competitor(
            VERSION_COMMIT,
            "playwright",
            &playwright_manifest("1.64.1"),
            "pnpm-lock.yaml",
            "packages:\n  'playwright@1.64.1':\n    version: 1.64.1\n",
        )
        .with_competitor(
            VERSION_COMMIT,
            "spider",
            &spider_manifest("2.53.9"),
            "Cargo.lock",
            "[[package]]\nname = \"spider\"\nversion = \"2.50.0\"\n",
        )
        .with_competitor(
            VERSION_COMMIT,
            "crawlee-js",
            &crawlee_manifest("3.18.2"),
            "pnpm-lock.yaml",
            "packages:\n  '@crawlee/cheerio@3.18.2':\n    version: 3.18.2\n",
        );

    build_synthetic_run(
        &run_dir,
        VERSION_COMMIT,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );

    let mut req = PublishRequest::new(run_dir, repo_root.clone());
    req.version = Some("0.2.0".to_owned());
    let err = publish_run_with_git(&req, &git).expect_err("lockfile mismatch must fail");
    assert!(
        matches!(err, PublishError::LockfileVersionMismatch { ref competitor, .. } if competitor == "spider"),
        "expected LockfileVersionMismatch for spider, got {err:?}"
    );
    assert!(!repo_root.join("bench/results").exists());
}

/// Covers: story:2-24
#[rstest::rstest]
#[case::private("", "2026-12-15", "repository_public_date")]
#[case::before_publication(r#"repository_public_date = "2026-12-16""#, "2026-12-15", "2026-12-30")]
#[case::day_thirteen(r#"repository_public_date = "2026-12-02""#, "2026-12-15", "2026-12-16")]
#[case::postdated(r#"repository_public_date = "9999-12-01""#, "9999-12-15", "future")]
fn initial_review_blocks_the_entire_report(
    #[case] registry: &str,
    #[case] publish_date: &str,
    #[case] reason: &str,
) {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    build_synthetic_run(
        &run,
        VERSION_COMMIT,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    write_review_windows(&root, registry);

    let mut req = PublishRequest::new(run, root.clone());
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse(publish_date).unwrap());
    let result = publish_run_with_git(&req, &git);
    assert!(!root.join("bench/results").exists());
    assert!(!root.join("target/bench-release-assets").exists());
    assert!(!root.join(BENCHMARKS_DOC_REL_PATH).exists());
    assert!(
        matches!(result, Err(PublishError::NotPublishable { reason: message }) if message.contains(reason))
    );
}

/// Covers: story:2-24
#[test]
fn initial_review_applies_to_both_products_and_early_announcements() {
    let mut registry: goodfetch_bench::publish::ReviewWindowsRegistry = toml::from_str(
        r#"[[competitor]]
name = "spider"
config_digest = "v1"
announced_date = "2026-11-01""#,
    )
    .unwrap();
    let opening = IsoDate::parse("2026-12-20").unwrap();
    let until = IsoDate::parse("2027-01-03").unwrap();
    let arms = [
        "collie",
        "foxhound",
        "collie@previous",
        "foxhound@previous",
        "spider",
    ];
    for arm in arms {
        assert_eq!(
            registry.evaluate(arm, "v1", until),
            HoldStatus::HeldNotAnnounced
        );
    }
    registry.repository_public_date = Some(opening);
    for arm in arms {
        assert_eq!(
            registry.evaluate(arm, "v1", until.add_days(-1)),
            HoldStatus::HeldUntil { until }
        );
        assert_eq!(registry.evaluate(arm, "v1", until), HoldStatus::Published);
    }
    assert!(registry.evaluate("spider@previous", "v1", until).is_held());
}

/// Covers: story:2-24
#[test]
fn hold_back_window_unannounced_under_14_days_version_bump_maintainer_corrected_and_rerun() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path().join("run");
    let repo_root = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    let git = setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT);
    build_synthetic_run(
        &run_dir,
        VERSION_COMMIT,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );

    let digest_v1 = compute_config_digest_from_parts(
        &spider_manifest("2.53.9"),
        &BTreeMap::from([("adapter.rs".to_owned(), b"fn main() {}\n".to_vec())]),
    )
    .expect("digest");
    let digest_v2 = compute_config_digest_from_parts(
        &spider_manifest("2.54.0"),
        &BTreeMap::from([("adapter.rs".to_owned(), b"fn main() {}\n".to_vec())]),
    )
    .expect("digest");
    assert_eq!(digest_v1, digest_v2, "version bump must not change digest");

    write_review_windows(
        &repo_root,
        &format!(
            r#"repository_public_date = "2026-11-26"
[[competitor]]
name = "spider"
config_digest = "{digest_v1}"
announced_date = "2026-12-01"
announcement_url = "https://github.com/spider-rs/spider/issues/1"
maintainer_corrected = false
"#
        ),
    );

    let mut req = PublishRequest::new(run_dir, repo_root.clone());
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-10").expect("date"));
    let early = publish_run_with_git(&req, &git).expect("publish with held rows");

    let early_md =
        std::fs::read_to_string(early.compare_dir.join("report.md")).expect("read report.md");
    assert!(early_md.contains("held until 2026-12-15: maintainers' review"));
    assert!(early_md.contains("held: not announced"));

    let spider_row = early
        .summary
        .cells
        .iter()
        .find(|c| c.arm == "spider")
        .expect("spider");
    assert_eq!(
        spider_row.hold_status,
        HoldStatus::HeldUntil {
            until: IsoDate::parse("2026-12-15").expect("date")
        }
    );
    assert!(spider_row.views.is_none());

    let crawlee_row = early
        .summary
        .cells
        .iter()
        .find(|c| c.arm == "crawlee-js")
        .expect("crawlee");
    assert_eq!(crawlee_row.hold_status, HoldStatus::HeldNotAnnounced);
    assert!(crawlee_row.views.is_none());
    let held = early
        .summary
        .claims
        .iter()
        .find(|c| c.comparator == "crawlee-js")
        .unwrap();
    let claim = serde_json::to_value(held).unwrap();
    assert!(claim.get("inference").is_none());
    assert!(claim.get("verdict").is_none());

    // Re-running on 2026-12-15 fills spider from the same run; maintainer_corrected skips re-hold.
    let crawlee_digest = compute_config_digest_from_parts(
        &crawlee_manifest("3.18.2"),
        &BTreeMap::from([("adapter.mjs".to_owned(), b"console.log('ok');\n".to_vec())]),
    )
    .expect("crawlee digest");
    write_review_windows(
        &repo_root,
        &format!(
            r#"repository_public_date = "2026-11-26"
[[competitor]]
name = "spider"
config_digest = "{digest_v1}"
announced_date = "2026-12-01"
maintainer_corrected = false

[[competitor]]
name = "crawlee-js"
config_digest = "{crawlee_digest}"
announced_date = "2026-12-15"
maintainer_corrected = true
"#
        ),
    );

    req.publish_date = Some(IsoDate::parse("2026-12-15").expect("date"));
    let filled = publish_run_with_git(&req, &git).expect("re-run fills previously held rows");
    for arm in ["spider", "crawlee-js"] {
        let row = filled
            .summary
            .cells
            .iter()
            .find(|c| c.arm == arm)
            .expect("row");
        assert_eq!(row.hold_status, HoldStatus::Published);
        assert!(row.views.is_some());
    }
}

/// Covers: story:2-24
#[test]
fn correction_cannot_publish_a_pending_review_without_an_announcement() {
    let mut registry: goodfetch_bench::publish::ReviewWindowsRegistry = toml::from_str(
        r#"repository_public_date = "2026-01-01"
[[competitor]]
name = "spider"
config_digest = "pending"
maintainer_corrected = true"#,
    )
    .expect("registry");
    let date = IsoDate::parse("2026-12-01").expect("date");
    assert_eq!(
        registry.evaluate("spider", "pending", date),
        HoldStatus::HeldNotAnnounced
    );
    registry.competitors[0].announced_date = Some(IsoDate::parse("2026-12-05").unwrap());
    assert!(registry.evaluate("spider", "pending", date).is_held());
    registry.competitors[0].inherited_window_start = Some(IsoDate::parse("2026-10-01").unwrap());
    assert!(registry.evaluate("spider", "pending", date).is_held());
    registry.competitors[0].announced_date = None;
    assert!(registry.evaluate("spider", "pending", date).is_held());
}

/// Covers: story:2-20, story:2-22
#[test]
fn publication_binds_every_manifest_copy_to_the_original_planned_blocks() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    std::fs::create_dir_all(&root).expect("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (mut report, _) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut req = PublishRequest::new(run.clone(), root.clone());
    req.version = Some("0.2.0".to_owned());
    let original = report.claims_manifest.clone().expect("plan");
    let mut changed = original.clone();
    changed.claims[0].id = Some("post-hoc".to_owned());
    let assert_invalid = |req: &PublishRequest| {
        assert!(matches!(
            publish_run_with_git(req, &git),
            Err(PublishError::InvalidClaimsEvidence { .. })
        ));
        assert!(!root.join("bench/results").exists());
    };
    req.claims_manifest = Some(changed.clone());
    assert_invalid(&req);
    req.claims_manifest = Some(original.clone());
    let chosen = run.join("chosen.json");
    std::fs::write(&chosen, serde_json::to_vec(&changed).unwrap()).unwrap();
    req.claims_manifest_path = Some(chosen.clone());
    assert_invalid(&req);
    std::fs::write(&chosen, serde_json::to_vec(&original).unwrap()).unwrap();
    std::fs::write(
        run.join("trials.claims.json"),
        serde_json::to_vec(&changed).unwrap(),
    )
    .unwrap();
    assert_invalid(&req);
    report.claims_manifest = None;
    std::fs::write(
        run.join("report.json"),
        serde_json::to_vec(&report).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::MissingClaimsManifest { .. })
    ));

    let mut no_blocks = original;
    no_blocks.planned_blocks.clear();
    report.claims_manifest = Some(no_blocks.clone());
    std::fs::write(
        run.join("report.json"),
        serde_json::to_vec(&report).unwrap(),
    )
    .unwrap();
    std::fs::write(
        run.join("trials.claims.json"),
        serde_json::to_vec(&no_blocks).unwrap(),
    )
    .unwrap();
    req.claims_manifest = None;
    req.claims_manifest_path = None;
    assert_invalid(&req);
}

fn release_input(report: &CompetitiveReport, trials: &[Layer3TrialRecord]) -> ReleaseGateInput {
    serde_json::from_value(serde_json::json!({
        "candidate_version": "0.2.0",
        "candidate_trials": trials,
        "required_families":{"collie":["browser"],"foxhound":["polite","raw"]},
        "calibration": crate::common::calibrated_config(12),
        "claims_manifest": report.claims_manifest,
    }))
    .expect("release gate input")
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::unprimed("warmup")]
#[case::reverse("candidate")]
fn complete_plans_still_require_a_primed_session_and_first_party_candidate(#[case] reason: &str) {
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
    let plan = report.claims_manifest.as_mut().unwrap();
    if reason == "warmup" {
        report.warmup_iterations_configured = 0;
        report.warmup_iterations_discarded = 0;
        let mut replacements = BTreeMap::new();
        for row in trials
            .iter_mut()
            .filter(|row| row.lifecycle == LifecycleKind::Warm)
        {
            let inputs = &mut row
                .provenance
                .as_mut()
                .unwrap()
                .workload
                .as_mut()
                .unwrap()
                .inputs;
            inputs.warmup_iterations = 0;
            let digest = inputs.comparison_digest(
                &row.family,
                row.key.workload_size.unwrap(),
                row.key.concurrency,
                row.network_profile,
                row.lifecycle,
                row.key.guarantee_axis,
            );
            replacements.insert(
                std::mem::replace(&mut row.key.workload_digest, digest.clone()),
                digest,
            );
        }
        for block in &mut plan.planned_blocks {
            if let Some(new) = replacements.get(&block.workload_digest) {
                block.workload_digest.clone_from(new);
            }
        }
        for claim in &mut plan.claims {
            if let Some(old) = &mut claim.workload_digest
                && let Some(new) = replacements.get(old)
            {
                old.clone_from(new);
            }
        }
    } else {
        let claim = plan
            .claims
            .iter_mut()
            .find(|c| c.family == "polite")
            .unwrap();
        std::mem::swap(&mut claim.candidate_arm, &mut claim.rival_arm);
        std::mem::swap(&mut claim.candidate_allocator, &mut claim.rival_allocator);
        std::mem::swap(&mut claim.candidate_build, &mut claim.rival_build);
    }
    write_campaign(&run, &report, &trials);
    let mut req = PublishRequest::new(run, root);
    req.version = Some("0.2.0".to_owned());
    let Err(err) = publish_run_with_git(&req, &git) else {
        panic!("ineligible claim published");
    };
    assert!(
        matches!(&err, PublishError::InvalidClaimsEvidence { reason: message } if message.contains(reason)),
        "{err}"
    );
    let gate = evaluate_fixture_input(&release_input(&report, &trials), ReleaseGateMode::Release);
    assert!(
        gate.blocking_reasons
            .iter()
            .any(|r| r.kind == "invalid_claims_manifest" && r.message.contains(reason))
    );
    assert_eq!(gate.standings, []);
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::crawlee_js("crawlee-js", "v8", "unsupported scenario browser")]
#[case::lightpanda("lightpanda", "zig-gpa", "service API")]
#[case::playwright_cli("playwright-cli", "v8", "external command")]
#[case::playwright_mcp("playwright-mcp", "v8", "external command")]
#[case::chrome_devtools_mcp("chrome-devtools-mcp", "v8", "external command")]
#[case::agent_browser("agent-browser", "v8", "external command")]
#[case::browser_use("browser-use", "system", "external command")]
#[case::patchright("patchright", "system", "modified browser automation stack")]
#[case::camoufox("camoufox", "system", "different browser engine")]
#[case::playwright_previous("playwright@previous", "v8", "invalid previous baseline")]
#[case::playwright("playwright", "v8", "different browser lifetimes")]
#[case::puppeteer_stagehand("puppeteer-stagehand", "v8", "noncanonical comparison arm")]
#[case::playwright_guard_off("playwright-guard-off", "v8", "noncanonical comparison arm")]
#[case::stock_headful_chrome("stock-headful-chrome", "v8", "noncanonical comparison arm")]
#[case::stagehand_guard_off("stagehand-guard-off", "v8", "noncanonical comparison arm")]
fn replanning_cannot_make_an_unsupported_or_diagnostic_comparator_eligible(
    #[case] arm: &str,
    #[case] allocator: &str,
    #[case] reason: &str,
) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let mut git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    for manifest in [
        include_str!("../../competitors/lightpanda/competitor.toml"),
        include_str!("../../competitors/camoufox/competitor.toml"),
        include_str!("../../competitors/patchright/competitor.toml"),
        include_str!("../../competitors/playwright-cli/competitor.toml"),
        include_str!("../../competitors/playwright-mcp/competitor.toml"),
        include_str!("../../competitors/agent-browser/competitor.toml"),
        include_str!("../../competitors/chrome-devtools-mcp/competitor.toml"),
        include_str!("../../competitors/browser-use/competitor.toml"),
    ] {
        let name = toml::from_str::<goodfetch_bench::competitor::CompetitorManifest>(manifest)
            .unwrap()
            .name;
        git = git.with_file(
            VERSION_COMMIT,
            &format!("goodfetch-bench/competitors/{name}/competitor.toml"),
            manifest,
        );
    }
    let (mut report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut req = PublishRequest::new(run.clone(), root);
    req.version = Some("0.2.0".to_owned());
    let plan = report.claims_manifest.as_mut().unwrap();
    let claim = plan
        .claims
        .iter_mut()
        .find(|c| c.family == "browser")
        .unwrap();
    claim.rival_arm = arm.to_owned();
    claim.rival_allocator = Some(allocator.to_owned());
    let lifecycle = if arm == "playwright" {
        LifecycleKind::Warm
    } else {
        LifecycleKind::Cold
    };
    claim.lifecycle = Some(lifecycle);
    for row in trials.iter_mut().filter(|r| r.family == "browser") {
        if row.key.arm == "playwright" {
            row.key.arm = arm.to_owned();
            row.key.allocator = Some(allocator.to_owned());
            row.product = arm.strip_suffix("@previous").unwrap_or(arm).to_owned();
        }
        row.lifecycle = lifecycle;
        let work = row.provenance.as_mut().unwrap().workload.as_mut().unwrap();
        work.inputs.warmup_iterations = u32::from(lifecycle == LifecycleKind::Warm);
        row.key.workload_digest = work.inputs.comparison_digest(
            &row.family,
            1,
            1,
            row.network_profile,
            lifecycle,
            row.key.guarantee_axis,
        );
        claim.workload_digest = Some(row.key.workload_digest.clone());
    }
    for block in plan
        .planned_blocks
        .iter_mut()
        .filter(|b| b.family.as_deref() == Some("browser"))
    {
        block.lifecycle = lifecycle;
        block.workload_digest = claim.workload_digest.clone().unwrap();
    }
    write_campaign(&run, &report, &trials);
    let result = publish_run_with_git(&req, &git);
    let err = result.expect_err("replay must fail");
    assert!(
        matches!(&err, PublishError::InvalidClaimsEvidence { reason: message } if message.contains(reason)),
        "{arm}: {err}"
    );
    let gate = goodfetch_bench::release_gate::evaluate_release_gate_input_with_git(
        &release_input(&report, &trials),
        ReleaseGateMode::Release,
        &req.repo_root,
        &git,
    );
    assert!(
        gate.blocking_reasons
            .iter()
            .any(|r| r.kind == "invalid_claims_manifest" && r.message.contains(reason)),
        "{arm}"
    );
    assert_eq!(gate.standings, []);
}

/// Covers: story:2-20, story:2-22
#[test]
fn replanning_cannot_turn_off_the_required_robots_check_or_relabel_the_adapter_job() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    let mut req = PublishRequest::new(run.clone(), root);
    req.version = Some("0.2.0".to_owned());
    let (report, trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    for (family, strip_controls) in [
        ("polite", false),
        ("custom", false),
        ("custom", true),
        ("synthetic", true),
        ("parse-extract", true),
        ("f-extract", true),
        ("finite-delivery", true),
        ("fixed-pace", true),
        ("scale", true),
        ("recovery", true),
        ("component:shared", true),
        ("ablation:adblock", true),
    ] {
        let mut trials = trials.clone();
        let mut report = report.clone();
        let plan = report.claims_manifest.as_mut().unwrap();
        let claim = plan
            .claims
            .iter_mut()
            .find(|c| c.family == "polite")
            .unwrap();
        claim.family = family.to_owned();
        for row in trials.iter_mut().filter(|r| r.family == "polite") {
            row.family = family.to_owned();
            let work = row.provenance.as_mut().unwrap().workload.as_mut().unwrap();
            work.inputs.respect_robots = false;
            row.key.workload_digest = work.inputs.comparison_digest(
                &row.family,
                row.key.workload_size.unwrap(),
                row.key.concurrency,
                row.network_profile,
                row.lifecycle,
                row.key.guarantee_axis,
            );
            claim.workload_digest = Some(row.key.workload_digest.clone());
            if strip_controls {
                row.provenance.as_mut().unwrap().workload = None;
            }
        }
        for block in plan
            .planned_blocks
            .iter_mut()
            .filter(|b| b.family.as_deref() == Some("polite"))
        {
            block.family = Some(family.to_owned());
            block.workload_digest = claim.workload_digest.clone().unwrap();
        }
        write_campaign(&run, &report, &trials);
        let err = publish_run_with_git(&req, &git).expect_err("unverified task must not publish");
        assert!(
            matches!(&err, PublishError::InvalidClaimsEvidence { reason }
                if family == "polite" || reason.contains("unregistered adapter scenario")),
            "{family} with controls stripped={strip_controls}: {err}"
        );
        let mut input = release_input(&report, &trials);
        input.required_families.insert(
            "foxhound".to_owned(),
            vec![family.to_owned(), "raw".to_owned()],
        );
        let gate = evaluate_fixture_input(&input, ReleaseGateMode::Release);
        assert!(
            gate.blocking_reasons
                .iter()
                .any(|r| r.kind == "invalid_claims_manifest"),
            "{family} with controls stripped={strip_controls}"
        );
        assert_eq!(gate.standings, []);
    }
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::known_template(Some("title, article.item > p"), "text", true)]
#[case::missing(None, "text", false)]
#[case::automatic(Some("automatic"), "text", false)]
#[case::markdown(Some("title, article.item > p"), "markdown", false)]
fn extraction_replay_requires_the_same_known_template_and_format(
    #[case] method: Option<&str>,
    #[case] format: &str,
    #[case] valid: bool,
) {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let (mut report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let plan = report.claims_manifest.as_mut().unwrap();
    let claim = plan
        .claims
        .iter_mut()
        .find(|c| c.family == "polite")
        .unwrap();
    "extraction".clone_into(&mut claim.family);
    for row in trials.iter_mut().filter(|r| r.family == "polite") {
        row.family.clone_from(&claim.family);
        assert!(crate::common::capture_fixture_workload(row));
        let work = row.provenance.as_mut().unwrap().workload.as_mut().unwrap();
        work.inputs.controls.insert("format".into(), format.into());
        work.inputs.controls.remove("extraction_method");
        if let Some(method) = method {
            work.inputs
                .controls
                .insert("extraction_method".into(), method.into());
        }
        row.key.workload_digest = work.inputs.comparison_digest(
            &row.family,
            row.key.workload_size.unwrap(),
            row.key.concurrency,
            row.network_profile,
            row.lifecycle,
            row.key.guarantee_axis,
        );
        claim.workload_digest = Some(row.key.workload_digest.clone());
    }
    for block in plan
        .planned_blocks
        .iter_mut()
        .filter(|b| b.family.as_deref() == Some("polite"))
    {
        block.family = Some(claim.family.clone());
        block.workload_digest = claim.workload_digest.clone().unwrap();
    }
    let mut input = release_input(&report, &trials);
    input.required_families.insert(
        "foxhound".to_owned(),
        vec!["extraction".into(), "raw".into()],
    );
    let gate = evaluate_fixture_input(&input, ReleaseGateMode::Release);
    if valid {
        assert!(
            gate.standings.iter().any(|s| s.family == "extraction"),
            "{:?}",
            gate.blocking_reasons
        );
    } else {
        assert!(
            gate.blocking_reasons
                .iter()
                .any(|r| r.kind == "invalid_claims_manifest" && r.message.contains("extraction")),
            "{:?}",
            gate.blocking_reasons
        );
        assert_eq!(gate.standings, []);
    }
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::common_ceiling(200, true)]
#[case::quietly_lowered(199, false)]
#[case::beyond_candidate_ceiling(201, false)]
fn replay_requires_the_planned_common_worker_limit(#[case] limit: u32, #[case] valid: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    let mut req = PublishRequest::new(run.clone(), root);
    req.version = Some("0.2.0".to_owned());
    let (mut report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let plan = report.claims_manifest.as_mut().unwrap();
    let claim = plan
        .claims
        .iter_mut()
        .find(|c| c.family == "polite")
        .unwrap();
    claim.concurrency = limit;
    // The request is higher than Foxhound's 200-worker ceiling. Even when
    // both arms, every digest and the plan agree, the runner must use 200.
    for row in trials.iter_mut().filter(|r| r.family == "polite") {
        row.key.concurrency = limit;
        let work = row.provenance.as_mut().unwrap().workload.as_mut().unwrap();
        work.inputs.requested_concurrency = 256;
        row.key.workload_digest = work.inputs.comparison_digest(
            &row.family,
            row.key.workload_size.unwrap(),
            limit,
            row.network_profile,
            row.lifecycle,
            row.key.guarantee_axis,
        );
        claim.workload_digest = Some(row.key.workload_digest.clone());
    }
    for block in plan
        .planned_blocks
        .iter_mut()
        .filter(|b| b.family.as_deref() == Some("polite"))
    {
        block.concurrency = limit;
        block.workload_digest = claim.workload_digest.clone().unwrap();
    }
    write_campaign(&run, &report, &trials);
    let published = publish_run_with_git(&req, &git);
    let gate = evaluate_fixture_input(&release_input(&report, &trials), ReleaseGateMode::Release);
    if valid {
        published.unwrap();
        assert!(
            gate.standings.iter().any(|s| s.family == "polite"),
            "{:?}",
            gate.blocking_reasons
        );
    } else {
        assert!(matches!(
            published,
            Err(PublishError::InvalidClaimsEvidence { .. })
        ));
        assert!(
            gate.blocking_reasons
                .iter()
                .any(|r| r.kind == "invalid_claims_manifest")
        );
        assert_eq!(gate.standings, []);
    }
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::absent("absent")]
#[case::missing_hash("missing_hash")]
#[case::different_binary("different_binary")]
#[case::zero_digest("zero_digest")]
#[case::malformed_digest("malformed_digest")]
#[case::other_product("product")]
#[case::other_version("version")]
#[case::wrong_commit("commit")]
#[case::debug("profile")]
#[case::dirty("dirty")]
#[case::allocator("allocator")]
#[case::unordered("ordering")]
#[case::foreign_training("training")]
#[case::linked_fallback("linked")]
fn replay_verifies_every_shipped_build_before_ranking(#[case] change: &str) {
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
    let mut req = PublishRequest::new(run.clone(), root);
    req.version = Some("0.2.0".to_owned());
    let row = trials
        .iter_mut()
        .find(|t| t.key.arm == "foxhound" && t.key.compile_axis == CompileAxis::Peak)
        .unwrap();
    let proof = row.provenance.as_mut().unwrap();
    match change {
        "absent" => proof.shipped_build = None,
        "linked" => proof.used_linked_fallback = true,
        "malformed_digest" => proof.binary_sha256 = Some("sha256:missing".into()),
        "zero_digest" => proof.binary_sha256 = Some(format!("sha256:{}", "0".repeat(64))),
        "missing_hash" => proof.binary_sha256 = None,
        "different_binary" => proof.binary_sha256 = Some(format!("sha256:{}", "a".repeat(64))),
        _ => {
            let shipped = proof.shipped_build.as_mut().unwrap();
            let build = &mut shipped.build_info;
            match change {
                "product" => shipped.product = goodfetch_protocol::catalog::Product::Collie,
                "version" => {
                    shipped.version =
                        goodfetch_protocol::connection::ProductVersion::parse("9.0.0").unwrap();
                }
                "commit" => "a0012345".clone_into(&mut build.commit_sha),
                "profile" => "debug".clone_into(&mut build.profile),
                "dirty" => build.tree_dirty = true,
                "allocator" => "system".clone_into(&mut build.allocator),
                "ordering" => build.symbol_ordering = false,
                "training" => build.pgo_corpus_sha256 = Some("3".repeat(64)),
                _ => unreachable!(),
            }
        }
    }
    write_campaign(&run, &report, &trials);
    let published = publish_run_with_git(&req, &git);
    assert!(matches!(
        published,
        Err(PublishError::InvalidClaimsEvidence { .. })
    ));
    let gate = evaluate_fixture_input(&release_input(&report, &trials), ReleaseGateMode::Release);
    assert!(
        gate.blocking_reasons
            .iter()
            .any(|r| r.kind == "invalid_claims_manifest"),
        "{:?}",
        gate.blocking_reasons
    );
    assert_eq!(gate.standings, []);
}

/// Covers: story:2-20, story:2-22
#[rstest::rstest]
#[case::accurate(None)]
#[case::wrong_file(Some("file"))]
#[case::malformed(Some("malformed"))]
fn published_binary_disclosures_agree_with_the_raw_trials(#[case] change: Option<&str>) {
    use goodfetch_bench::compare::{
        SHIPPED_BASE_BUILD_INFO_NOTE, ShippedBinariesMetadata, VerifiedShippedBinary,
    };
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
    let mut req = PublishRequest::new(run.clone(), root);
    req.version = Some("0.2.0".to_owned());
    // The host card belongs to one Product campaign. Collie is a separate run.
    trials.retain(|row| row.family != "browser");
    let plan = report.claims_manifest.as_mut().unwrap();
    plan.claims.retain(|claim| claim.family != "browser");
    plan.planned_blocks
        .retain(|block| block.family.as_deref() != Some("browser"));
    report.total_trial_records = trials.len();
    report.warmup_iterations_discarded = crate::common::fixture_warmups(&trials);
    let for_axis = |axis| {
        let row = trials
            .iter()
            .find(|r| r.key.arm == "foxhound" && r.key.compile_axis == axis)
            .unwrap();
        let proof = row.provenance.as_ref().unwrap();
        let build = proof.shipped_build.as_ref().unwrap();
        VerifiedShippedBinary {
            axis,
            product: build.product,
            version: build.version.clone(),
            build_info: build.build_info.clone(),
            sha256: proof.binary_sha256.clone().unwrap(),
            path: proof.binary_path.as_ref().unwrap().into(),
        }
    };
    let mut binaries = ShippedBinariesMetadata {
        base: Some(for_axis(CompileAxis::Base)),
        peak: Some(for_axis(CompileAxis::Peak)),
    };
    if change == Some("file") {
        binaries.base.as_mut().unwrap().sha256 = format!("sha256:{}", "a".repeat(64));
    }
    binaries.record_into_host(&mut report.host).unwrap();
    if change == Some("malformed") {
        report
            .host
            .soft
            .transient_notes
            .insert(SHIPPED_BASE_BUILD_INFO_NOTE.into(), "invalid".into());
    }
    write_campaign(&run, &report, &trials);
    let result = publish_run_with_git(&req, &git);
    if change.is_some() {
        assert!(matches!(result, Err(PublishError::InvalidRunData { .. })));
    } else {
        result.unwrap();
    }
}

/// Covers: story:2-20, story:2-22
#[test]
fn tampering_with_control_inputs_or_discarding_workload_evidence_blocks_replay() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (report, trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut req = PublishRequest::new(run.clone(), root);
    req.version = Some("0.2.0".to_owned());
    for change in [
        "missing",
        "request-size",
        "request-concurrency",
        "target",
        "timeout",
        "robots",
        "controls",
        "adapter-failure",
        "no-output",
        "browser-on-http",
        "no-browser-assertion",
        "unverified-warmup",
        "guarantees",
    ] {
        let mut trials = trials.clone();
        let row = trials
            .iter_mut()
            .find(|row| row.family == "polite")
            .unwrap();
        let provenance = row.provenance.as_mut().unwrap();
        match change {
            "missing" => provenance.workload = None,
            "unverified-warmup" => provenance.workload.as_mut().unwrap().verified_warmups = 0,
            "browser-on-http" | "no-browser-assertion" => {
                provenance
                    .workload
                    .as_mut()
                    .unwrap()
                    .adapter_reported_browser_launch =
                    (change == "browser-on-http").then_some(true);
            }
            "adapter-failure" => {
                provenance
                    .workload
                    .as_mut()
                    .unwrap()
                    .adapter_reported_success = Some(false);
            }
            "no-output" => {
                provenance
                    .workload
                    .as_mut()
                    .unwrap()
                    .adapter_reported_success = None;
            }
            "request-size" => provenance.workload.as_mut().unwrap().inputs.requested_pages += 1,
            "request-concurrency" => {
                provenance
                    .workload
                    .as_mut()
                    .unwrap()
                    .inputs
                    .requested_concurrency += 1;
            }
            "target" => provenance
                .workload
                .as_mut()
                .unwrap()
                .inputs
                .target
                .push_str("/changed"),
            "timeout" => provenance.workload.as_mut().unwrap().inputs.timeout_ms += 1,
            "robots" => provenance.workload.as_mut().unwrap().inputs.respect_robots = false,
            "controls" => {
                provenance
                    .workload
                    .as_mut()
                    .unwrap()
                    .inputs
                    .controls
                    .insert("format".to_owned(), "html".into());
            }
            _ => provenance.required_guarantees.clear(),
        }
        std::fs::write(
            run.join("trials.ndjson"),
            serialize_ndjson(&trials).unwrap(),
        )
        .unwrap();
        let published = publish_run_with_git(&req, &git);
        assert!(
            matches!(published, Err(PublishError::InvalidClaimsEvidence { .. })),
            "{change}"
        );
        let gate =
            evaluate_fixture_input(&release_input(&report, &trials), ReleaseGateMode::Release);
        assert!(
            gate.blocking_reasons
                .iter()
                .any(|r| r.kind == "invalid_claims_manifest"),
            "{change}"
        );
        assert_eq!(gate.standings, []);
    }
}

/// Covers: story:2-20, story:2-22
#[test]
fn publication_cannot_replace_the_prerun_plan_by_rewriting_report_and_trials() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (mut report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        13,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    // Drop a complete paired block. The remaining twelve still pass calibration.
    trials.retain(|row| row.key.block != 12);
    report.total_trial_records = trials.len();
    let manifest = report.claims_manifest.as_mut().expect("plan");
    manifest.planned_blocks.retain(|b| b.block != 12);
    let mut req = PublishRequest::new(run.clone(), root);
    req.version = Some("0.2.0".to_owned());
    req.claims_manifest = Some(manifest.clone());
    std::fs::write(
        run.join("report.json"),
        serde_json::to_vec(&report).unwrap(),
    )
    .unwrap();
    std::fs::write(
        run.join("trials.ndjson"),
        serialize_ndjson(&trials).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::InvalidClaimsEvidence { .. })
    ));
    std::fs::remove_file(run.join("trials.claims.json")).unwrap();
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::MissingClaimsManifest { .. })
    ));
}

/// Covers: story:2-20, story:2-22
#[test]
fn publication_uses_the_larger_of_calibration_and_campaign_power_floors() {
    let tmp = tempfile::tempdir().expect("tempdir");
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
    // At alpha 0.05, 103 hypotheses require 13 paired blocks even when
    // host calibration required only 12. Each scope has a real trial pair.
    let manifest = report.claims_manifest.as_mut().unwrap();
    let polite = manifest
        .claims
        .iter()
        .find(|c| c.family == "polite")
        .unwrap()
        .clone();
    let sample: Vec<_> = trials
        .iter()
        .filter(|r| r.family == "polite")
        .cloned()
        .collect();
    for concurrency in 17..115 {
        manifest.claims.push(PreRegisteredClaim {
            concurrency,
            ..polite.clone()
        });
        for mut row in sample.clone() {
            row.key.concurrency = concurrency;
            write!(row.key.attempt_id, "-c{concurrency}").unwrap();
            if row.key.arm == polite.candidate_arm {
                manifest.planned_blocks.push(row.planned_block_join_key());
            }
            trials.push(row);
        }
    }
    crate::common::plan_fixture_workloads(&mut trials, manifest);
    assert_eq!(manifest.claims.len(), 103);
    report.total_trial_records = trials.len();
    write_campaign(&run, &report, &trials);
    let mut req = PublishRequest::new(run, root);
    req.version = Some("0.2.0".to_owned());
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::InsufficientTrials {
            required_blocks: 13,
            found_blocks: 12,
            ..
        })
    ));
    let input = release_input(&report, &trials);
    let gate = evaluate_fixture_input(&input, ReleaseGateMode::Release);
    assert_eq!(gate.decision, ReleaseGateDecisionKind::InsufficientData);
    assert_eq!(gate.standings.len(), 103);
    assert_eq!(gate.behind_competitors, []);
}

/// Covers: story:2-20, story:2-22
#[test]
fn release_cannot_accept_a_precomputed_competitor_win_without_raw_trials() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let file = tmp.path().join("gate-input.json");
    let payload = serde_json::json!({
        "candidate_rows": [{"product":"foxhound", "family":"raw", "verified":100}],
        "behind_competitors": [{
            "product":"foxhound", "family":"raw", "competitor":"spider",
            "metric":"throughput_verified_per_sec", "gap":"0.5x",
            "measured_cause":"", "next_cut":"pending owner review"
        }]
    });
    std::fs::write(&file, payload.to_string()).unwrap();
    let gate = evaluate_fixture_path(&file, ReleaseGateMode::Release);
    assert_eq!(gate.behind_competitors, []);
    assert!(
        gate.blocking_reasons
            .iter()
            .any(|r| r.kind == "unverified_competitor_claims")
    );
}

/// Covers: story:2-20, story:2-22
#[test]
fn release_requires_planned_blocks_and_consistent_manifest_sources() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (report, trials) = build_synthetic_run(
        tmp.path(),
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut input = release_input(&report, &trials);
    let mode = ReleaseGateMode::Release;
    let complete = evaluate_fixture_input(&input, mode);
    assert_eq!(
        complete.decision,
        ReleaseGateDecisionKind::Pass,
        "{:?}",
        complete.blocking_reasons
    );
    input
        .claims_manifest
        .as_mut()
        .unwrap()
        .planned_blocks
        .clear();
    let unplanned = evaluate_fixture_input(&input, mode);
    assert!(
        unplanned
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "invalid_claims_manifest")
    );
    assert_eq!(unplanned.standings, []);
    input.claims_manifest = report.claims_manifest;
    input.claims_manifest.as_mut().unwrap().claims[0].id = Some("post-hoc".to_owned());
    input.claims_manifest_path = Some("trials.claims.json".into());
    let file = tmp.path().join("gate-input.json");
    std::fs::write(&file, serde_json::to_vec(&input).unwrap()).unwrap();
    let conflict = evaluate_fixture_path(&file, mode);
    assert!(
        conflict
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "invalid_claims_manifest")
    );
    assert_eq!(conflict.standings, []);
    let unresolved = evaluate_fixture_input(&input, mode);
    assert_eq!(unresolved.standings, []);
    assert!(
        unresolved
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "invalid_claims_manifest")
    );
    // Neither an inline manifest nor a second file may override the plan
    // already written beside the selected candidate trials.
    input.candidate_trials.clear();
    input.candidate_trials_path = Some("trials.ndjson".into());
    input.claims_manifest_path = Some("replacement.json".into());
    let replacement = input.claims_manifest.as_ref().unwrap();
    std::fs::write(
        tmp.path().join("replacement.json"),
        serde_json::to_vec(replacement).unwrap(),
    )
    .unwrap();
    std::fs::write(&file, serde_json::to_vec(&input).unwrap()).unwrap();
    let substituted = evaluate_fixture_path(&file, mode);
    assert_eq!(substituted.standings, []);
    assert!(
        substituted
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "invalid_claims_manifest")
    );
    std::fs::remove_file(tmp.path().join("trials.claims.json")).unwrap();
    let missing = evaluate_fixture_path(&file, mode);
    assert!(
        missing
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "missing_claims_manifest")
    );
}

/// Covers: story:2-20, story:2-22
#[test]
fn release_cannot_replace_the_calibrated_margin_or_ignore_a_second_calibration() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (report, trials) = build_synthetic_run(
        tmp.path(),
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mode = ReleaseGateMode::Release;
    let mut input = release_input(&report, &trials);
    input.rope_delta = 0.5;
    let wider = evaluate_fixture_input(&input, mode);
    assert!(
        wider
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "invalid_calibration_config")
    );
    assert!(wider.standings.is_empty() && wider.behind_competitors.is_empty());

    input.rope_delta = input.calibration.as_ref().unwrap().rope_delta;
    input.calibration_path = Some("calibration.toml".into());
    let file = tmp.path().join("gate-input.json");
    std::fs::write(&file, serde_json::to_vec(&input).unwrap()).unwrap();
    assert_eq!(
        evaluate_fixture_path(&file, mode).decision,
        ReleaseGateDecisionKind::Pass
    );
    save_calibration_to_path(
        &tmp.path().join("calibration.toml"),
        &crate::common::calibrated_config(15),
    )
    .unwrap();
    let conflict = evaluate_fixture_path(&file, mode);
    assert!(
        conflict
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "invalid_calibration_config")
    );
    assert!(conflict.standings.is_empty() && conflict.behind_competitors.is_empty());

    input.calibration_path = None;
    input.calibration.as_mut().unwrap().alpha = 0.1;
    let uncalibrated = evaluate_fixture_input(&input, mode);
    assert_ne!(uncalibrated.decision, ReleaseGateDecisionKind::Pass);
    assert_eq!(uncalibrated.behind_competitors, []);
    assert!(
        uncalibrated
            .standings
            .iter()
            .all(|standing| !standing.publishable)
    );
}

/// Covers: story:2-20, story:2-22
#[test]
fn release_checks_calibration_for_every_claim_even_when_base_satisfies_the_family_minimum() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (mut report, mut trials) = build_synthetic_run(
        tmp.path(),
        VERSION_COMMIT,
        15,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    trials.retain(|r| {
        r.family != "raw" || r.key.compile_axis == CompileAxis::Base || r.key.block < 12
    });
    report
        .claims_manifest
        .as_mut()
        .unwrap()
        .planned_blocks
        .retain(|b| {
            b.family.as_deref() != Some("raw")
                || b.compile_axis == CompileAxis::Base
                || b.block < 12
        });
    let mut input = release_input(&report, &trials);
    input.calibration = Some(crate::common::calibrated_config(15));
    let gate = evaluate_fixture_input(&input, ReleaseGateMode::Release);
    assert_eq!(gate.decision, ReleaseGateDecisionKind::InsufficientData);
    assert!(
        gate.blocking_reasons
            .iter()
            .all(|r| r.kind == "insufficient_blocks")
    );
    assert!(!gate.behind_competitors.iter().any(|r| r.family == "raw"));
}

/// Covers: story:2-20, story:2-22
#[test]
fn default_scoped_claims_cannot_represent_a_whole_release() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (mut report, mut trials) = build_synthetic_run(
        tmp.path(),
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let manifest = report.claims_manifest.as_mut().unwrap();
    for key in manifest
        .planned_blocks
        .iter_mut()
        .filter(|k| k.family.as_deref() == Some("browser"))
    {
        key.guarantee_axis = GuaranteeAxis::Default;
    }
    for claim in manifest.claims.iter_mut().filter(|c| c.family == "browser") {
        claim.guarantee_axis = GuaranteeAxis::Default;
    }
    for row in trials.iter_mut().filter(|r| r.family == "browser") {
        row.key.guarantee_axis = GuaranteeAxis::Default;
        row.wall_ms = if row.key.arm == "collie" {
            900.0
        } else {
            100.0
        };
        row.window_ms = row.wall_ms;
        row.usage.wall_seconds = row.wall_ms / 1_000.0;
    }
    crate::common::plan_fixture_workloads(&mut trials, manifest);
    for stripped in [false, true] {
        if stripped {
            for row in trials.iter_mut().filter(|r| r.family == "browser") {
                row.provenance.as_mut().unwrap().workload = None;
            }
        }
        let gate =
            evaluate_fixture_input(&release_input(&report, &trials), ReleaseGateMode::Release);
        assert_eq!(gate.decision, ReleaseGateDecisionKind::Failed);
        assert!(
            gate.blocking_reasons
                .iter()
                .any(|r| r.kind == "invalid_claims_manifest")
        );
        assert_eq!(gate.standings, []);
        assert_eq!(gate.behind_competitors, []);
    }
}

/// Covers: story:2-20, story:2-22
#[test]
fn mixed_primary_metrics_in_one_family_cannot_produce_a_best_rival() {
    let tmp = tempfile::tempdir().expect("tempdir");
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
    let manifest = report.claims_manifest.as_mut().unwrap();
    let mut claim = manifest
        .claims
        .iter()
        .find(|c| c.family == "raw" && c.compile_axis == CompileAxis::Peak)
        .unwrap()
        .clone();
    claim.rival_arm = "crawlee-js".to_owned();
    claim.rival_allocator = Some("v8".to_owned());
    claim.primary_metric = PrimaryMetric::WallMsPerVerified;
    manifest.claims.push(claim);
    for block in 0..12 {
        let mut row = make_trial(
            VERSION_COMMIT,
            "raw",
            "crawlee-js",
            "3.18.2",
            block,
            10.0,
            1000,
            true,
        );
        crate::common::capture_fixture_workload(&mut row);
        trials.push(row);
    }
    report.total_trial_records = trials.len();
    report.warmup_iterations_discarded = crate::common::fixture_warmups(&trials);
    write_campaign(&run, &report, &trials);
    let mut req = PublishRequest::new(run, root);
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    assert!(matches!(publish_run_with_git(&req, &git),
        Err(PublishError::InvalidClaimsEvidence { reason }) if reason.contains("multiple primary metrics")
    ));
}

/// Covers: story:2-20, story:2-22
#[test]
fn spider_peak_control_cannot_replace_the_predeclared_primary_in_rankings() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    write_announced_spider_and_crawlee(&root);
    let (report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    for row in &mut trials {
        if row.key.arm == "spider" && row.key.allocator.as_deref() == Some("mimalloc") {
            row.window_ms = 25.0;
            row.wall_ms = 25.0;
            row.usage.wall_seconds = 0.025;
        }
    }
    std::fs::write(
        run.join("trials.ndjson"),
        serialize_ndjson(&trials).unwrap(),
    )
    .unwrap();
    let mut req = PublishRequest::new(run, root);
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    let result = publish_run_with_git(&req, &git).expect("publish");
    let summary = &result.summary;
    let raw = summary
        .best_rival_conclusions
        .iter()
        .find(|c| c.family == "raw" && c.compile_axis == CompileAxis::Peak)
        .expect("Peak raw");
    assert_eq!(raw.best_rival_allocator.as_deref(), Some("jemalloc"));
    assert_eq!(raw.eligible_rivals.len(), 1);
    assert!(
        summary
            .cells
            .iter()
            .any(|c| c.arm == "spider" && c.allocator.as_deref() == Some("mimalloc"))
    );
    assert!(summary.pareto_frontier_conclusions.iter().all(|c| {
        !c.frontier_arms
            .iter()
            .any(|arm| arm.starts_with("spider") && arm.contains("mimalloc"))
    }));
    let gate = evaluate_fixture_input(&release_input(&report, &trials), ReleaseGateMode::Release);
    assert_eq!(
        gate.decision,
        ReleaseGateDecisionKind::Pass,
        "{:?}",
        gate.blocking_reasons
    );
    assert!(
        !gate
            .behind_competitors
            .iter()
            .any(|row| row.competitor == "spider")
    );
}

/// Covers: story:2-20, story:2-22
#[test]
fn descriptive_only_publication_discloses_observations_without_claims() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (mut report, mut trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        1,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    trials.retain(|row| row.key.arm == "collie");
    assert_eq!(trials.len(), 1);
    let row = &mut trials[0];
    row.family = "auto".to_owned();
    row.key.settings_profile = Some("descriptive/matched".to_owned());
    report.claims_manifest = None;
    report.total_trial_records = trials.len();
    let mut req = PublishRequest::new(run.clone(), root);
    req.version = Some("0.2.0".to_owned());
    // A calibration file supplied at replay cannot override the runner's verdict.
    let mut uncalibrated = report.clone();
    uncalibrated.publishable = false;
    write_campaign(&run, &uncalibrated, &trials);
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::NotPublishable { .. })
    ));
    write_campaign(&run, &report, &trials);
    let output = publish_run_with_git(&req, &git).expect("disclose descriptive measurements");
    let summary = output.summary;
    assert_eq!(summary.cells.len(), 1);
    assert!(summary.cells[0].views.as_ref().unwrap().is_descriptive());
    assert_eq!(summary.holm_family_size, 0);
    assert!(summary.standings.is_empty() && summary.claims.is_empty());
    assert!(
        summary.pareto_frontier_conclusions.is_empty() && summary.best_rival_conclusions.is_empty()
    );
    let prose = std::fs::read_to_string(output.compare_dir.join("report.md")).unwrap();
    assert!(prose.contains("Descriptive observations"));
    assert_eq!(summary.products, ["Goodfetch Collie"]);
    assert!(prose.contains("**Products:** Goodfetch Collie\n"));
    assert!(prose.contains("descriptive/matched"));
    let arm = &summary.nutrition_label.as_ref().unwrap().arm_summaries[0];
    assert!(arm.compute_usd_per_1k_verified.is_none());
    assert!(arm.dedicated_host_usd_per_1k_verified.is_none());
    trials[0].oracle_ok = false;
    trials[0].false_success_count = 1;
    trials[0].invalidation = InvalidationState::InvalidatedOracle {
        reason: "descriptive lifecycle mismatch".to_owned(),
    };
    write_campaign(&run, &report, &trials);
    let output = publish_run_with_git(&req, &git).expect("retain the diagnostic failure");
    let view = output.summary.cells[0].views.as_ref().unwrap();
    assert_eq!(view.view1_raw.false_success_count, 1);
    assert_eq!(view.blocks_completed, 0);
    assert_eq!(output.summary.standings, []);
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/action_witness/negative_mixed_outcomes_and_invalid_observation.json");
    trials[0].family = "collie".to_owned();
    trials[0].invalidation = InvalidationState::Valid;
    trials[0].action_witness =
        Some(goodfetch_bench::witness::action::evaluate_action_witness_file(&fixture).unwrap());
    write_campaign(&run, &report, &trials);
    let actions = publish_run_with_git(&req, &git).expect("retain the action outcomes");
    let evidence: goodfetch_bench::publish::PublishedTrialSummary =
        serde_json::from_slice(&std::fs::read(actions.compare_dir.join("trials.json")).unwrap())
            .unwrap();
    assert_eq!(
        evidence.published_trials[0].action_witness,
        trials[0].action_witness
    );
    for reason in [
        InvalidationState::InvalidatedHost {
            reason: "host noise".to_owned(),
        },
        InvalidationState::InvalidatedNetwork {
            reason: "shaper failed".to_owned(),
        },
    ] {
        trials[0].invalidation = reason;
        write_campaign(&run, &report, &trials);
        assert!(matches!(
            publish_run_with_git(&req, &git),
            Err(PublishError::FailedSameWork { .. })
        ));
    }
    trials[0].invalidation = InvalidationState::Valid;
    trials[0].surviving_children = 1;
    write_campaign(&run, &report, &trials);
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::FailedSameWork { .. })
    ));
}

/// Covers: story:2-20, story:2-22
#[test]
fn relabelled_diagnostics_cannot_acquire_a_speed_claim() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run = tmp.path().join("run");
    let root = tmp.path().join("repo");
    let git = setup_repo_competitors(&root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (report, trials) = build_synthetic_run(
        &run,
        VERSION_COMMIT,
        12,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut req = PublishRequest::new(run.clone(), root);
    req.version = Some("0.2.0".to_owned());
    for family in ["auto", "collie", "w8-antibot"] {
        let mut report = report.clone();
        let mut trials = trials.clone();
        for row in trials.iter_mut().filter(|r| r.family == "browser") {
            row.family = family.to_owned();
        }
        let manifest = report.claims_manifest.as_mut().unwrap();
        for key in manifest
            .planned_blocks
            .iter_mut()
            .filter(|k| k.family.as_deref() == Some("browser"))
        {
            key.family = Some(family.to_owned());
        }
        for claim in manifest.claims.iter_mut().filter(|c| c.family == "browser") {
            claim.family = family.to_owned();
        }
        write_campaign(&run, &report, &trials);
        assert!(
            matches!(
                publish_run_with_git(&req, &git),
                Err(PublishError::InvalidClaimsEvidence { .. })
            ),
            "{family}"
        );
        let gate =
            evaluate_fixture_input(&release_input(&report, &trials), ReleaseGateMode::Release);
        assert!(
            gate.blocking_reasons
                .iter()
                .any(|r| r.kind == "invalid_claims_manifest")
        );
        assert_eq!(gate.standings, []);
    }
}

/// Covers: story:2-20, story:2-22
#[test]
fn descriptive_cells_stay_visible_without_changing_claims_or_coverage() {
    let tmp = tempfile::tempdir().expect("tempdir");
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
    let mut extra = trials[0].clone();
    extra.key.attempt_id = "diagnostic".to_owned();
    extra.family = "standalone".to_owned();
    extra.key.settings_profile = Some("descriptive/matched".to_owned());
    extra.provenance = None;
    extra.oracle_ok = false;
    extra.invalidation = InvalidationState::InvalidatedOracle {
        reason: "diagnostic capability mismatch".to_owned(),
    };
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/action_witness/negative_mixed_outcomes_and_invalid_observation.json");
    extra.action_witness =
        Some(goodfetch_bench::witness::action::evaluate_action_witness_file(&fixture).unwrap());
    trials.push(extra);
    report.total_trial_records = trials.len();
    write_campaign(&run, &report, &trials);
    let mut req = PublishRequest::new(run, root);
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    let output = publish_run_with_git(&req, &git).expect("descriptive row disclosed");
    assert!(output.summary.cells.iter().any(|c| {
        c.family == "standalone"
            && c.views
                .as_ref()
                .is_some_and(goodfetch_bench::views::CellThreePlusOneViews::is_descriptive)
    }));
    assert!(
        output
            .summary
            .four_level
            .as_ref()
            .unwrap()
            .level3_end_to_end_jobs
            .job_axes_summary
            .iter()
            .all(|job| job.family != "standalone")
    );
    assert!(
        !output
            .summary
            .pareto_frontier_conclusions
            .iter()
            .any(|scope| scope.family == "standalone")
    );
    let mut input = release_input(&report, &trials);
    let mode = ReleaseGateMode::Release;
    let decision = evaluate_fixture_input(&input, mode);
    assert_eq!(
        decision.decision,
        ReleaseGateDecisionKind::Pass,
        "{:?}",
        decision.blocking_reasons
    );
    assert_eq!(decision.action_outcomes.len(), 1);
    for (invalidation, survivors, kind) in [
        (
            InvalidationState::InvalidatedHost {
                reason: "host noise".to_owned(),
            },
            0,
            "invalidated_host",
        ),
        (
            InvalidationState::InvalidatedNetwork {
                reason: "shaper failed".to_owned(),
            },
            0,
            "invalidated_network",
        ),
        (InvalidationState::Valid, 1, "surviving_children"),
    ] {
        let mut contaminated = input.clone();
        let diagnostic = contaminated.candidate_trials.last_mut().unwrap();
        diagnostic.invalidation = invalidation;
        diagnostic.surviving_children = survivors;
        let blocked = evaluate_fixture_input(&contaminated, mode);
        assert_ne!(blocked.decision, ReleaseGateDecisionKind::Pass);
        assert!(blocked.blocking_reasons.iter().any(|r| r.kind == kind));
        assert!(
            blocked
                .standings
                .iter()
                .all(|standing| !standing.publishable)
        );
        assert_eq!(blocked.behind_competitors, []);
    }
    input
        .required_families
        .insert("foxhound".to_owned(), vec!["standalone".to_owned()]);
    let decision = evaluate_fixture_input(&input, ReleaseGateMode::Release);
    assert!(
        decision
            .blocking_reasons
            .iter()
            .any(|r| r.kind == "missing_required_family")
    );
    assert!(
        !decision
            .blocking_reasons
            .iter()
            .any(|r| r.kind.starts_with("provenance_"))
    );
}

/// Covers: story:2-20, story:2-22
#[test]
fn publishes_whole_run_including_losses_and_inconclusive_with_product_names_and_claims() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path().join("run");
    let repo_root = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    let git = setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (raw_report, _) = build_synthetic_run(
        &run_dir,
        VERSION_COMMIT,
        8,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );

    write_announced_spider_and_crawlee(&repo_root);

    let mut req = PublishRequest::new(run_dir, repo_root.clone());
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    let outcome = publish_run_with_git(&req, &git).expect("publish whole run");

    // Whole run: every cell written, nothing omitted.
    assert_eq!(outcome.summary.cells.len(), raw_report.views.len());
    // A single arm summary must never borrow a price from a different
    // scenario or from the first of several builds. Keep each cell's cost.
    let label = outcome.summary.nutrition_label.as_ref().unwrap();
    for arm in &label.arm_summaries {
        let rows: Vec<_> = outcome
            .summary
            .cells
            .iter()
            .filter(|c| c.arm == arm.arm)
            .collect();
        assert_eq!(arm.cells_count, Some(rows.len()));
        for row in &rows {
            let view = row.views.as_ref().expect("published view");
            assert!(
                view.view4_compute_density
                    .usd_per_1k_verified
                    .as_usd()
                    .is_some()
            );
        }
        assert_eq!(
            arm.compute_usd_per_1k_verified.is_some(),
            rows.len() == 1,
            "{}",
            arm.arm
        );
        assert_eq!(
            arm.dedicated_host_usd_per_1k_verified.is_some(),
            rows.len() == 1,
            "{}",
            arm.arm
        );
    }
    assert_eq!(
        outcome.summary.products,
        vec![
            "Goodfetch Collie".to_owned(),
            "Goodfetch Foxhound".to_owned()
        ]
    );

    // Losses (Behind) and Inconclusive verdicts are both present alongside Ahead.
    let verdicts_json: PublishedVerdicts = serde_json::from_str(
        &std::fs::read_to_string(outcome.result_dir.join("verdicts.json")).expect("read verdicts"),
    )
    .expect("parse verdicts");
    let observed_verdicts: Vec<StandingVerdict> = verdicts_json
        .standings
        .iter()
        .filter_map(|s| s.standing.as_ref().map(|c| c.verdict))
        .collect();
    assert!(observed_verdicts.contains(&StandingVerdict::Ahead));
    assert!(observed_verdicts.contains(&StandingVerdict::Behind));
    assert!(observed_verdicts.contains(&StandingVerdict::Inconclusive));
    assert_eq!(verdicts_json.claims.len(), verdicts_json.standings.len());
    let unresolved = verdicts_json
        .claims
        .iter()
        .find(|c| c.family == "browser")
        .unwrap();
    assert_eq!(unresolved.verdict, Some(StandingVerdict::Inconclusive));
    assert_eq!(
        serde_json::to_value(unresolved).unwrap()["inference"]["status"],
        "evaluated"
    );

    // Every result names its Product (ADR 0094).
    let compare_json: PublishedCompareReport = serde_json::from_str(
        &std::fs::read_to_string(outcome.compare_dir.join("report.json"))
            .expect("read compare report.json"),
    )
    .expect("parse compare report.json");
    assert!(
        compare_json
            .products
            .contains(&"Goodfetch Collie".to_owned())
    );
    assert!(
        compare_json
            .products
            .contains(&"Goodfetch Foxhound".to_owned())
    );
}

/// Covers: story:2-64
#[test]
fn redacts_traces_and_links_raw_data_and_callgrind_as_digest_release_assets() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path().join("run");
    let repo_root = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    let git = setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT);
    build_synthetic_run(
        &run_dir,
        VERSION_COMMIT,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );

    // Add raw traces with sensitive tokens/paths/emails and a Callgrind output.
    std::fs::create_dir_all(run_dir.join("traces")).expect("mkdir traces");
    std::fs::write(
        run_dir.join("traces/foxhound.log"),
        "GET http://corpus.localhost/page-1\n\
         Authorization: Bearer super_secret_token_12345\n\
         Cookie: session=abc123\n\
         path=/Users/alice/private/key.pem\n\
         contact=alice@example.com\n",
    )
    .expect("write trace");
    std::fs::create_dir_all(run_dir.join("callgrind")).expect("mkdir callgrind");
    std::fs::write(
        run_dir.join("callgrind/foxhound-raw.out"),
        "events: Ir\nfl=/home/alice/goodfetch/src/lib.rs\n1 1000\n",
    )
    .expect("write callgrind");

    let mut req = PublishRequest::new(run_dir, repo_root.clone());
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    let outcome = publish_run_with_git(&req, &git).expect("publish with assets");

    let manifest: ReleaseAssetManifest = serde_json::from_str(
        &std::fs::read_to_string(outcome.result_dir.join("release-assets.json"))
            .expect("read release-assets.json"),
    )
    .expect("parse release-assets.json");
    assert_eq!(manifest.release_tag, "v0.2.0");
    assert_eq!(manifest.assets.len(), 3);

    // Every asset digest matches its staged file and contains zero raw secrets.
    for asset in &manifest.assets {
        let staged = outcome.assets_staging_dir.join(&asset.name);
        assert!(staged.is_file(), "staged asset `{}` exists", asset.name);
        let bytes = std::fs::read(&staged).expect("read staged asset");
        assert_eq!(asset.sha256, sha256_prefixed(&bytes));
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("super_secret_token_12345"));
        assert!(!text.contains("session=abc123"));
        assert!(!text.contains("/Users/alice"));
        assert!(!text.contains("/home/alice"));
        assert!(!text.contains("alice@example.com"));
    }

    // Loopback Proving ground URL stays readable in redacted trace.
    let trace_staged = std::fs::read_to_string(
        outcome
            .assets_staging_dir
            .join("trace-redacted-foxhound.log"),
    )
    .expect("read redacted trace");
    assert!(trace_staged.contains("http://corpus.localhost/page-1"));

    // Raw traces and Callgrind outputs are NOT copied into bench/results/ (ADR 0032).
    assert!(!outcome.result_dir.join("traces").exists());
    assert!(!outcome.result_dir.join("callgrind").exists());

    // Comparison report links each asset by its SHA-256 digest.
    let report_md =
        std::fs::read_to_string(outcome.compare_dir.join("report.md")).expect("read report.md");
    for asset in &manifest.assets {
        assert!(report_md.contains(&asset.sha256));
        assert!(report_md.contains(&asset.url));
    }
}

/// Covers: story:2-21, story:2-26
#[test]
fn regenerates_root_benchmarks_page_with_products_history_rerun_and_correction_route() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_root = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    // Publish 0.2.0 on 2026-12-15.
    let run_v = tmp.path().join("run-v");
    let git = setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT);
    build_synthetic_run(
        &run_v,
        VERSION_COMMIT,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut req_v = PublishRequest::new(run_v, repo_root.clone());
    req_v.version = Some("0.2.0".to_owned());
    req_v.publish_date = Some(IsoDate::parse("2026-12-15").expect("date"));
    publish_run_with_git(&req_v, &git).expect("publish 0.2.0");

    // Publish inter-version commit on 2026-12-20.
    let run_c = tmp.path().join("run-c");
    let git = setup_repo_competitors(&repo_root, git, INTER_VERSION_COMMIT);
    build_synthetic_run(
        &run_c,
        INTER_VERSION_COMMIT,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut req_c = PublishRequest::new(run_c, repo_root.clone());
    req_c.commit = Some(INTER_VERSION_COMMIT.to_owned());
    req_c.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    publish_run_with_git(&req_c, &git).expect("publish inter-version commit");

    let doc_path = repo_root.join(BENCHMARKS_DOC_REL_PATH);
    let doc = std::fs::read_to_string(&doc_path).expect("read docs/root/benchmarks.md");

    // Both results kept, dated, newest-first, naming Products reached (ADR 0097).
    let pos_commit = doc
        .find("2026-12-20-444444444444")
        .expect("inter-version entry listed");
    let pos_version = doc.find("`0.2.0`").expect("versioned entry listed");
    assert!(pos_commit < pos_version, "newest result must appear first");
    assert!(doc.contains("Goodfetch Collie"));
    assert!(doc.contains("Goodfetch Foxhound"));
    assert!(doc.contains("Hetzner CCX53"));
    assert!(doc.contains("bench/results/0.2.0/compare/report.md"));
    assert!(doc.contains("bench/results/2026-12-20-444444444444/compare/report.md"));
    assert!(doc.contains("## How to send a correction"));
    assert!(doc.contains("Proving ground"));
    assert!(doc.contains("release binary"));

    // Verify earlier summary.json is preserved untouched.
    let earlier_summary: PublishedSummary = serde_json::from_str(
        &std::fs::read_to_string(repo_root.join("bench/results/0.2.0/summary.json"))
            .expect("earlier summary preserved"),
    )
    .expect("parse earlier summary");
    assert_eq!(earlier_summary.published_date.to_string(), "2026-12-15");
}

fn git_at(repo: &Path) -> impl Fn(&[&str]) -> String + Copy + '_ {
    move |args| {
        let out = std::process::Command::new("git")
            .current_dir(repo)
            .args(["-c", "core.autocrlf=false"])
            .args(args)
            .output()
            .expect("invoke git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }
}

#[test]
fn system_git_inspector_verifies_real_tags_harness_diff_and_main_ancestry() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_root = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    let run_git = git_at(&repo_root);

    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.name", "Test User"]);
    run_git(&["config", "user.email", "test@example.com"]);

    let _ = setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT);
    std::fs::create_dir_all(repo_root.join("goodfetch-bench/src")).expect("mkdir src");
    std::fs::write(repo_root.join("goodfetch-bench/src/compare.rs"), "// v1\n").expect("write");
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "initial release commit"]);
    run_git(&["tag", "v0.2.0"]);

    // Harness-only correction commit on top of v0.2.0.
    std::fs::write(repo_root.join("goodfetch-bench/src/compare.rs"), "// v2\n").expect("write");
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "harness correction"]);
    let head_sha = run_git(&["rev-parse", "HEAD"]);

    let run_dir = tmp.path().join("run");
    build_synthetic_run(
        &run_dir,
        &head_sha,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );

    let mut req = PublishRequest::new(run_dir, repo_root.clone());
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-22").expect("date"));
    let outcome = goodfetch_bench::publish::publish_run(&req)
        .expect("real SystemGitInspector accepts harness-only diff over tag v0.2.0");
    assert!(outcome.summary.harness_correction.is_some());
    assert!(
        repo_root
            .join("bench/results/0.2.0/compare/report.md")
            .is_file()
    );
    assert!(repo_root.join(BENCHMARKS_DOC_REL_PATH).is_file());
}

#[test]
fn review_regressions_redaction_json_min_blocks_and_claims_metadata() {
    // S3: Redaction preserves valid JSON and scrubs PII before AND after header matches.
    let json_line = r#"{"path":"/Users/alice/run.sh","hdr":"Authorization: Bearer secret_xyz","email":"bob@example.com","url":"http://corpus.localhost/p1"}"#;
    let redacted = redact_trace_content(json_line);
    let parsed: serde_json::Value =
        serde_json::from_str(&redacted).expect("redacted structured JSON stays valid JSON");
    assert!(!redacted.contains("/Users/alice"));
    assert!(!redacted.contains("secret_xyz"));
    assert!(!redacted.contains("bob@example.com"));
    assert_eq!(parsed["url"], "http://corpus.localhost/p1");

    // S5: min_blocks < MIN_EXPLORATORY_BLOCKS (5) is refused fail-closed.
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path().join("run");
    let repo_root = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");
    let git = setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT);
    build_synthetic_run(
        &run_dir,
        VERSION_COMMIT,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut low_req = PublishRequest::new(run_dir.clone(), repo_root.clone());
    low_req.version = Some("0.2.0".to_owned());
    low_req.min_blocks = 1;
    assert!(matches!(
        publish_run_with_git(&low_req, &git).expect_err("min_blocks < 5 must fail"),
        PublishError::InvalidRunData { .. }
    ));

    // P5 + S4: Generated claims include concurrency (`-c16`), `st.rope_delta`, and typed ClaimDirection.
    let mut ok_req = PublishRequest::new(run_dir, repo_root);
    ok_req.version = Some("0.2.0".to_owned());
    ok_req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    let outcome = publish_run_with_git(&ok_req, &git).expect("publish");
    assert_eq!(
        outcome.summary.claims.len(),
        outcome.summary.standings.len()
    );
    for claim in &outcome.summary.claims {
        assert!(
            claim.id.contains(&format!("-c{}-", claim.concurrency)),
            "claim id must include concurrency: {}",
            claim.id
        );
        assert_eq!(claim.direction, ClaimDirection::HigherIsBetter);
        assert!((claim.minimum_effect_delta - 0.05).abs() < 1e-12);
    }
}

#[test]
fn review_regressions_version_bump_manifests_held_raw_trials_and_strict_locks() {
    // P1a: Version bumps across Cargo.toml, package.json, pyproject.toml, and profiles.*.notes
    // produce the exact same config_digest; changing a feature or adapter source changes it.
    let m1 = r#"name = "spider"
version = "2.53.9"
lockfile = "Cargo.lock"
[profiles.base_matched]
allocator = "system"
notes = "Spider 2.53.9 release build"
"#;
    let m2 = r#"name = "spider"
version = "2.54.0"
lockfile = "Cargo.lock"
[profiles.base_matched]
allocator = "system"
notes = "Spider 2.54.0 release build"
"#;
    let files_v1 = BTreeMap::from([
        (
            "Cargo.toml".to_owned(),
            b"[package]\nname = \"cmp\"\nversion = \"0.1.0\"\n[dependencies]\nspider = { version = \"=2.53.9\", features = [\"sync\"] }\n".to_vec(),
        ),
        (
            "package.json".to_owned(),
            b"{\"version\":\"1.0.0\",\"dependencies\":{\"@crawlee/cheerio\":\"3.18.2\"}}".to_vec(),
        ),
        (
            "pyproject.toml".to_owned(),
            b"[project]\nname = \"cmp\"\nversion = \"0.1.0\"\ndependencies = [\"scrapy==2.19.0\"]\n"
                .to_vec(),
        ),
        ("src/main.rs".to_owned(), b"fn main() {}\n".to_vec()),
    ]);
    let files_v2 = BTreeMap::from([
        (
            "Cargo.toml".to_owned(),
            b"[package]\nname = \"cmp\"\nversion = \"0.2.0\"\n[dependencies]\nspider = { version = \"=2.54.0\", features = [\"sync\"] }\n".to_vec(),
        ),
        (
            "package.json".to_owned(),
            b"{\"version\":\"2.0.0\",\"dependencies\":{\"@crawlee/cheerio\":\"3.19.0\"}}".to_vec(),
        ),
        (
            "pyproject.toml".to_owned(),
            b"[project]\nname = \"cmp\"\nversion = \"0.2.0\"\ndependencies = [\"scrapy==2.20.0\"]\n"
                .to_vec(),
        ),
        ("src/main.rs".to_owned(), b"fn main() {}\n".to_vec()),
    ]);
    let d1 = compute_config_digest_from_parts(m1, &files_v1).expect("d1");
    let d2 = compute_config_digest_from_parts(m2, &files_v2).expect("d2");
    assert_eq!(
        d1, d2,
        "manifest version bumps must not change config_digest"
    );

    // P2: Held competitors are withheld from staged trials-raw.ndjson before day 14.
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path().join("run");
    let repo_root = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");
    let git = setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT);
    build_synthetic_run(
        &run_dir,
        VERSION_COMMIT,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    let mut req = PublishRequest::new(run_dir.clone(), repo_root.clone());
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-10").expect("date"));
    let early = publish_run_with_git(&req, &git).expect("publish with unannounced competitors");
    let staged_trials = std::fs::read_to_string(early.assets_staging_dir.join("trials-raw.ndjson"))
        .expect("read staged trials-raw.ndjson");
    assert!(staged_trials.contains("\"arm\":\"foxhound\""));
    assert!(
        !staged_trials.contains("\"arm\":\"spider\""),
        "held spider trials must be withheld from staged trials-raw.ndjson"
    );
    assert!(
        !staged_trials.contains("\"arm\":\"crawlee-js\""),
        "held crawlee-js trials must be withheld from staged trials-raw.ndjson"
    );

    // P3b: Unrelated transitive crate version in Cargo.lock or prefix version (3.18.20) in pnpm-lock.yaml is refused.
    let bad_lock_git = git
        .with_competitor(
            VERSION_COMMIT,
            "spider",
            &spider_manifest("2.53.9"),
            "Cargo.lock",
            "[[package]]\nname = \"unrelated-crate\"\nversion = \"2.53.9\"\n[[package]]\nname = \"spider\"\nversion = \"2.50.0\"\n",
        )
        .with_competitor(
            VERSION_COMMIT,
            "crawlee-js",
            &crawlee_manifest("3.18.2"),
            "pnpm-lock.yaml",
            "packages:\n  '@crawlee/cheerio@3.18.20':\n    version: 3.18.20\n",
        );
    assert!(matches!(
        publish_run_with_git(&req, &bad_lock_git).expect_err("transitive/prefix lock must fail"),
        PublishError::LockfileVersionMismatch { .. }
    ));
}

#[test]
fn review_regression_is_on_main_rejects_feature_branch_and_accepts_origin_main() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_root = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    let run_git = git_at(&repo_root);

    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.name", "Test User"]);
    run_git(&["config", "user.email", "test@example.com"]);
    let _ = setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT);
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "base main"]);
    let base_sha = run_git(&["rev-parse", "HEAD"]);

    // Advance origin/main ahead of local main, and create a separate feature branch commit.
    run_git(&["checkout", "-b", "tmp-origin"]);
    std::fs::write(repo_root.join("note.txt"), "origin ahead\n").expect("write");
    run_git(&["add", "note.txt"]);
    run_git(&["commit", "-m", "origin main ahead"]);
    let origin_main_sha = run_git(&["rev-parse", "HEAD"]);
    run_git(&["update-ref", "refs/remotes/origin/main", &origin_main_sha]);

    run_git(&["checkout", "-b", "feature-branch", &base_sha]);
    std::fs::write(repo_root.join("feat.txt"), "feature\n").expect("write");
    run_git(&["add", "feat.txt"]);
    run_git(&["commit", "-m", "feature commit"]);
    let feature_sha = run_git(&["rev-parse", "HEAD"]);

    let inspector = goodfetch_bench::publish::SystemGitInspector;
    assert!(
        !inspector
            .is_on_main(&repo_root, &feature_sha)
            .expect("check feature"),
        "feature branch commit must not be accepted as on main"
    );
    assert!(
        inspector
            .is_on_main(&repo_root, &origin_main_sha)
            .expect("check origin/main"),
        "commit on origin/main ahead of lagging local main must be accepted"
    );
}

#[test]
fn publish_rejects_uncalibrated_or_missing_calibration_config() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_root = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    let git = setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT);
    let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
    build_synthetic_run(&run_dir, VERSION_COMMIT, 6, host, true);

    // 1. Overwrite run_dir/calibration.toml with `calibrated = false` -> rejected fail-closed.
    let uncal = load_builtin_calibration();
    assert!(!uncal.calibrated);
    save_calibration_to_path(&run_dir.join("calibration.toml"), &uncal)
        .expect("write uncalibrated calibration.toml");
    let mut req = PublishRequest::new(run_dir.clone(), repo_root.clone());
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-10").expect("date"));
    let err_uncal =
        publish_run_with_git(&req, &git).expect_err("uncalibrated run calibration.toml must fail");
    assert!(
        matches!(
            err_uncal,
            PublishError::Calibration(CalibrationConfigError::Uncalibrated { .. })
        ),
        "expected Uncalibrated error, got: {err_uncal:?}"
    );

    // An alternate configuration cannot substitute for the one used by the run.
    let alternate = tmp.path().join("alternate.toml");
    save_calibration_to_path(&alternate, &crate::common::calibrated_config(12)).unwrap();
    req.calibration_config = Some(alternate);
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::Calibration(
            CalibrationConfigError::Uncalibrated { .. }
        ))
    ));
    save_calibration_to_path(
        &run_dir.join("calibration.toml"),
        &crate::common::calibrated_config(15),
    )
    .unwrap();
    assert!(matches!(
        publish_run_with_git(&req, &git),
        Err(PublishError::Calibration(CalibrationConfigError::Invalid(
            _
        )))
    ));
    req.calibration_config = None;

    // 2. Removing run_dir/calibration.toml falls back to uncalibrated built-in -> rejected fail-closed.
    std::fs::remove_file(run_dir.join("calibration.toml")).expect("remove calibration.toml");
    let err_missing = publish_run_with_git(&req, &git)
        .expect_err("missing calibration.toml with uncalibrated built-in must fail");
    assert!(
        matches!(
            err_missing,
            PublishError::Calibration(CalibrationConfigError::Uncalibrated { .. })
        ),
        "expected Uncalibrated error on built-in fallback, got: {err_missing:?}"
    );

    // 3. Explicit `--calibration-config` pointing to an uncalibrated file -> rejected fail-closed.
    let explicit_uncal = tmp.path().join("explicit-uncal.toml");
    save_calibration_to_path(&explicit_uncal, &uncal).expect("write explicit uncal");
    req.calibration_config = Some(explicit_uncal);
    let err_explicit = publish_run_with_git(&req, &git)
        .expect_err("explicit uncalibrated --calibration-config must fail");
    assert!(
        matches!(
            err_explicit,
            PublishError::Calibration(CalibrationConfigError::Uncalibrated { .. })
        ),
        "expected Uncalibrated error on explicit path, got: {err_explicit:?}"
    );
}

fn write_announced_spider_and_crawlee(repo_root: &Path) {
    crate::common::write_review_windows(
        repo_root,
        &standard_competitors(FakeGitInspector::default(), VERSION_COMMIT),
        VERSION_COMMIT,
        &["spider", "crawlee-js", "playwright"],
        "2026-11-01",
    );
}

fn setup_variant_arm_git() -> FakeGitInspector {
    let playwright_toml = r#"name = "playwright"
display_name = "Playwright"
ecosystem = "node"
tier = "core"
version = "1.52.0"
lockfile = "pnpm-lock.yaml"
license = "Apache-2.0"
homepage = "https://playwright.dev"
lifecycles = ["cold", "warm"]
"#;
    let playwright_lock = "packages:\n  'playwright-core@1.52.0':\n    version: 1.52.0\n";
    let playwright_licenses = r#"[[package]]
ecosystem = "npm"
name = "map-stream"
version = "0.1.0"
license = "MIT"
reason = "states no license; its LICENCE file is the MIT license"
"#;

    let pup_stagehand_toml = r#"name = "puppeteer-stagehand"
display_name = "Puppeteer / Stagehand"
ecosystem = "node"
tier = "core"
version = "25.17.0"
lockfile = "pnpm-lock.yaml"
license = "Apache-2.0"
homepage = "https://pptr.dev"
lifecycles = ["cold", "warm"]
"#;
    let pup_stagehand_lock = "packages:\n  'puppeteer-core@25.17.0':\n    version: 25.17.0\n  '@browserbasehq/stagehand@4.4.0':\n    version: 4.4.0\n";
    let pup_stagehand_licenses = r#"[[package]]
ecosystem = "npm"
name = "sax"
version = "1.6.1"
license = "BlueOak-1.0.0"
reason = "permissive license off the allowlist; side never ships"
"#;

    let collie_toml = r#"name = "collie"
display_name = "Goodfetch Collie"
ecosystem = "rust"
tier = "core"
version = "0.2.0"
lockfile = "stdlib"
license = "Apache-2.0"
lifecycles = ["cold", "warm"]
"#;

    FakeGitInspector::standard()
        .with_file(
            VERSION_COMMIT,
            "goodfetch-bench/competitors/collie/competitor.toml",
            collie_toml,
        )
        .with_competitor(
            VERSION_COMMIT,
            "playwright",
            playwright_toml,
            "pnpm-lock.yaml",
            playwright_lock,
        )
        .with_file(
            VERSION_COMMIT,
            "goodfetch-bench/competitors/playwright/adapter.mjs",
            "console.log('pw');\n",
        )
        .with_file(
            VERSION_COMMIT,
            "goodfetch-bench/competitors/playwright/licenses.toml",
            playwright_licenses,
        )
        .with_competitor(
            VERSION_COMMIT,
            "puppeteer-stagehand",
            pup_stagehand_toml,
            "pnpm-lock.yaml",
            pup_stagehand_lock,
        )
        .with_file(
            VERSION_COMMIT,
            "goodfetch-bench/competitors/puppeteer-stagehand/adapter.mjs",
            "console.log('pptr');\n",
        )
        .with_file(
            VERSION_COMMIT,
            "goodfetch-bench/competitors/puppeteer-stagehand/licenses.toml",
            pup_stagehand_licenses,
        )
}

fn write_variant_arm_run(run_dir: &Path, git: &FakeGitInspector) {
    let mut trials = Vec::new();
    for b in 0..12u32 {
        for (arm, ver, base_ms) in [
            ("collie", "0.2.0", 300.0),
            ("collie-guard-off", "0.2.0", 260.0),
            ("playwright-guard-off", "1.52.0", 520.0),
            ("puppeteer", "25.17.0", 610.0),
            ("stagehand", "4.4.0", 720.0),
        ] {
            let mut row = make_trial(
                VERSION_COMMIT,
                "collie",
                arm,
                ver,
                b,
                base_ms + f64::from(b),
                50,
                true,
            );
            row.key.settings_profile = Some("descriptive/matched".to_owned());
            trials.push(row);
        }
    }

    let mut host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
    host.soft
        .pinned_versions
        .insert("playwright".to_owned(), "1.52.0".to_owned());
    host.soft
        .pinned_versions
        .insert("puppeteer".to_owned(), "25.17.0".to_owned());
    host.soft
        .pinned_versions
        .insert("stagehand".to_owned(), "4.4.0".to_owned());

    let rate_card = ComputeRateCard::default_public();
    let views = build_views(&trials, &rate_card).expect("build views");
    let report = CompetitiveReport {
        schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
        commit: VERSION_COMMIT.to_owned(),
        campaign: "release-0.2.0".to_owned(),
        execution_class: ExecutionClass::StrictExclusive,
        publishable: true,
        host,
        axes: vec![(CompileAxis::Peak, GuaranteeAxis::Matched)],
        rate_card,
        views,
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

    write_campaign_with_selection(
        run_dir,
        &report,
        &trials,
        &git.selection(VERSION_COMMIT, &trials),
    );
}

#[test]
fn variant_arms_resolve_manifests_and_licenses_cleanly() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_root = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    let git = setup_variant_arm_git();
    write_review_windows(&repo_root, PUBLIC_WITHOUT_ANNOUNCEMENTS);
    write_variant_arm_run(&run_dir, &git);

    let mut req = PublishRequest::new(run_dir, repo_root);
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    let outcome =
        publish_run_with_git(&req, &git).expect("variant arms must publish without path errors");
    assert_eq!(outcome.summary.claims, []);
    assert_eq!(outcome.summary.standings, []);

    let configs: goodfetch_bench::publish::PublishedConfigurations = serde_json::from_str(
        &std::fs::read_to_string(outcome.result_dir.join("configurations.json"))
            .expect("read configurations.json"),
    )
    .expect("parse configurations.json");

    let find_arm = |name: &str| {
        configs
            .arms
            .iter()
            .find(|a| a.arm == name)
            .unwrap_or_else(|| panic!("missing arm `{name}` in configurations.json"))
    };

    let collie_off = find_arm("collie-guard-off");
    assert_eq!(
        collie_off.product,
        goodfetch_bench::publish::ArmProductKind::Collie
    );
    assert_eq!(collie_off.hold_status, HoldStatus::Published);
    assert_eq!(
        collie_off.manifest_path.as_deref(),
        Some("goodfetch-bench/competitors/collie/competitor.toml")
    );

    let pw_off = find_arm("playwright-guard-off");
    assert_eq!(
        pw_off.manifest_path.as_deref(),
        Some("goodfetch-bench/competitors/playwright/competitor.toml")
    );
    assert_eq!(
        pw_off.licenses_path.as_deref(),
        Some("goodfetch-bench/competitors/playwright/licenses.toml")
    );

    let pup = find_arm("puppeteer");
    assert_eq!(
        pup.manifest_path.as_deref(),
        Some("goodfetch-bench/competitors/puppeteer-stagehand/competitor.toml")
    );
    assert_eq!(
        pup.licenses_path.as_deref(),
        Some("goodfetch-bench/competitors/puppeteer-stagehand/licenses.toml")
    );

    let stagehand = find_arm("stagehand");
    assert_eq!(
        stagehand.manifest_path.as_deref(),
        Some("goodfetch-bench/competitors/puppeteer-stagehand/competitor.toml")
    );
    assert_eq!(
        stagehand.licenses_path.as_deref(),
        Some("goodfetch-bench/competitors/puppeteer-stagehand/licenses.toml")
    );
    assert_eq!(stagehand.version, "4.4.0");
}

#[test]
fn recomputes_views_and_standings_from_raw_trials_ignoring_tampered_report_summary() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_root = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    let git = setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (mut report, trials) = build_synthetic_run(
        &run_dir,
        VERSION_COMMIT,
        8,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    write_announced_spider_and_crawlee(&repo_root);

    let expected_views =
        build_views(&trials, &ComputeRateCard::default_public()).expect("expected views");
    let expected_standings = goodfetch_bench::stats::compare_campaign_claims(
        &trials,
        report.claims_manifest.as_ref().expect("claims_manifest"),
        &PairedStatsConfig::confirmatory("foxhound"),
    )
    .expect("expected standings");

    // Tamper heavily with pre-baked report.json views and standings.
    for view in &mut report.views {
        view.view1_raw.throughput_verified_per_sec = 999_999.0;
        view.view1_raw.verified_results = 9_999_999;
    }
    for standing in &mut report.standings {
        standing.verdict = StandingVerdict::Ahead;
        standing.effect_ratio_geomean = Some(50.0);
    }
    std::fs::write(
        run_dir.join("report.json"),
        serde_json::to_string_pretty(&report).expect("serialize tampered report"),
    )
    .expect("write tampered report.json");

    let mut req = PublishRequest::new(run_dir.clone(), repo_root);
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    let outcome = publish_run_with_git(&req, &git).expect("publish ignores tampered summaries");

    let published_views: Vec<_> = outcome
        .summary
        .cells
        .iter()
        .map(|c| c.views.clone().expect("published views"))
        .collect();
    assert_eq!(published_views, expected_views);

    let published_standings: Vec<_> = outcome
        .summary
        .standings
        .iter()
        .map(|s| s.standing.clone().expect("published standing"))
        .collect();
    assert_eq!(published_standings, expected_standings);
    let polite_standing = published_standings
        .iter()
        .find(|s| s.family == "polite" && s.candidate_arm == "foxhound")
        .expect("polite standing");
    assert_eq!(polite_standing.verdict, StandingVerdict::Behind);

    let report_md =
        std::fs::read_to_string(outcome.compare_dir.join("report.md")).expect("read report.md");
    assert!(!report_md.contains("999999"));

    // Emptying pre-baked views and standings in report.json still recomputes everything cleanly.
    report.views.clear();
    report.standings.clear();
    std::fs::write(
        run_dir.join("report.json"),
        serde_json::to_string_pretty(&report).expect("serialize empty-views report"),
    )
    .expect("write empty-views report.json");
    let recomputed_empty =
        publish_run_with_git(&req, &git).expect("publish recomputes when report views are empty");
    assert_eq!(recomputed_empty.summary.cells.len(), expected_views.len());
    assert_eq!(
        recomputed_empty.summary.standings.len(),
        expected_standings.len()
    );
}

#[test]
fn refuses_to_publish_on_dirty_git_working_tree() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_root = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    let run_git = git_at(&repo_root);

    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.name", "Test User"]);
    run_git(&["config", "user.email", "test@example.com"]);
    let _ = setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT);
    std::fs::create_dir_all(repo_root.join("goodfetch-bench/src")).expect("mkdir src");
    std::fs::write(repo_root.join("goodfetch-bench/src/compare.rs"), "// v1\n").expect("write");
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "initial release commit"]);
    run_git(&["tag", "v0.2.0"]);
    let head_sha = run_git(&["rev-parse", "HEAD"]);

    let run_dir = tmp.path().join("run");
    build_synthetic_run(
        &run_dir,
        &head_sha,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );

    // Dirty the working tree with an uncommitted edit.
    std::fs::write(
        repo_root.join("goodfetch-bench/src/compare.rs"),
        "// dirty uncommitted edit\n",
    )
    .expect("dirty file");

    let mut req = PublishRequest::new(run_dir, repo_root.clone());
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-22").expect("date"));
    let err = goodfetch_bench::publish::publish_run(&req)
        .expect_err("dirty git working tree must be rejected fail-closed");
    assert!(
        matches!(err, PublishError::DirtyWorkingTree { ref dirty_files } if dirty_files.iter().any(|p| p.contains("compare.rs"))),
        "expected DirtyWorkingTree naming compare.rs, got: {err:?}"
    );
    assert!(
        !repo_root.join("bench/results").exists(),
        "dirty-tree refusal must write nothing to bench/results"
    );
}

#[test]
fn publishes_redo_counts_and_typed_invalidation_reasons() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_root = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    let git = setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (mut report, mut merged) = build_synthetic_run(
        &run_dir,
        VERSION_COMMIT,
        5,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );

    for (block, fh_ms, sp_ms, ts, seed, reason) in [
        (
            1,
            405.0,
            905.0,
            "2026-12-10T18:10:00Z",
            5001,
            RedoInvalidationReason::HostInvalidated,
        ),
        (
            2,
            408.0,
            908.0,
            "2026-12-10T18:15:00Z",
            5002,
            RedoInvalidationReason::NetworkShaperInvalidated,
        ),
        (
            1,
            402.0,
            902.0,
            "2026-12-10T18:20:00Z",
            5003,
            RedoInvalidationReason::InfrastructureFault,
        ),
    ] {
        let mut fox_peak = make_trial(
            VERSION_COMMIT,
            "raw",
            "foxhound",
            "0.2.0",
            block,
            fh_ms,
            1000,
            true,
        );
        fox_peak.key.allocator = Some("mimalloc".to_owned());
        let mut spi_je = make_trial(
            VERSION_COMMIT,
            "raw",
            "spider",
            "2.53.9",
            block,
            sp_ms,
            1000,
            true,
        );
        spi_je.key.allocator = Some("jemalloc".to_owned());
        spi_je.key.attempt_id = format!("{}-je", spi_je.key.attempt_id);
        if let Some(p) = spi_je.provenance.as_mut() {
            p.binary_sha256 = Some("sha256:spider-raw-peak-jemalloc".to_owned());
        }
        let mut spi_mi = make_trial(
            VERSION_COMMIT,
            "raw",
            "spider",
            "2.53.9",
            block,
            sp_ms + 20.0,
            1000,
            true,
        );
        spi_mi.key.allocator = Some("mimalloc".to_owned());
        spi_mi.key.attempt_id = format!("{}-mi", spi_mi.key.attempt_id);
        if let Some(p) = spi_mi.provenance.as_mut() {
            p.binary_sha256 = Some("sha256:spider-raw-peak-mimalloc".to_owned());
        }
        let mut batch = vec![fox_peak, spi_je, spi_mi];
        for row in &mut batch {
            row.key.run_id = format!("rerun-{seed}");
            crate::common::capture_fixture_workload(row);
        }
        merged = apply_interleaved_redo(&merged, &batch, ts, seed, Some(reason))
            .expect("apply interleaved redo");
    }

    report.total_trial_records = merged.len();
    write_campaign(&run_dir, &report, &merged);

    let mut req = PublishRequest::new(run_dir, repo_root);
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    let outcome = publish_run_with_git(&req, &git).expect("publish with interleaved --redo");

    let redo = &outcome.summary.redo_disclosure;
    assert_eq!(redo.total_redo_blocks, 3);
    assert_eq!(redo.total_redo_trials, 9);
    assert_eq!(redo.archived_trials, 9);
    assert_eq!(redo.max_redo_generation, 2);
    for reason in [
        RedoInvalidationReason::HostInvalidated,
        RedoInvalidationReason::NetworkShaperInvalidated,
        RedoInvalidationReason::InfrastructureFault,
    ] {
        assert_eq!(redo.reasons.get(&reason), Some(&1));
    }

    let compare_json: PublishedCompareReport = serde_json::from_str(
        &std::fs::read_to_string(outcome.compare_dir.join("report.json"))
            .expect("read compare report.json"),
    )
    .expect("parse compare report.json");
    assert_eq!(compare_json.redo_disclosure, *redo);

    let report_md =
        std::fs::read_to_string(outcome.compare_dir.join("report.md")).expect("read report.md");
    assert!(report_md.contains("Interleaved --redo"));
    assert!(report_md.contains("host_invalidated"));
    assert!(report_md.contains("network_shaper_invalidated"));
    assert!(report_md.contains("infrastructure_fault"));
}

#[test]
fn routes_failed_same_work_trials_into_ordinal_worst_rank_and_wilson_completion_views() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_root = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    let git = setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT);
    let (_, mut trials) = build_synthetic_run(
        &run_dir,
        VERSION_COMMIT,
        6,
        sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive),
        true,
    );
    write_announced_spider_and_crawlee(&repo_root);

    // Inject same_work_ok == false without invalidating the host/oracle:
    // - raw/foxhound Peak fails 2/12 (<= 20%, 10/12 = 83.3% -> Lachin ordinal worst-rank);
    // - polite/foxhound fails 4/12 (> 20% -> Unreliable) and polite/crawlee-js fails 2/12.
    for trial in &mut trials {
        if (trial.family == "raw"
            && trial.key.arm == "foxhound"
            && trial.key.compile_axis == CompileAxis::Peak
            && trial.key.block < 2)
            || (trial.family == "polite" && trial.key.arm == "foxhound" && trial.key.block < 4)
            || (trial.family == "polite" && trial.key.arm == "crawlee-js" && trial.key.block >= 10)
        {
            trial.same_work_ok = false;
        }
    }
    std::fs::write(
        run_dir.join("trials.ndjson"),
        serialize_ndjson(&trials).expect("serialize trials with !same_work_ok"),
    )
    .expect("write trials.ndjson");

    let mut req = PublishRequest::new(run_dir, repo_root);
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    let outcome = publish_run_with_git(&req, &git)
        .expect("!same_work_ok trials must flow into ordinal worst-rank and Wilson views");

    let raw_fh = outcome
        .summary
        .cells
        .iter()
        .find(|c| c.family == "raw" && c.arm == "foxhound" && c.compile_axis == CompileAxis::Peak)
        .expect("raw foxhound peak cell");
    let raw_fh_views = raw_fh.views.as_ref().expect("published raw foxhound views");
    assert_eq!(raw_fh_views.blocks_total, 12);
    assert_eq!(raw_fh_views.blocks_completed, 10);
    assert!((raw_fh_views.completion_rate - (10.0 / 12.0)).abs() < 1e-12);
    assert_eq!(raw_fh.completion_ci95, wilson_ci95(10, 12));

    let raw_row = outcome
        .summary
        .standings
        .iter()
        .find(|s| {
            s.family == "raw"
                && s.candidate_arm == "foxhound"
                && s.rival_arm == "spider"
                && s.compile_axis == CompileAxis::Peak
                && s.rival_allocator.as_deref() == Some("jemalloc")
        })
        .expect("raw foxhound vs spider[jemalloc] standing");
    assert_eq!(raw_row.ordinal_worst_rank_applied, Some(true));
    let raw_st = raw_row.standing.as_ref().expect("published raw standing");
    assert_eq!(raw_st.candidate_blocks_ok, 10);
    assert_eq!(raw_st.rival_blocks_ok, 12);
    assert_eq!(raw_st.candidate_completion_ci95, wilson_ci95(10, 12));
    assert_eq!(raw_st.rival_completion_ci95, wilson_ci95(12, 12));
    assert!(raw_st.wilcoxon_p_value.is_some_and(|p| p > 0.0 && p <= 1.0));
    assert!(raw_st.effect_ratio_geomean.is_some_and(|r| r > 1.0));

    let polite_row = outcome
        .summary
        .standings
        .iter()
        .find(|s| {
            s.family == "polite" && s.candidate_arm == "foxhound" && s.rival_arm == "crawlee-js"
        })
        .expect("polite foxhound vs crawlee-js standing");
    assert_eq!(polite_row.ordinal_worst_rank_applied, Some(false));
    let polite_st = polite_row.standing.as_ref().expect("polite standing");
    assert_eq!(polite_st.verdict, StandingVerdict::Unreliable);
    assert_eq!(polite_st.candidate_completion_ci95, wilson_ci95(8, 12));
    assert_eq!(polite_st.rival_completion_ci95, wilson_ci95(10, 12));

    let report_md =
        std::fs::read_to_string(outcome.compare_dir.join("report.md")).expect("read report.md");
    assert!(report_md.contains("Wilson 95% CI"));
    assert!(
        report_md
            .lines()
            .any(|line| line.contains("| raw |") && line.contains("ordinal worst-rank"))
    );
    assert!(
        !report_md
            .lines()
            .any(|line| line.contains("| polite |") && line.contains("ordinal worst-rank"))
    );
    let polite = outcome
        .summary
        .claims
        .iter()
        .find(|c| c.family == "polite")
        .unwrap();
    let status = &serde_json::to_value(polite).unwrap()["inference"];
    assert_eq!(status["status"], "unreliable");
    assert_eq!(status["reason"], polite_st.reason);
    assert!(report_md.contains("83.3%"));
    assert!(report_md.contains("unreliable"));
}

fn write_dedicated_puppeteer_stagehand_run(
    run_dir: &Path,
    commit: &str,
    programs: &FakeGitInspector,
) {
    let mut trials = Vec::new();
    for b in 0..12u32 {
        for (arm, ver, base_ms) in [
            ("collie", "0.2.0", 280.0),
            ("puppeteer", "25.17.0", 610.0),
            ("stagehand", "4.4.0", 720.0),
        ] {
            trials.push(make_trial(
                commit,
                "browser",
                arm,
                ver,
                b,
                base_ms + f64::from(b),
                50,
                true,
            ));
        }
    }
    let mut host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
    host.soft
        .pinned_versions
        .insert("puppeteer".to_owned(), "25.17.0".to_owned());
    host.soft
        .pinned_versions
        .insert("stagehand".to_owned(), "4.4.0".to_owned());
    crate::common::plan_fixture_workloads(&mut trials, &mut ClaimsManifest::default());
    let rate_card = ComputeRateCard::default_public();
    let views = build_views(&trials, &rate_card).expect("build views");
    let standings = compare_campaign_arms(
        &trials,
        &["collie"],
        &PairedStatsConfig::confirmatory("collie"),
    );
    let manifest = manifest_from_fixture_standings(&standings, &trials);
    let report = CompetitiveReport {
        schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
        commit: commit.to_owned(),
        campaign: "release-0.2.0".to_owned(),
        execution_class: ExecutionClass::StrictExclusive,
        publishable: true,
        host,
        axes: vec![(CompileAxis::Peak, GuaranteeAxis::Matched)],
        rate_card,
        views,
        standings,
        claims_manifest: Some(manifest),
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
    // Both Git inspectors see the same program bytes under different commit IDs.
    let selection = programs.selection(VERSION_COMMIT, &trials);
    write_campaign_with_selection(run_dir, &report, &trials, &selection);
}

fn dedicated_puppeteer_stagehand_files() -> Vec<(&'static str, &'static str)> {
    let collie_toml = include_str!("../../competitors/collie/competitor.toml");
    let puppeteer_toml = include_str!("../../competitors/puppeteer/competitor.toml");
    let stagehand_toml = include_str!("../../competitors/stagehand/competitor.toml");
    let shared_lock = "packages:\n  'puppeteer-core@25.17.0':\n    version: 25.17.0\n  '@browserbasehq/stagehand@4.4.0':\n    version: 4.4.0\n";
    let licenses_toml = r#"[[package]]
ecosystem = "npm"
name = "sax"
version = "1.6.1"
license = "BlueOak-1.0.0"
reason = "permissive license off the allowlist; side never ships"
"#;
    vec![
        (
            "goodfetch-bench/competitors/collie/competitor.toml",
            collie_toml,
        ),
        (
            "goodfetch-bench/competitors/puppeteer/competitor.toml",
            puppeteer_toml,
        ),
        (
            "goodfetch-bench/competitors/puppeteer/licenses.toml",
            licenses_toml,
        ),
        (
            "goodfetch-bench/competitors/stagehand/competitor.toml",
            stagehand_toml,
        ),
        (
            "goodfetch-bench/competitors/stagehand/licenses.toml",
            licenses_toml,
        ),
        (
            "goodfetch-bench/competitors/puppeteer-stagehand/pnpm-lock.yaml",
            shared_lock,
        ),
    ]
}

#[test]
fn publishes_dedicated_puppeteer_and_stagehand_manifests_with_relative_parent_lockfile() {
    let files = dedicated_puppeteer_stagehand_files();

    // 1. FakeGitInspector: normalized key lookup succeeds for both puppeteer and stagehand.
    let tmp_fake = tempfile::tempdir().expect("tempdir fake");
    let fake_repo = tmp_fake.path().join("repo");
    let fake_run = tmp_fake.path().join("run");
    std::fs::create_dir_all(&fake_repo).expect("mkdir fake repo");
    write_review_windows(&fake_repo, PUBLIC_WITHOUT_ANNOUNCEMENTS);
    let mut fake_git = FakeGitInspector::standard();
    for &(rel, contents) in &files {
        fake_git = fake_git.with_file(VERSION_COMMIT, rel, contents);
    }
    write_dedicated_puppeteer_stagehand_run(&fake_run, VERSION_COMMIT, &fake_git);
    let mut fake_req = PublishRequest::new(fake_run, fake_repo);
    fake_req.version = Some("0.2.0".to_owned());
    fake_req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    let fake_outcome = publish_run_with_git(&fake_req, &fake_git)
        .expect("FakeGitInspector must resolve ../puppeteer-stagehand/pnpm-lock.yaml");
    assert!(
        fake_outcome
            .summary
            .standings
            .iter()
            .any(|s| s.rival_arm == "puppeteer")
    );
    assert!(
        fake_outcome
            .summary
            .standings
            .iter()
            .any(|s| s.rival_arm == "stagehand")
    );

    // 2. Real git (`SystemGitInspector`): `git show <commit>:<rel>` rejects unnormalized `..`,
    // so publishing against a real git repo proves lexical normalization works end-to-end.
    let tmp_real = tempfile::tempdir().expect("tempdir real");
    let real_repo = tmp_real.path().join("repo");
    let real_run = tmp_real.path().join("run");
    std::fs::create_dir_all(&real_repo).expect("mkdir real repo");
    write_review_windows(&real_repo, PUBLIC_WITHOUT_ANNOUNCEMENTS);

    let run_git = git_at(&real_repo);

    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.name", "Goodfetch Bench Test"]);
    run_git(&["config", "user.email", "bench-test@example.com"]);
    for &(rel, contents) in &files {
        let path = real_repo.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, contents).expect("write file");
    }
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "initial competitor manifests"]);
    let commit = run_git(&["rev-parse", "HEAD"]);
    run_git(&["tag", "v0.2.0"]);

    write_dedicated_puppeteer_stagehand_run(&real_run, &commit, &fake_git);
    let mut real_req = PublishRequest::new(real_run, real_repo);
    real_req.version = Some("0.2.0".to_owned());
    real_req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    let real_outcome = publish_run_with_git(&real_req, &SystemGitInspector)
        .expect("SystemGitInspector must resolve ../puppeteer-stagehand/pnpm-lock.yaml");
    assert!(
        real_outcome
            .summary
            .standings
            .iter()
            .any(|s| s.rival_arm == "puppeteer")
    );
    assert!(
        real_outcome
            .summary
            .standings
            .iter()
            .any(|s| s.rival_arm == "stagehand")
    );
}

mod review_deferral_and_dual_editions {
    use super::*;
    use goodfetch_bench::publish::{
        DependentConclusionStatus, ReviewWindowEntry, ReviewWindowsRegistry,
    };
    use goodfetch_bench::stats::PrimaryMetric;

    struct TwoScopeFixture {
        tmp: tempfile::TempDir,
        repo_root: std::path::PathBuf,
        git: FakeGitInspector,
        spider_digest_v1: String,
        spider_digest_fixed: String,
        crawlee_digest: String,
        pw_digest: String,
    }

    impl TwoScopeFixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().expect("tempdir");
            let repo_root = tmp.path().join("repo");
            std::fs::create_dir_all(&repo_root).expect("mkdir repo");

            let pw_manifest = playwright_manifest("1.64.1");
            let pw_lock = "'playwright@1.64.1':\n  version: 1.64.1\n";
            let git =
                setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT)
                    .with_competitor(
                        VERSION_COMMIT,
                        "playwright",
                        &pw_manifest,
                        "pnpm-lock.yaml",
                        pw_lock,
                    )
                    .with_file(
                        VERSION_COMMIT,
                        "goodfetch-bench/competitors/playwright/adapter.mjs",
                        "console.log('pw');\n",
                    )
                    .with_competitor(
                        HARNESS_FIX_COMMIT,
                        "spider",
                        &spider_manifest("2.53.9"),
                        "Cargo.lock",
                        "[[package]]\nname = \"spider\"\nversion = \"2.53.9\"\n",
                    )
                    .with_file(
                        HARNESS_FIX_COMMIT,
                        "goodfetch-bench/competitors/spider/adapter.rs",
                        "fn main() { /* corrected */ }\n",
                    )
                    .with_competitor(
                        HARNESS_FIX_COMMIT,
                        "crawlee-js",
                        &crawlee_manifest("3.18.2"),
                        "pnpm-lock.yaml",
                        "'@crawlee/cheerio@3.18.2':\n  version: 3.18.2\n",
                    )
                    .with_file(
                        HARNESS_FIX_COMMIT,
                        "goodfetch-bench/competitors/crawlee-js/adapter.mjs",
                        "console.log('ok');\n",
                    )
                    .with_competitor(
                        HARNESS_FIX_COMMIT,
                        "playwright",
                        &pw_manifest,
                        "pnpm-lock.yaml",
                        pw_lock,
                    )
                    .with_file(
                        HARNESS_FIX_COMMIT,
                        "goodfetch-bench/competitors/playwright/adapter.mjs",
                        "console.log('pw');\n",
                    );

            let original = git.program_digests(VERSION_COMMIT);
            let corrected = git.program_digests(HARNESS_FIX_COMMIT);

            Self {
                tmp,
                repo_root,
                git,
                spider_digest_v1: original["spider"].clone(),
                spider_digest_fixed: corrected["spider"].clone(),
                crawlee_digest: original["crawlee-js"].clone(),
                pw_digest: original["playwright"].clone(),
            }
        }

        fn write_two_scope_run(&self, name: &str, commit: &str) -> std::path::PathBuf {
            let run_dir = self.tmp.path().join(name);
            std::fs::create_dir_all(&run_dir).expect("mkdir run");
            let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);

            let mut trials = Vec::new();
            let mut planned_blocks = Vec::new();
            for b in 0..12u32 {
                let jitter = f64::from(b % 3) * 0.4;
                let mut fox_base = make_trial(
                    commit,
                    "raw",
                    "foxhound",
                    "0.2.0",
                    b,
                    115.0 + jitter,
                    100,
                    true,
                );
                fox_base.key.compile_axis = CompileAxis::Base;
                fox_base.key.allocator = Some("mimalloc".to_owned());
                fox_base.key.attempt_id = format!("{}-base", fox_base.key.attempt_id);
                fox_base.provenance = Some(crate::common::valid_trial_provenance(
                    "foxhound",
                    CompileAxis::Base,
                ));
                let mut spi_sys = make_trial(
                    commit,
                    "raw",
                    "spider",
                    "2.53.9",
                    b,
                    145.0 + jitter,
                    100,
                    true,
                );
                spi_sys.key.compile_axis = CompileAxis::Base;
                spi_sys.key.allocator = Some("system".to_owned());
                spi_sys.key.attempt_id = format!("{}-sys", spi_sys.key.attempt_id);
                spi_sys.provenance = Some(crate::common::valid_trial_provenance(
                    "spider",
                    CompileAxis::Base,
                ));
                if let Some(p) = spi_sys.provenance.as_mut() {
                    p.binary_sha256 = Some("sha256:spider-twoscope-base-system".to_owned());
                }
                planned_blocks.push(fox_base.planned_block_join_key());
                trials.extend([fox_base, spi_sys]);

                let mut fox = make_trial(
                    commit,
                    "raw",
                    "foxhound",
                    "0.2.0",
                    b,
                    100.0 + jitter,
                    100,
                    true,
                );
                fox.key.allocator = Some("mimalloc".to_owned());
                let mut spi_je = make_trial(
                    commit,
                    "raw",
                    "spider",
                    "2.53.9",
                    b,
                    130.0 + jitter,
                    100,
                    true,
                );
                spi_je.key.allocator = Some("jemalloc".to_owned());
                spi_je.key.attempt_id = format!("{}-je", spi_je.key.attempt_id);
                if let Some(p) = spi_je.provenance.as_mut() {
                    p.binary_sha256 = Some("sha256:spider-twoscope-peak-jemalloc".to_owned());
                }
                let mut spi_mi = make_trial(
                    commit,
                    "raw",
                    "spider",
                    "2.53.9",
                    b,
                    140.0 + jitter,
                    100,
                    true,
                );
                spi_mi.key.allocator = Some("mimalloc".to_owned());
                spi_mi.key.attempt_id = format!("{}-mi", spi_mi.key.attempt_id);
                if let Some(p) = spi_mi.provenance.as_mut() {
                    p.binary_sha256 = Some("sha256:spider-twoscope-peak-mimalloc".to_owned());
                }
                let crw = make_trial(
                    commit,
                    "raw",
                    "crawlee-js",
                    "3.18.2",
                    b,
                    180.0 + jitter,
                    100,
                    true,
                );
                planned_blocks.push(fox.planned_block_join_key());
                trials.extend([fox, spi_je, spi_mi, crw]);

                let col = make_trial(
                    commit,
                    "browser",
                    "collie",
                    "0.2.0",
                    b,
                    210.0 + jitter,
                    100,
                    true,
                );
                let pw = make_trial(
                    commit,
                    "browser",
                    "playwright",
                    "1.64.1",
                    b,
                    280.0 + jitter,
                    100,
                    true,
                );
                planned_blocks.push(col.planned_block_join_key());
                trials.extend([col, pw]);
            }

            let mk_claim = |id: &str,
                            cand: &str,
                            rival: &str,
                            fam: &str,
                            axis: CompileAxis,
                            c_alloc: Option<&str>,
                            r_alloc: Option<&str>| PreRegisteredClaim {
                id: Some(id.to_owned()),
                candidate_arm: cand.to_owned(),
                rival_arm: rival.to_owned(),
                family: fam.to_owned(),
                compile_axis: axis,
                guarantee_axis: GuaranteeAxis::Matched,
                concurrency: 16,
                primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                workload_size: None,
                workload_digest: Some(format!("workload-{fam}")),
                lifecycle: Some(LifecycleKind::Warm),
                host_hard_hash: Some(
                    sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive).host_hard_hash,
                ),
                settings_profile: None,
                candidate_allocator: c_alloc.map(str::to_owned),
                rival_allocator: r_alloc.map(str::to_owned),
                candidate_build: None,
                rival_build: None,
            };
            let manifest = ClaimsManifest {
                claims: vec![
                    mk_claim(
                        "raw-foxhound-vs-spider-base",
                        "foxhound",
                        "spider",
                        "raw",
                        CompileAxis::Base,
                        Some("mimalloc"),
                        Some("system"),
                    ),
                    mk_claim(
                        "raw-foxhound-vs-spider-je",
                        "foxhound",
                        "spider",
                        "raw",
                        CompileAxis::Peak,
                        Some("mimalloc"),
                        Some("jemalloc"),
                    ),
                    mk_claim(
                        "raw-foxhound-vs-spider-mi",
                        "foxhound",
                        "spider",
                        "raw",
                        CompileAxis::Peak,
                        Some("mimalloc"),
                        Some("mimalloc"),
                    ),
                    mk_claim(
                        "raw-foxhound-vs-crawlee",
                        "foxhound",
                        "crawlee-js",
                        "raw",
                        CompileAxis::Peak,
                        Some("mimalloc"),
                        None,
                    ),
                    mk_claim(
                        "browser-collie-vs-playwright",
                        "collie",
                        "playwright",
                        "browser",
                        CompileAxis::Peak,
                        None,
                        None,
                    ),
                ],
                planned_blocks,
            };

            write_run_bundle(&self.git, &run_dir, commit, host, &trials, &manifest);
            run_dir
        }

        fn write_review_state(&self, spider_digest: &str, spider_announced: &str, corrected: bool) {
            let inherited = if corrected {
                "inherited_window_start = \"2026-12-16\"\n"
            } else {
                ""
            };
            write_review_windows(
                &self.repo_root,
                &format!(
                    r#"repository_public_date = "2026-12-01"
[[competitor]]
name = "spider"
config_digest = "{spider_digest}"
announced_date = "{spider_announced}"
maintainer_corrected = {corrected}
{inherited}
[[competitor]]
name = "crawlee-js"
config_digest = "{}"
announced_date = "2026-12-01"
maintainer_corrected = false

[[competitor]]
name = "playwright"
config_digest = "{}"
announced_date = "2026-12-01"
maintainer_corrected = false
"#,
                    self.crawlee_digest, self.pw_digest
                ),
            );
        }
    }

    fn write_run_bundle(
        git: &FakeGitInspector,
        run_dir: &Path,
        commit: &str,
        host: HostIdentity,
        trials: &[Layer3TrialRecord],
        manifest: &ClaimsManifest,
    ) {
        let mut trials = trials.to_vec();
        let mut manifest = manifest.clone();
        crate::common::plan_fixture_workloads(&mut trials, &mut manifest);
        // Level 4 requires actual histogram observations in every block.
        let mut histogram =
            goodfetch_bench::open_loop::histogram::HdrHistogram::new(1, 10_000_000, 2).unwrap();
        histogram.record_n(2_000_000, 60);
        let sample = histogram.to_snapshot();
        for row in &mut trials {
            row.latency_histogram = Some(sample.clone());
        }
        let rate_card = ComputeRateCard::default_public();
        let views = build_views(&trials, &rate_card).expect("views");
        let report = CompetitiveReport {
            schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
            campaign: trials
                .first()
                .expect("nonempty fixture")
                .key
                .campaign
                .clone(),
            commit: commit.to_owned(),
            execution_class: ExecutionClass::StrictExclusive,
            publishable: true,
            host,
            axes: vec![(CompileAxis::Peak, GuaranteeAxis::Matched)],
            rate_card,
            views,
            standings: Vec::new(),
            claims_manifest: (!manifest.claims.is_empty()).then(|| manifest.clone()),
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
        write_campaign_with_selection(run_dir, &report, &trials, &git.selection(commit, &trials));
    }

    #[test]
    fn maintainer_correction_inherits_remaining_initial_review_wait() {
        let reg = ReviewWindowsRegistry {
            repository_public_date: Some(IsoDate::parse("2026-12-01").expect("date")),
            competitors: vec![ReviewWindowEntry {
                name: "spider".to_owned(),
                config_digest: "sha256:spider-v1".to_owned(),
                announced_date: Some(IsoDate::parse("2026-12-05").expect("date")),
                announcement_url: None,
                maintainer_corrected: true,
                inherited_window_start: None,
            }],
        };

        assert_eq!(
            reg.evaluate(
                "spider",
                "sha256:spider-v1",
                IsoDate::parse("2026-12-10").expect("date")
            ),
            HoldStatus::HeldUntil {
                until: IsoDate::parse("2026-12-15").expect("date"),
            }
        );
        assert_eq!(
            reg.evaluate(
                "spider",
                "sha256:spider-v1",
                IsoDate::parse("2026-12-15").expect("date")
            ),
            HoldStatus::Published
        );
    }

    #[test]
    fn maintainer_correction_inherits_remaining_later_review_wait() {
        let reg = ReviewWindowsRegistry {
            repository_public_date: Some(IsoDate::parse("2026-12-01").expect("date")),
            competitors: vec![ReviewWindowEntry {
                name: "crawlee-js".to_owned(),
                config_digest: "sha256:crawlee-v2-fixed".to_owned(),
                announced_date: Some(IsoDate::parse("2026-12-25").expect("date")),
                announcement_url: None,
                maintainer_corrected: true,
                inherited_window_start: Some(IsoDate::parse("2026-12-20").expect("date")),
            }],
        };

        assert_eq!(
            reg.evaluate(
                "crawlee-js",
                "sha256:crawlee-v2-fixed",
                IsoDate::parse("2026-12-28").expect("date"),
            ),
            HoldStatus::HeldUntil {
                until: IsoDate::parse("2027-01-03").expect("date"),
            }
        );
        assert_eq!(
            reg.evaluate(
                "crawlee-js",
                "sha256:crawlee-v2-fixed",
                IsoDate::parse("2027-01-03").expect("date"),
            ),
            HoldStatus::Published
        );
    }

    #[test]
    fn held_rival_defers_dependent_conclusions_while_publishing_unaffected_scope() {
        let fx = TwoScopeFixture::new();
        fx.write_review_state(&fx.spider_digest_v1, "2026-12-18", false);
        let run_dir = fx.write_two_scope_run("run-held", VERSION_COMMIT);

        let mut req = PublishRequest::new(run_dir, fx.repo_root.clone());
        req.version = Some("0.2.0".to_owned());
        req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        let ed1 = publish_run_with_git(&req, &fx.git).expect("publish edition 1 with held spider");

        assert_eq!(ed1.summary.holm_family_size, 5);
        let spider_cell = ed1
            .summary
            .cells
            .iter()
            .find(|c| c.arm == "spider")
            .expect("spider");
        assert!(spider_cell.hold_status.is_held() && spider_cell.views.is_none());

        let raw_best = ed1
            .summary
            .best_rival_conclusions
            .iter()
            .find(|c| c.family == "raw")
            .expect("raw best");
        assert!(matches!(
            &raw_best.status,
            DependentConclusionStatus::Deferred { held_arms, .. } if held_arms == &vec!["spider".to_owned()]
        ));
        assert!(raw_best.best_rival_arm.is_none());

        let raw_frontier = ed1
            .summary
            .pareto_frontier_conclusions
            .iter()
            .find(|c| c.family == "raw")
            .expect("raw frontier");
        assert!(matches!(
            &raw_frontier.status,
            DependentConclusionStatus::Deferred { held_arms, .. } if held_arms == &vec!["spider".to_owned()]
        ));

        let browser_best = ed1
            .summary
            .best_rival_conclusions
            .iter()
            .find(|c| c.family == "browser")
            .expect("browser best");
        assert_eq!(browser_best.status, DependentConclusionStatus::Published);
        assert_eq!(
            browser_best.best_rival_arm.as_deref(),
            Some("playwright[v8]")
        );

        let browser_frontier = ed1
            .summary
            .pareto_frontier_conclusions
            .iter()
            .find(|c| c.family == "browser")
            .expect("browser frontier");
        assert_eq!(
            browser_frontier.status,
            DependentConclusionStatus::Published
        );
        assert!(
            !browser_frontier.frontier_arms.is_empty(),
            "expected non-empty browser frontier"
        );
    }

    #[test]
    fn post_disclosure_same_commit_recomputation_keeps_holm_invariant_and_retains_both_dated_editions()
     {
        let fx = TwoScopeFixture::new();
        fx.write_review_state(&fx.spider_digest_v1, "2026-12-16", false);
        let run_dir = fx.write_two_scope_run("run-same-commit", VERSION_COMMIT);

        let mut req1 = PublishRequest::new(run_dir.clone(), fx.repo_root.clone());
        req1.version = Some("0.2.0".to_owned());
        req1.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        let ed1 = publish_run_with_git(&req1, &fx.git).expect("publish edition 1");
        let ed1_crawlee_adj_p = ed1
            .summary
            .standings
            .iter()
            .find(|s| s.rival_arm == "crawlee-js")
            .and_then(|s| s.standing.as_ref())
            .and_then(|st| st.adjusted_p_value)
            .expect("ed1 crawlee adj_p");

        // Publish the same commit when Spider's review window closes.
        let mut req2 = PublishRequest::new(run_dir, fx.repo_root.clone());
        req2.version = Some("0.2.0".to_owned());
        req2.publish_date = Some(IsoDate::parse("2026-12-30").expect("date"));
        let ed2 = publish_run_with_git(&req2, &fx.git).expect("publish post-disclosure edition");

        assert_ne!(
            ed1.result_dir, ed2.result_dir,
            "same-commit post-disclosure recomputation on a later date must retain Edition 1 untouched"
        );
        let ed2_crawlee_adj_p = ed2
            .summary
            .standings
            .iter()
            .find(|s| s.rival_arm == "crawlee-js")
            .and_then(|s| s.standing.as_ref())
            .and_then(|st| st.adjusted_p_value)
            .expect("ed2 crawlee adj_p");
        assert!((ed1_crawlee_adj_p - ed2_crawlee_adj_p).abs() < 1e-12);

        let ed2_raw_best = ed2
            .summary
            .best_rival_conclusions
            .iter()
            .find(|c| c.family == "raw" && c.compile_axis == CompileAxis::Peak)
            .expect("raw peak best");
        assert_eq!(ed2_raw_best.status, DependentConclusionStatus::Published);
        assert_eq!(
            ed2_raw_best.best_rival_arm.as_deref(),
            Some("spider[jemalloc]")
        );

        let ed1_disk: PublishedSummary = serde_json::from_str(
            &std::fs::read_to_string(ed1.result_dir.join("summary.json")).expect("ed1 disk"),
        )
        .expect("parse ed1");
        assert_eq!(ed1_disk.published_date.to_string(), "2026-12-20");
        assert!(
            ed1_disk
                .cells
                .iter()
                .find(|c| c.arm == "spider")
                .expect("spider")
                .hold_status
                .is_held()
        );
    }

    #[test]
    fn harness_correction_after_initial_publish_retains_both_dated_editions_and_links_prior_folder()
    {
        let fx = TwoScopeFixture::new();
        fx.write_review_state(&fx.spider_digest_v1, "2026-12-16", false);
        let run1_dir = fx.write_two_scope_run("run1", VERSION_COMMIT);
        let mut req1 = PublishRequest::new(run1_dir, fx.repo_root.clone());
        req1.version = Some("0.2.0".to_owned());
        req1.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        let ed1 = publish_run_with_git(&req1, &fx.git).expect("publish edition 1");

        fx.write_review_state(&fx.spider_digest_fixed, "2026-12-22", true);
        let run2_dir = fx.write_two_scope_run("run2", HARNESS_FIX_COMMIT);
        let mut req2 = PublishRequest::new(run2_dir, fx.repo_root.clone());
        req2.version = Some("0.2.0".to_owned());
        req2.publish_date = Some(IsoDate::parse("2026-12-30").expect("date"));
        req2.correction_link = Some("https://github.com/goodfetch/goodfetch/pull/9998".to_owned());
        let ed2 = publish_run_with_git(&req2, &fx.git).expect("publish correction edition");

        assert_ne!(ed1.result_dir, ed2.result_dir);
        assert_eq!(
            ed2.summary
                .harness_correction
                .as_ref()
                .and_then(|c| c.prior_edition_folder.as_deref()),
            Some("0.2.0")
        );
        let doc = std::fs::read_to_string(fx.repo_root.join(BENCHMARKS_DOC_REL_PATH))
            .expect("read benchmarks.md");
        assert!(doc.contains("2026-12-20") && doc.contains("2026-12-30"));
        assert!(doc.contains("bench/results/0.2.0/compare/report.md"));
        assert!(doc.contains(&ed2.summary.compare_report_path));
    }

    fn build_two_size_trials_and_manifest(
        host: &HostIdentity,
    ) -> (Vec<Layer3TrialRecord>, ClaimsManifest) {
        let mut trials = Vec::new();
        let mut planned_blocks = Vec::new();
        let mk_row = |arm: &str,
                      ver: &str,
                      axis: CompileAxis,
                      alloc: Option<&str>,
                      sz: u64,
                      profile: &str,
                      b: u32,
                      ms: f64,
                      pss: u64| {
            let mut builder = TrialBuilder::new("raw", arm, arm, b)
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version(ver)
                .host_id(&host.host_hard_hash)
                .compile_axis(axis)
                .workload_size(sz)
                .verified(sz)
                .settings_profile(profile)
                .window_and_wall_ms(ms, ms)
                .sum_pss_bytes(pss * 1024 * 1024);
            if let Some(a) = alloc {
                builder = builder.allocator(a);
            }
            let mut rec = builder.build();
            if let Some(a) = alloc {
                rec.key.attempt_id = format!("{}-{}-{a}", rec.key.attempt_id, axis.label());
                if arm == "spider"
                    && let Some(p) = rec.provenance.as_mut()
                {
                    p.binary_sha256 = Some(format!("sha256:spider-{}-{a}-{sz}", axis.label()));
                }
            }
            rec
        };
        for b in 0..12u32 {
            let jitter = f64::from(b % 3) * 0.4;
            let small_fox_base = mk_row(
                "foxhound",
                "0.2.0",
                CompileAxis::Base,
                Some("mimalloc"),
                100,
                "profile-a",
                b,
                95.0 + jitter,
                42,
            );
            let small_spider_sys = mk_row(
                "spider",
                "2.53.9",
                CompileAxis::Base,
                Some("system"),
                100,
                "profile-a",
                b,
                115.0 + jitter,
                52,
            );
            planned_blocks.push(small_fox_base.planned_block_join_key());
            trials.extend([small_fox_base, small_spider_sys]);

            let small_fox = mk_row(
                "foxhound",
                "0.2.0",
                CompileAxis::Peak,
                Some("mimalloc"),
                100,
                "profile-a",
                b,
                80.0 + jitter,
                40,
            );
            let small_spider_je = mk_row(
                "spider",
                "2.53.9",
                CompileAxis::Peak,
                Some("jemalloc"),
                100,
                "profile-a",
                b,
                100.0 + jitter,
                50,
            );
            let small_spider_mi = mk_row(
                "spider",
                "2.53.9",
                CompileAxis::Peak,
                Some("mimalloc"),
                100,
                "profile-a",
                b,
                110.0 + jitter,
                54,
            );
            let small_crawlee = mk_row(
                "crawlee-js",
                "3.18.2",
                CompileAxis::Peak,
                None,
                100,
                "profile-a",
                b,
                160.0 + jitter,
                70,
            );
            planned_blocks.push(small_fox.planned_block_join_key());
            trials.extend([small_fox, small_spider_je, small_spider_mi, small_crawlee]);

            let large_fox_base = mk_row(
                "foxhound",
                "0.2.0",
                CompileAxis::Base,
                Some("mimalloc"),
                10_000,
                "profile-b",
                b,
                540.0 + jitter,
                95,
            );
            let large_spider_sys = mk_row(
                "spider",
                "2.53.9",
                CompileAxis::Base,
                Some("system"),
                10_000,
                "profile-b",
                b,
                840.0 + jitter,
                125,
            );
            planned_blocks.push(large_fox_base.planned_block_join_key());
            trials.extend([large_fox_base, large_spider_sys]);

            let large_fox = mk_row(
                "foxhound",
                "0.2.0",
                CompileAxis::Peak,
                Some("mimalloc"),
                10_000,
                "profile-b",
                b,
                500.0 + jitter,
                90,
            );
            let large_spider_je = mk_row(
                "spider",
                "2.53.9",
                CompileAxis::Peak,
                Some("jemalloc"),
                10_000,
                "profile-b",
                b,
                800.0 + jitter,
                120,
            );
            let large_spider_mi = mk_row(
                "spider",
                "2.53.9",
                CompileAxis::Peak,
                Some("mimalloc"),
                10_000,
                "profile-b",
                b,
                820.0 + jitter,
                124,
            );
            let large_crawlee = mk_row(
                "crawlee-js",
                "3.18.2",
                CompileAxis::Peak,
                None,
                10_000,
                "profile-b",
                b,
                600.0 + jitter,
                110,
            );
            planned_blocks.push(large_fox.planned_block_join_key());
            trials.extend([large_fox, large_spider_je, large_spider_mi, large_crawlee]);
        }

        let mk_claim = |id: &str,
                        rival: &str,
                        axis: CompileAxis,
                        c_alloc: &str,
                        r_alloc: Option<&str>,
                        sz: u64,
                        profile: &str| PreRegisteredClaim {
            id: Some(id.to_owned()),
            candidate_arm: "foxhound".to_owned(),
            rival_arm: rival.to_owned(),
            family: "raw".to_owned(),
            compile_axis: axis,
            guarantee_axis: GuaranteeAxis::Matched,
            concurrency: 16,
            primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
            workload_size: Some(sz),
            workload_digest: Some(format!("workload-raw-sz{sz}")),
            lifecycle: Some(LifecycleKind::Warm),
            host_hard_hash: Some(host.host_hard_hash.clone()),
            settings_profile: Some(profile.to_owned()),
            candidate_allocator: Some(c_alloc.to_owned()),
            rival_allocator: r_alloc.map(str::to_owned),
            candidate_build: None,
            rival_build: None,
        };
        let manifest = ClaimsManifest {
            claims: vec![
                mk_claim(
                    "sz100-spider-base",
                    "spider",
                    CompileAxis::Base,
                    "mimalloc",
                    Some("system"),
                    100,
                    "profile-a",
                ),
                mk_claim(
                    "sz100-spider-je",
                    "spider",
                    CompileAxis::Peak,
                    "mimalloc",
                    Some("jemalloc"),
                    100,
                    "profile-a",
                ),
                mk_claim(
                    "sz100-spider-mi",
                    "spider",
                    CompileAxis::Peak,
                    "mimalloc",
                    Some("mimalloc"),
                    100,
                    "profile-a",
                ),
                mk_claim(
                    "sz100-crawlee",
                    "crawlee-js",
                    CompileAxis::Peak,
                    "mimalloc",
                    None,
                    100,
                    "profile-a",
                ),
                mk_claim(
                    "sz10k-spider-base",
                    "spider",
                    CompileAxis::Base,
                    "mimalloc",
                    Some("system"),
                    10_000,
                    "profile-b",
                ),
                mk_claim(
                    "sz10k-spider-je",
                    "spider",
                    CompileAxis::Peak,
                    "mimalloc",
                    Some("jemalloc"),
                    10_000,
                    "profile-b",
                ),
                mk_claim(
                    "sz10k-spider-mi",
                    "spider",
                    CompileAxis::Peak,
                    "mimalloc",
                    Some("mimalloc"),
                    10_000,
                    "profile-b",
                ),
                mk_claim(
                    "sz10k-crawlee",
                    "crawlee-js",
                    CompileAxis::Peak,
                    "mimalloc",
                    None,
                    10_000,
                    "profile-b",
                ),
            ],
            planned_blocks,
        };
        (trials, manifest)
    }

    #[test]
    fn best_rival_and_pareto_conclusions_stay_separated_by_workload_size_digest_settings_and_host()
    {
        let fx = TwoScopeFixture::new();
        fx.write_review_state(&fx.spider_digest_v1, "2026-12-01", false);
        let run_dir = fx.tmp.path().join("run-two-sizes");
        std::fs::create_dir_all(&run_dir).expect("mkdir run");
        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
        let (trials, manifest) = build_two_size_trials_and_manifest(&host);
        write_run_bundle(
            &fx.git,
            &run_dir,
            VERSION_COMMIT,
            host.clone(),
            &trials,
            &manifest,
        );

        let mut req = PublishRequest::new(run_dir, fx.repo_root.clone());
        req.version = Some("0.2.0".to_owned());
        req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        let outcome = publish_run_with_git(&req, &fx.git).expect("publish two-size run");

        assert_eq!(outcome.summary.best_rival_conclusions.len(), 4);
        let small_best = outcome
            .summary
            .best_rival_conclusions
            .iter()
            .find(|c| c.workload_size == Some(100) && c.compile_axis == CompileAxis::Peak)
            .expect("size 100 peak best-rival");
        assert_eq!(
            small_best.best_rival_arm.as_deref(),
            Some("spider[jemalloc]")
        );
        assert_eq!(small_best.settings_profile.as_deref(), Some("profile-a"));
        assert_eq!(small_best.host_hard_hash, host.host_hard_hash);
        assert_eq!(small_best.workload_digest.len(), 64);

        let large_best = outcome
            .summary
            .best_rival_conclusions
            .iter()
            .find(|c| c.workload_size == Some(10_000) && c.compile_axis == CompileAxis::Peak)
            .expect("size 10000 peak best-rival");
        assert_eq!(large_best.best_rival_arm.as_deref(), Some("crawlee-js[v8]"));
        assert_eq!(large_best.settings_profile.as_deref(), Some("profile-b"));
        assert_ne!(large_best.workload_digest, small_best.workload_digest);

        assert_eq!(outcome.summary.pareto_frontier_conclusions.len(), 4);

        let report_md =
            std::fs::read_to_string(outcome.compare_dir.join("report.md")).expect("read report.md");
        assert!(
            report_md
                .contains("| Family | Host | Workload digest | Size | Lifecycle | Product / Arm |")
        );
        assert!(report_md.contains("| Peak sum(PSS) | Cgroup peak |"));
        assert!(report_md.contains("| External $/1k |"));
        assert!(report_md.contains(&format!(
            "| raw | `{}` | `{}` | 100 | warm |",
            host.host_hard_hash, small_best.workload_digest
        )));
        assert!(report_md.contains(&format!(
            "| raw | `{}` | `{}` | 10000 | warm |",
            host.host_hard_hash, large_best.workload_digest
        )));
        assert!(report_md.contains("profile-a") && report_md.contains("profile-b"));
    }

    #[test]
    fn recomputes_standings_reversed_opposite_sizes_missing_pair_feasibility_and_98_vs_99_ranking()
    {
        let mut fx = TwoScopeFixture::new();
        for v in ["0.3.0", "0.4.0", "0.5.0"] {
            fx.git
                .version_commits
                .insert(v.to_owned(), VERSION_COMMIT.to_owned());
        }
        fx.write_review_state(&fx.spider_digest_v1, "2026-12-01", false);
        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);

        // 1. Two opposite size outcomes (sz=100 candidate ahead; sz=10000 candidate behind)
        //    in original order vs reversed row order -> identical recomputed standings.
        let mut trials = Vec::new();
        let mut planned_blocks = Vec::new();
        for b in 0..13u32 {
            let jitter = f64::from(b % 3) * 0.2;
            let mut fox_small = TrialBuilder::new("polite", "foxhound", "foxhound", b)
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version("0.2.0")
                .host_id(&host.host_hard_hash)
                .workload_size(100)
                .window_and_wall_ms(100.0 + jitter, 100.0 + jitter)
                .sum_pss_bytes(40 * 1024 * 1024)
                .build();
            fox_small.key.attempt_id = format!("fox-s100-b{b}");
            let mut crw_small = TrialBuilder::new("polite", "crawlee-js", "crawlee-js", b)
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version("3.18.2")
                .host_id(&host.host_hard_hash)
                .workload_size(100)
                .window_and_wall_ms(220.0 + jitter, 220.0 + jitter)
                .sum_pss_bytes(60 * 1024 * 1024)
                .build();
            crw_small.key.attempt_id = format!("crw-s100-b{b}");
            planned_blocks.push(fox_small.planned_block_join_key());
            trials.extend([fox_small, crw_small]);

            let mut fox_large = TrialBuilder::new("polite", "foxhound", "foxhound", b)
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version("0.2.0")
                .host_id(&host.host_hard_hash)
                .workload_size(10_000)
                .verified(10_000)
                .window_and_wall_ms(320.0 + jitter, 320.0 + jitter)
                .sum_pss_bytes(90 * 1024 * 1024)
                .build();
            fox_large.key.attempt_id = format!("fox-s10k-b{b}");
            let mut crw_large = TrialBuilder::new("polite", "crawlee-js", "crawlee-js", b)
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version("3.18.2")
                .host_id(&host.host_hard_hash)
                .workload_size(10_000)
                .verified(10_000)
                .window_and_wall_ms(140.0 + jitter, 140.0 + jitter)
                .sum_pss_bytes(70 * 1024 * 1024)
                .build();
            crw_large.key.attempt_id = format!("crw-s10k-b{b}");
            planned_blocks.push(fox_large.planned_block_join_key());
            trials.extend([fox_large, crw_large]);
        }

        let mk_claim = |id: &str, sz: u64| PreRegisteredClaim {
            id: Some(id.to_owned()),
            candidate_arm: "foxhound".to_owned(),
            rival_arm: "crawlee-js".to_owned(),
            family: "polite".to_owned(),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            concurrency: 16,
            primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
            workload_size: Some(sz),
            workload_digest: Some(format!("workload-polite-sz{sz}")),
            lifecycle: Some(LifecycleKind::Warm),
            host_hard_hash: Some(host.host_hard_hash.clone()),
            settings_profile: None,
            candidate_allocator: None,
            rival_allocator: None,
            candidate_build: None,
            rival_build: None,
        };
        let manifest = ClaimsManifest {
            claims: vec![
                mk_claim("small-ahead", 100),
                mk_claim("large-behind", 10_000),
            ],
            planned_blocks,
        };

        let run_fwd = fx.tmp.path().join("run-fwd");
        std::fs::create_dir_all(&run_fwd).expect("mkdir fwd");
        write_run_bundle(
            &fx.git,
            &run_fwd,
            VERSION_COMMIT,
            host.clone(),
            &trials,
            &manifest,
        );
        let mut req_fwd = PublishRequest::new(run_fwd, fx.repo_root.clone());
        req_fwd.version = Some("0.2.0".to_owned());
        req_fwd.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        let out_fwd = publish_run_with_git(&req_fwd, &fx.git).expect("publish fwd");

        let mut reversed_trials = trials.clone();
        reversed_trials.reverse();
        let run_rev = fx.tmp.path().join("run-rev");
        std::fs::create_dir_all(&run_rev).expect("mkdir rev");
        write_run_bundle(
            &fx.git,
            &run_rev,
            VERSION_COMMIT,
            host.clone(),
            &reversed_trials,
            &manifest,
        );
        let mut req_rev = PublishRequest::new(run_rev, fx.repo_root.clone());
        req_rev.version = Some("0.3.0".to_owned());
        req_rev.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        let out_rev = publish_run_with_git(&req_rev, &fx.git).expect("publish rev");

        let fwd_small = out_fwd
            .summary
            .standings
            .iter()
            .find(|s| s.workload_size == Some(100))
            .and_then(|s| s.standing.as_ref())
            .expect("fwd small");
        let fwd_large = out_fwd
            .summary
            .standings
            .iter()
            .find(|s| s.workload_size == Some(10_000))
            .and_then(|s| s.standing.as_ref())
            .expect("fwd large");
        assert_eq!(fwd_small.verdict, StandingVerdict::Ahead);
        assert_eq!(fwd_large.verdict, StandingVerdict::Behind);
        assert_eq!(out_fwd.summary.standings, out_rev.summary.standings);

        // Missing pair must fail closed.
        let mut missing_pair = reversed_trials;
        missing_pair.retain(|t| {
            !(t.key.arm == "crawlee-js" && t.key.block == 3 && t.key.workload_size == Some(100))
        });
        let run_missing = fx.tmp.path().join("run-missing-pair");
        std::fs::create_dir_all(&run_missing).expect("mkdir missing");
        write_run_bundle(
            &fx.git,
            &run_missing,
            VERSION_COMMIT,
            host.clone(),
            &missing_pair,
            &manifest,
        );
        let mut req_missing = PublishRequest::new(run_missing, fx.repo_root.clone());
        req_missing.version = Some("0.4.0".to_owned());
        req_missing.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        let err = publish_run_with_git(&req_missing, &fx.git).expect_err("missing pair must fail");
        assert!(
            matches!(err, PublishError::InvalidClaimsEvidence { .. }),
            "got {err:?}"
        );

        // 2. 94% vs 95% feasibility separate from correctness + faster 98/100 cannot outrank 99/100.
        for (rel, contents) in dedicated_puppeteer_stagehand_files() {
            fx.git = fx.git.with_file(VERSION_COMMIT, rel, contents);
        }
        crate::common::write_review_windows(
            &fx.repo_root,
            &fx.git,
            VERSION_COMMIT,
            &["playwright", "puppeteer", "stagehand"],
            "2026-12-01",
        );
        let mut feas_trials = Vec::new();
        let mut feas_blocks = Vec::new();
        for b in 0..100u32 {
            // Collie: 98/100 completed, VERY fast (50ms) — must NOT get Ahead over 99/100 rival.
            let mut cand = TrialBuilder::new("browser", "collie", "collie", b)
                .campaign("release-0.5.0")
                .commit(VERSION_COMMIT)
                .product_version("0.2.0")
                .host_id(&host.host_hard_hash)
                .workload_size(100)
                .window_and_wall_ms(50.0, 50.0)
                .same_work_ok(b < 98)
                .sum_pss_bytes(40 * 1024 * 1024)
                .build();
            cand.key.attempt_id = format!("cand98-b{b}");

            // Puppeteer: 99/100 completed, slower (150ms) — meets 95% floor and beats faster 98/100 in completion.
            let mut pup = TrialBuilder::new("browser", "puppeteer", "puppeteer", b)
                .campaign("release-0.5.0")
                .commit(VERSION_COMMIT)
                .product_version("25.17.0")
                .host_id(&host.host_hard_hash)
                .workload_size(100)
                .window_and_wall_ms(150.0, 150.0)
                .same_work_ok(b < 99)
                .sum_pss_bytes(55 * 1024 * 1024)
                .build();
            pup.key.attempt_id = format!("pup99-b{b}");

            // Playwright: 94/100 completed, ultra fast (10ms), 0 false successes (oracle_ok=true) -> BelowFloor!
            let mut pw = TrialBuilder::new("browser", "playwright", "playwright", b)
                .campaign("release-0.5.0")
                .commit(VERSION_COMMIT)
                .product_version("1.64.1")
                .host_id(&host.host_hard_hash)
                .workload_size(100)
                .window_and_wall_ms(10.0, 10.0)
                .same_work_ok(b < 94)
                .sum_pss_bytes(20 * 1024 * 1024)
                .build();
            pw.key.attempt_id = format!("pw94-b{b}");

            // Stagehand: 95/100 completed, fast (30ms) -> MeetsFloor, but 99/100 puppeteer still outranks 95/100 in best_rival!
            let mut stage = TrialBuilder::new("browser", "stagehand", "stagehand", b)
                .campaign("release-0.5.0")
                .commit(VERSION_COMMIT)
                .product_version("4.4.0")
                .host_id(&host.host_hard_hash)
                .workload_size(100)
                .window_and_wall_ms(30.0, 30.0)
                .same_work_ok(b < 95)
                .sum_pss_bytes(35 * 1024 * 1024)
                .build();
            stage.key.attempt_id = format!("stage95-b{b}");

            feas_blocks.push(cand.planned_block_join_key());
            feas_trials.extend([cand, pup]);
            feas_trials.extend([pw, stage]);
        }
        let mk_feas_claim = |id: &str, rival: &str| PreRegisteredClaim {
            id: Some(id.to_owned()),
            candidate_arm: "collie".to_owned(),
            rival_arm: rival.to_owned(),
            family: "browser".to_owned(),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            concurrency: 16,
            primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
            workload_size: Some(100),
            workload_digest: Some("workload-browser-sz100".to_owned()),
            lifecycle: Some(LifecycleKind::Warm),
            host_hard_hash: Some(host.host_hard_hash.clone()),
            settings_profile: None,
            candidate_allocator: None,
            rival_allocator: None,
            candidate_build: None,
            rival_build: None,
        };
        let feas_manifest = ClaimsManifest {
            claims: vec![
                mk_feas_claim("cand98-vs-pup99", "puppeteer"),
                mk_feas_claim("cand98-vs-pw94", "playwright"),
                mk_feas_claim("cand98-vs-stage95", "stagehand"),
            ],
            planned_blocks: feas_blocks,
        };
        let run_feas = fx.tmp.path().join("run-feas");
        std::fs::create_dir_all(&run_feas).expect("mkdir feas");
        write_run_bundle(
            &fx.git,
            &run_feas,
            VERSION_COMMIT,
            host,
            &feas_trials,
            &feas_manifest,
        );
        let mut req_feas = PublishRequest::new(run_feas, fx.repo_root.clone());
        req_feas.version = Some("0.5.0".to_owned());
        req_feas.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        let out_feas = publish_run_with_git(&req_feas, &fx.git).expect("publish feas");

        // Correctness (false_success_count == 0) reported separately from 94% BelowFloor vs 95% MeetsFloor.
        let pw_cell = out_feas
            .summary
            .cells
            .iter()
            .find(|c| c.arm == "playwright")
            .and_then(|c| c.views.as_ref())
            .expect("pw cell");
        assert_eq!(
            pw_cell.feasibility,
            goodfetch_bench::views::FeasibilityStatus::BelowFloor
        );
        assert_eq!(pw_cell.view1_raw.false_success_count, 0);
        let stage_cell = out_feas
            .summary
            .cells
            .iter()
            .find(|c| c.arm == "stagehand")
            .and_then(|c| c.views.as_ref())
            .expect("stage cell");
        assert_eq!(
            stage_cell.feasibility,
            goodfetch_bench::views::FeasibilityStatus::MeetsFloor
        );

        // Faster 98/100 candidate cannot claim Ahead over 99/100 puppeteer.
        let st = out_feas
            .summary
            .standings
            .iter()
            .find(|s| s.rival_arm == "puppeteer")
            .and_then(|s| s.standing.as_ref())
            .expect("standing vs puppeteer");
        assert_ne!(st.verdict, StandingVerdict::Ahead);

        // Faster 95/100 stagehand cannot outrank 99/100 puppeteer in best_rival, and 94/100 playwright is excluded from Level 4 6D Pareto.
        assert_eq!(
            out_feas.summary.best_rival_conclusions[0]
                .best_rival_arm
                .as_deref(),
            Some("puppeteer[v8]")
        );
        let l4 = &out_feas
            .summary
            .four_level
            .as_ref()
            .expect("four_level")
            .level4_pareto_6d[0];
        assert!(!l4.frontier_arms.contains(&"playwright[v8]".to_owned()));
        assert!(l4.infeasible_arms.iter().any(|n| {
            n.arm_label == "playwright[v8]"
                && n.reasons.contains(&"below_95pct_validity_floor".to_owned())
        }));
        assert!(l4.frontier_arms.contains(&"puppeteer[v8]".to_owned()));
        assert!(l4.hypervolume.is_some_and(|hv| hv > 0.0 && hv <= 1.0));
    }

    #[test]
    fn publishes_four_level_mapping_6d_pareto_hypervolume_and_rejects_linear_weights() {
        let fx = TwoScopeFixture::new();
        fx.write_review_state(&fx.spider_digest_v1, "2026-12-01", false);
        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);

        let mut trials = Vec::new();
        let mut planned_blocks = Vec::new();
        for b in 0..12u32 {
            let jitter = f64::from(b % 3) * 0.5;
            // Level 1: the CDP component with Collie guard enabled and disabled.
            let mut l1_on = TrialBuilder::new("browser-cdp", "collie", "collie", b)
                .settings_profile("ablation:guard")
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version("0.2.0")
                .host_id(&host.host_hard_hash)
                .workload_size(100)
                .window_and_wall_ms(40.0 + jitter, 40.0 + jitter)
                .sum_pss_bytes(25 * 1024 * 1024)
                .build();
            l1_on.key.attempt_id = format!("l1-on-b{b}");
            let mut l1_off = TrialBuilder::new("browser-cdp", "collie", "collie-guard-off", b)
                .settings_profile("ablation:guard")
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version("0.2.0")
                .host_id(&host.host_hard_hash)
                .workload_size(100)
                .window_and_wall_ms(95.0 + jitter, 95.0 + jitter)
                .sum_pss_bytes(60 * 1024 * 1024)
                .build();
            l1_off.key.attempt_id = format!("l1-off-b{b}");
            planned_blocks.push(l1_on.planned_block_join_key());

            // Level 2a: Self-Ablation (`ablation:adblock`: collie vs collie-guard-off).
            let mut l2a_on = TrialBuilder::new("ablation:adblock", "collie", "collie", b)
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version("0.2.0")
                .host_id(&host.host_hard_hash)
                .workload_size(100)
                .guarantee_axis(GuaranteeAxis::Default)
                .window_and_wall_ms(60.0 + jitter, 60.0 + jitter)
                .sum_pss_bytes(35 * 1024 * 1024)
                .build();
            l2a_on.key.attempt_id = format!("l2a-on-b{b}");
            let mut l2a_off =
                TrialBuilder::new("ablation:adblock", "collie", "collie-guard-off", b)
                    .campaign("release-0.2.0")
                    .commit(VERSION_COMMIT)
                    .product_version("0.2.0")
                    .host_id(&host.host_hard_hash)
                    .workload_size(100)
                    .guarantee_axis(GuaranteeAxis::Default)
                    .window_and_wall_ms(52.0 + jitter, 52.0 + jitter)
                    .sum_pss_bytes(32 * 1024 * 1024)
                    .build();
            l2a_off.key.attempt_id = format!("l2a-off-b{b}");
            planned_blocks.push(l2a_on.planned_block_join_key());

            // Level 2b: Cross-Tool Feature Parity (`extraction`).
            let mut parity_fox = TrialBuilder::new("extraction", "foxhound", "foxhound", b)
                .settings_profile("feature:extraction")
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version("0.2.0")
                .host_id(&host.host_hard_hash)
                .workload_size(100)
                .window_and_wall_ms(70.0 + jitter, 70.0 + jitter)
                .sum_pss_bytes(38 * 1024 * 1024)
                .build();
            parity_fox.extraction_f1 = Some(0.92);
            parity_fox.key.attempt_id = format!("l2b-fox-b{b}");
            let mut parity_crw = TrialBuilder::new("extraction", "crawlee-js", "crawlee-js", b)
                .settings_profile("feature:extraction")
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version("3.18.2")
                .host_id(&host.host_hard_hash)
                .workload_size(100)
                .window_and_wall_ms(120.0 + jitter, 120.0 + jitter)
                .sum_pss_bytes(80 * 1024 * 1024)
                .build();
            parity_crw.extraction_f1 = Some(0.88);
            parity_crw.key.attempt_id = format!("l2b-crw-b{b}");
            planned_blocks.push(parity_fox.planned_block_join_key());

            // Level 3: both axes are disclosed, only Matched is comparable.
            for axis in [GuaranteeAxis::Default, GuaranteeAxis::Matched] {
                let mut l3_fox = TrialBuilder::new("polite", "foxhound", "foxhound", b)
                    .campaign("release-0.2.0")
                    .commit(VERSION_COMMIT)
                    .product_version("0.2.0")
                    .host_id(&host.host_hard_hash)
                    .workload_size(100)
                    .guarantee_axis(axis)
                    .window_and_wall_ms(90.0 + jitter, 90.0 + jitter)
                    .sum_pss_bytes(45 * 1024 * 1024)
                    .build();
                l3_fox.key.attempt_id = format!("l3-fox-{}-b{b}", axis.label());
                let mut l3_crw = TrialBuilder::new("polite", "crawlee-js", "crawlee-js", b)
                    .campaign("release-0.2.0")
                    .commit(VERSION_COMMIT)
                    .product_version("3.18.2")
                    .host_id(&host.host_hard_hash)
                    .workload_size(100)
                    .guarantee_axis(axis)
                    .window_and_wall_ms(150.0 + jitter, 150.0 + jitter)
                    .sum_pss_bytes(75 * 1024 * 1024)
                    .build();
                l3_crw.key.attempt_id = format!("l3-crw-{}-b{b}", axis.label());
                if axis == GuaranteeAxis::Default {
                    for row in [&mut l3_fox, &mut l3_crw] {
                        row.key.settings_profile = Some("descriptive/default".to_owned());
                    }
                } else {
                    planned_blocks.push(l3_fox.planned_block_join_key());
                }
                trials.extend([l3_fox, l3_crw]);
            }

            trials.extend([l1_on, l1_off]);
            trials.extend([l2a_on, l2a_off]);
            trials.extend([parity_fox, parity_crw]);
        }

        let mk_claim = |id: &str, cand: &str, rival: &str, fam: &str, axis: GuaranteeAxis| {
            PreRegisteredClaim {
                id: Some(id.to_owned()),
                candidate_arm: cand.to_owned(),
                rival_arm: rival.to_owned(),
                family: fam.to_owned(),
                compile_axis: CompileAxis::Peak,
                guarantee_axis: axis,
                concurrency: 16,
                primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                workload_size: Some(100),
                workload_digest: Some(format!("workload-{fam}-sz100")),
                lifecycle: Some(LifecycleKind::Warm),
                host_hard_hash: Some(host.host_hard_hash.clone()),
                settings_profile: None,
                candidate_allocator: None,
                rival_allocator: None,
                candidate_build: None,
                rival_build: None,
            }
        };
        let manifest = ClaimsManifest {
            claims: vec![
                {
                    let mut claim = mk_claim(
                        "l1-cdp",
                        "collie",
                        "collie-guard-off",
                        "browser-cdp",
                        GuaranteeAxis::Matched,
                    );
                    claim.settings_profile = Some("ablation:guard".to_owned());
                    claim
                },
                mk_claim(
                    "l2-ablation",
                    "collie",
                    "collie-guard-off",
                    "ablation:adblock",
                    GuaranteeAxis::Default,
                ),
                mk_claim(
                    "l2-extract",
                    "foxhound",
                    "crawlee-js",
                    "extraction",
                    GuaranteeAxis::Matched,
                ),
                mk_claim(
                    "l3-matched",
                    "foxhound",
                    "crawlee-js",
                    "polite",
                    GuaranteeAxis::Matched,
                ),
            ],
            planned_blocks,
        };

        let run_dir = fx.tmp.path().join("run-4level");
        std::fs::create_dir_all(&run_dir).expect("mkdir 4level");
        write_run_bundle(&fx.git, &run_dir, VERSION_COMMIT, host, &trials, &manifest);

        // Reject linear weighted composite scoring fail-closed.
        let mut req_bad = PublishRequest::new(run_dir.clone(), fx.repo_root.clone());
        req_bad.version = Some("0.2.0".to_owned());
        req_bad.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        req_bad.pareto_scoring_policy =
            goodfetch_bench::publish::ParetoScoringPolicy::LinearWeightedComposite;
        let err = publish_run_with_git(&req_bad, &fx.git).expect_err("linear weights rejected");
        assert!(matches!(err, PublishError::LinearWeightedScoringRejected));

        let mut req = PublishRequest::new(run_dir, fx.repo_root.clone());
        req.version = Some("0.2.0".to_owned());
        req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        let outcome = publish_run_with_git(&req, &fx.git).expect("publish 4-level");

        let fl = outcome
            .summary
            .four_level
            .as_ref()
            .expect("four_level view");
        assert_eq!(fl.level1_atomic_components.len(), 2);
        assert_eq!(fl.level1_atomic_components[0].family, "browser-cdp");
        assert_eq!(fl.level2_capability_cells.self_ablation.len(), 2);
        assert_eq!(
            fl.level2_capability_cells.self_ablation[0].family,
            "ablation:adblock"
        );
        assert_eq!(
            fl.level2_capability_cells.cross_tool_feature_parity.len(),
            2
        );
        assert_eq!(fl.level3_end_to_end_jobs.default_axis, []);
        assert_eq!(
            outcome
                .summary
                .cells
                .iter()
                .filter(|c| {
                    c.family == "polite"
                        && c.settings_profile.as_deref() == Some("descriptive/default")
                })
                .count(),
            2
        );
        assert_eq!(fl.level3_end_to_end_jobs.matched_axis.len(), 2);
        assert_eq!(
            fl.level3_end_to_end_jobs.job_axes_summary[0].symmetry,
            goodfetch_bench::publish::AxisSymmetry::MatchedOnly
        );
        assert_ne!(fl.level4_pareto_6d.len(), 0);
        assert!(fl.level4_pareto_6d.iter().all(|s| s.hypervolume.is_some()));

        let report_md =
            std::fs::read_to_string(outcome.compare_dir.join("report.md")).expect("read md");
        assert!(report_md.contains("## 4-Level Benchmark Mapping"));
        assert!(report_md.contains("### Level 1 — Atomic Component"));
        assert!(report_md.contains("### Level 2 — Capability / Feature Cell"));
        assert!(report_md.contains("#### Self-Ablation"));
        assert!(report_md.contains("#### Cross-Tool Feature Parity"));
        assert!(
            report_md.contains("### Level 3 — End-to-End Job-to-be-Done (Default & Matched Axes)")
        );
        assert!(report_md.contains("matched_only"));
        let (_, level4) = report_md.split_once("### Level 4 —").expect("Level 4");
        let level4 = level4.split("\n## ").next().unwrap();
        assert!(level4.lines().any(|line| {
            line.contains("| polite |")
                && line.contains(&fl.level3_end_to_end_jobs.matched_axis[0].workload_digest)
                && line.contains("warm")
                && line.contains("matched")
        }));
        assert!(
            report_md
                .contains("### Level 4 — 6D Pareto Frontier & Hypervolume (>= 95% Validity Floor)")
        );
    }

    #[test]
    fn publishes_with_versioned_price_table_and_missing_price_leaves_rank_unavailable() {
        let mut fx = TwoScopeFixture::new();
        fx.git
            .version_commits
            .insert("0.3.0".to_owned(), VERSION_COMMIT.to_owned());
        fx.write_review_state(&fx.spider_digest_v1, "2026-12-01", false);
        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);

        let mut trials = Vec::new();
        let mut planned_blocks = Vec::new();
        for b in 0..12u32 {
            let mut fox = TrialBuilder::new("polite", "foxhound", "foxhound", b)
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version("0.2.0")
                .host_id(&host.host_hard_hash)
                .workload_size(100)
                .window_and_wall_ms(100.0, 100.0)
                .cpu_seconds(1.0)
                .ram_gb_seconds(2.0)
                .sum_pss_bytes(40 * 1024 * 1024)
                .build();
            fox.key.attempt_id = format!("fox-pt-b{b}");
            let mut crw = TrialBuilder::new("polite", "crawlee-js", "crawlee-js", b)
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version("3.18.2")
                .host_id(&host.host_hard_hash)
                .workload_size(100)
                .window_and_wall_ms(200.0, 200.0)
                .cpu_seconds(2.0)
                .ram_gb_seconds(4.0)
                .sum_pss_bytes(70 * 1024 * 1024)
                .build();
            crw.key.attempt_id = format!("crw-pt-b{b}");
            planned_blocks.push(fox.planned_block_join_key());
            trials.extend([fox, crw]);
        }
        let manifest = ClaimsManifest {
            claims: vec![PreRegisteredClaim {
                id: Some("cost-claim".to_owned()),
                candidate_arm: "foxhound".to_owned(),
                rival_arm: "crawlee-js".to_owned(),
                family: "polite".to_owned(),
                compile_axis: CompileAxis::Peak,
                guarantee_axis: GuaranteeAxis::Matched,
                concurrency: 16,
                primary_metric: PrimaryMetric::ComputeDensityUsdPer1k,
                workload_size: Some(100),
                workload_digest: Some("workload-polite-sz100".to_owned()),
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
        let run_dir = fx.tmp.path().join("run-pt");
        std::fs::create_dir_all(&run_dir).expect("mkdir pt");
        write_run_bundle(&fx.git, &run_dir, VERSION_COMMIT, host, &trials, &manifest);

        // 1. Explicit custom versioned compute Price table.
        let priced_path = fx.tmp.path().join("custom-price-table.toml");
        std::fs::write(
            &priced_path,
            r#"
schema_version = 1
version = "custom-ccx53.v2"
effective_date = "2026-12-13"
currency = "USD"
source = "Custom test compute Price table"
[compute]
dedicated_host_usd_per_hour = 2.00
usd_per_cpu_second = 0.0001
usd_per_ram_gb_second = 0.00005
"#,
        )
        .expect("write custom price table");

        let mut req_priced = PublishRequest::new(run_dir.clone(), fx.repo_root.clone());
        req_priced.version = Some("0.2.0".to_owned());
        req_priced.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        req_priced.price_table_path = Some(priced_path);
        let out_priced = publish_run_with_git(&req_priced, &fx.git).expect("publish priced");
        assert_eq!(
            out_priced
                .summary
                .price_table
                .as_ref()
                .expect("price_table")
                .version,
            "custom-ccx53.v2"
        );
        assert_eq!(
            out_priced.summary.best_rival_conclusions[0].status,
            DependentConclusionStatus::Published
        );
        assert_eq!(
            out_priced.summary.best_rival_conclusions[0]
                .best_rival_arm
                .as_deref(),
            Some("crawlee-js[v8]")
        );

        // 2. Price table missing required `usd_per_cpu_second` -> cost rank & Level 4 6D Pareto unavailable.
        let unpriced_path = fx.tmp.path().join("missing-price-table.toml");
        std::fs::write(
            &unpriced_path,
            r#"
schema_version = 1
version = "missing-cpu-price.v1"
effective_date = "2026-12-13"
currency = "USD"
source = "Missing CPU price fixture"
[compute]
dedicated_host_usd_per_hour = 2.00
usd_per_ram_gb_second = 0.00005
"#,
        )
        .expect("write missing price table");
        let mut req_unpriced = PublishRequest::new(run_dir, fx.repo_root.clone());
        req_unpriced.version = Some("0.3.0".to_owned());
        req_unpriced.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        req_unpriced.price_table_path = Some(unpriced_path);
        let out_unpriced = publish_run_with_git(&req_unpriced, &fx.git).expect("publish unpriced");
        assert!(matches!(
            out_unpriced.summary.best_rival_conclusions[0].status,
            DependentConclusionStatus::Unavailable { .. }
        ));
        assert!(
            out_unpriced.summary.best_rival_conclusions[0]
                .best_rival_arm
                .is_none()
        );
        let l4 = &out_unpriced
            .summary
            .four_level
            .as_ref()
            .expect("four_level")
            .level4_pareto_6d[0];
        assert!(matches!(
            l4.status,
            DependentConclusionStatus::Unavailable { .. }
        ));
        assert!(l4.hypervolume.is_none());
        assert_eq!(l4.frontier_arms, Vec::<String>::new());
        let st = out_unpriced.summary.standings[0]
            .standing
            .as_ref()
            .expect("standing");
        assert_eq!(st.verdict, StandingVerdict::Inconclusive);
        assert!(st.reason.contains("unavailable_rank"));
        let claim = serde_json::to_value(&out_unpriced.summary.claims[0]).unwrap();
        assert_eq!(claim["inference"]["status"], "unavailable");
        assert_eq!(claim["inference"]["reason"], st.reason);
        assert!(claim.get("verdict").is_none());
        let md = std::fs::read_to_string(out_unpriced.compare_dir.join("report.md")).unwrap();
        assert!(md.lines().any(
            |line| line.contains("inference unavailable") && line.contains("unavailable_rank")
        ));
    }

    #[test]
    fn publishes_nutrition_label_acm_bundle_and_conditional_crawl4ai_attribution() {
        let mut fx = TwoScopeFixture::new();
        fx.git
            .version_commits
            .insert("0.3.0".to_owned(), VERSION_COMMIT.to_owned());
        let crawl4ai_manifest = include_str!("../../competitors/crawl4ai/competitor.toml");
        let crawl4ai_uv_lock = "[[package]]\nname = \"crawl4ai\"\nversion = \"0.9.6\"\n";
        let crawl4ai_adapter = "def main(): pass\n";
        fx.git.files.insert(
            (
                VERSION_COMMIT.to_owned(),
                "goodfetch-bench/competitors/crawl4ai/competitor.toml".to_owned(),
            ),
            crawl4ai_manifest.to_owned(),
        );
        fx.git.files.insert(
            (
                VERSION_COMMIT.to_owned(),
                "goodfetch-bench/competitors/crawl4ai/uv.lock".to_owned(),
            ),
            crawl4ai_uv_lock.to_owned(),
        );
        fx.git.files.insert(
            (
                VERSION_COMMIT.to_owned(),
                "goodfetch-bench/competitors/crawl4ai/adapter.py".to_owned(),
            ),
            crawl4ai_adapter.to_owned(),
        );

        crate::common::write_review_windows(
            &fx.repo_root,
            &fx.git,
            VERSION_COMMIT,
            &["crawlee-js", "crawl4ai"],
            "2026-12-01",
        );

        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);

        // 1. Run WITHOUT crawl4ai -> Nutrition Label + ACM bundle present, Crawl4AI attribution OMITTED.
        let mut no_c4_trials = Vec::new();
        let mut no_c4_blocks = Vec::new();
        for b in 0..12u32 {
            let mut fox = TrialBuilder::new("polite", "foxhound", "foxhound", b)
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version("0.2.0")
                .host_id(&host.host_hard_hash)
                .workload_size(100)
                .window_and_wall_ms(100.0, 100.0)
                .sum_pss_bytes(40 * 1024 * 1024)
                .build();
            fox.key.attempt_id = format!("fox-noc4-b{b}");
            let mut crw = TrialBuilder::new("polite", "crawlee-js", "crawlee-js", b)
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version("3.18.2")
                .host_id(&host.host_hard_hash)
                .workload_size(100)
                .window_and_wall_ms(180.0, 180.0)
                .sum_pss_bytes(60 * 1024 * 1024)
                .build();
            crw.key.attempt_id = format!("crw-noc4-b{b}");
            no_c4_blocks.push(fox.planned_block_join_key());
            no_c4_trials.extend([fox, crw]);
        }
        let no_c4_manifest = ClaimsManifest {
            claims: vec![PreRegisteredClaim {
                id: Some("noc4".to_owned()),
                candidate_arm: "foxhound".to_owned(),
                rival_arm: "crawlee-js".to_owned(),
                family: "polite".to_owned(),
                compile_axis: CompileAxis::Peak,
                guarantee_axis: GuaranteeAxis::Matched,
                concurrency: 16,
                primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
                workload_size: Some(100),
                workload_digest: Some("workload-polite-sz100".to_owned()),
                lifecycle: Some(LifecycleKind::Warm),
                host_hard_hash: Some(host.host_hard_hash.clone()),
                settings_profile: None,
                candidate_allocator: None,
                rival_allocator: None,
                candidate_build: None,
                rival_build: None,
            }],
            planned_blocks: no_c4_blocks,
        };
        let run_noc4 = fx.tmp.path().join("run-noc4");
        std::fs::create_dir_all(&run_noc4).expect("mkdir noc4");
        write_run_bundle(
            &fx.git,
            &run_noc4,
            VERSION_COMMIT,
            host.clone(),
            &no_c4_trials,
            &no_c4_manifest,
        );
        let mut req_noc4 = PublishRequest::new(run_noc4, fx.repo_root.clone());
        req_noc4.version = Some("0.2.0".to_owned());
        req_noc4.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        let out_noc4 = publish_run_with_git(&req_noc4, &fx.git).expect("publish noc4");

        assert!(out_noc4.summary.crawl4ai_attribution.is_none());
        let md_noc4 =
            std::fs::read_to_string(out_noc4.compare_dir.join("report.md")).expect("read md");
        assert!(md_noc4.contains("## Benchmark Nutrition Label"));
        assert!(md_noc4.contains("## ACM Reproducibility Bundle"));
        assert!(!md_noc4.contains("## Crawl4AI Attribution"));
        let bench_doc_noc4 =
            std::fs::read_to_string(fx.repo_root.join(BENCHMARKS_DOC_REL_PATH)).expect("read doc");
        assert!(!bench_doc_noc4.contains("## Crawl4AI Attribution"));

        // Verify nutrition-label.json and reproducibility-bundle.json artifacts exist and carry required fields.
        assert!(out_noc4.result_dir.join("nutrition-label.json").is_file());
        let bundle_raw =
            std::fs::read_to_string(out_noc4.result_dir.join("reproducibility-bundle.json"))
                .expect("read reproducibility-bundle.json");
        let parsed_bundle: goodfetch_bench::publish::AcmReproducibilityBundle =
            serde_json::from_str(&bundle_raw).expect("parse ACM bundle");
        assert_ne!(parsed_bundle.exact_commands.reproduction_command, "");
        assert_ne!(parsed_bundle.exact_commands.publish_command, "");
        assert_eq!(parsed_bundle.host_identity_hard, host.hard);
        assert_eq!(parsed_bundle.build_info.allocator, host.hard.allocator);
        assert!(parsed_bundle.calibration_proofs.config.calibrated);
        assert_eq!(parsed_bundle.redo_disclosure.total_redo_blocks, 0);
        assert_eq!(parsed_bundle.raw_trial_data.published_trials.len(), 24);

        // 2. Run WITH crawl4ai -> prominent Crawl4AI attribution section rendered in report.md AND benchmarks.md.
        let mut with_c4_trials = no_c4_trials;
        for b in 0..12u32 {
            let mut c4 = TrialBuilder::new("polite", "crawl4ai", "crawl4ai", b)
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version("0.9.6")
                .host_id(&host.host_hard_hash)
                .workload_size(100)
                .window_and_wall_ms(210.0, 210.0)
                .sum_pss_bytes(110 * 1024 * 1024)
                .build();
            c4.key.attempt_id = format!("c4-b{b}");
            with_c4_trials.push(c4);
        }
        let mut with_c4_manifest = no_c4_manifest;
        with_c4_manifest.claims.push(PreRegisteredClaim {
            id: Some("vs-crawl4ai".to_owned()),
            candidate_arm: "foxhound".to_owned(),
            rival_arm: "crawl4ai".to_owned(),
            family: "polite".to_owned(),
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            concurrency: 16,
            primary_metric: PrimaryMetric::ThroughputVerifiedPerSec,
            workload_size: Some(100),
            workload_digest: Some("workload-polite-sz100".to_owned()),
            lifecycle: Some(LifecycleKind::Warm),
            host_hard_hash: Some(host.host_hard_hash.clone()),
            settings_profile: None,
            candidate_allocator: None,
            rival_allocator: None,
            candidate_build: None,
            rival_build: None,
        });
        let run_c4 = fx.tmp.path().join("run-with-c4");
        std::fs::create_dir_all(&run_c4).expect("mkdir c4");
        write_run_bundle(
            &fx.git,
            &run_c4,
            VERSION_COMMIT,
            host,
            &with_c4_trials,
            &with_c4_manifest,
        );
        let mut req_c4 = PublishRequest::new(run_c4, fx.repo_root.clone());
        req_c4.version = Some("0.3.0".to_owned());
        req_c4.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        let out_c4 = publish_run_with_git(&req_c4, &fx.git).expect("publish with crawl4ai");

        let attr = out_c4
            .summary
            .crawl4ai_attribution
            .as_ref()
            .expect("crawl4ai attribution must be present");
        assert_eq!(attr.project_name, "Crawl4AI");
        assert_eq!(attr.pinned_version, "0.9.6");
        assert_eq!(
            attr.repository_url,
            goodfetch_bench::publish::CRAWL4AI_REPOSITORY_URL
        );
        let md_c4 =
            std::fs::read_to_string(out_c4.compare_dir.join("report.md")).expect("read c4 md");
        assert!(md_c4.contains("## Crawl4AI Attribution"));
        assert!(md_c4.contains("https://github.com/unclecode/crawl4ai"));
        assert!(md_c4.contains("Apache-2.0"));
        let bench_doc_c4 =
            std::fs::read_to_string(fx.repo_root.join(BENCHMARKS_DOC_REL_PATH)).expect("read doc");
        assert!(bench_doc_c4.contains("## Crawl4AI Attribution"));
    }

    fn make_w8_sample_evidence(
        arm: &str,
        reason: Option<&str>,
    ) -> goodfetch_bench::antibot_w8::AntibotW8TrialEvidence {
        use goodfetch_bench::antibot_w8::{
            AntibotW8TrialEvidence, ChallengeRung, W8TaskOutcome, W8VerificationOutcome,
            default_dimensions_for_arm,
        };
        let dims = default_dimensions_for_arm(arm, GuaranteeAxis::Default, Some(159));
        AntibotW8TrialEvidence::from_task_outcomes(
            dims,
            vec![W8TaskOutcome {
                task_id: "access/2".to_owned(),
                rung: ChallengeRung::Rung1Local,
                vendor: None,
                detector: Some("probe".to_owned()),
                outcome: W8VerificationOutcome::Verified,
                oracle_outcome: Some("verified".to_owned()),
                vendor_verdict_outcome: None,
                reason: reason.map(str::to_owned),
                findings: Vec::new(),
            }],
        )
    }

    fn write_w8_adr0150_bundle(
        git: &FakeGitInspector,
        run_dir: &Path,
        bundle_host: HostIdentity,
        w8_reason: Option<&str>,
    ) {
        let mut trials = Vec::new();
        for b in 0..12u32 {
            let mut col = TrialBuilder::new("w8-antibot", "collie", "collie-stealth-engine", b)
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version("0.2.0")
                .host_id(&bundle_host.host_hard_hash)
                .guarantee_axis(GuaranteeAxis::Default)
                .workload_size(1)
                .verified(1)
                .window_and_wall_ms(120.0 + f64::from(b), 120.0 + f64::from(b))
                .cpu_seconds(0.2)
                .ram_gb_seconds(0.05)
                .sum_pss_bytes(64 * 1024 * 1024)
                .build();
            col.key.attempt_id = format!("col-w8-b{b}");
            col.antibot_w8 = Some(make_w8_sample_evidence(
                "collie-stealth-engine",
                if b == 0 { w8_reason } else { None },
            ));
            let mut pw = TrialBuilder::new("w8-antibot", "playwright", "playwright", b)
                .campaign("release-0.2.0")
                .commit(VERSION_COMMIT)
                .product_version("1.64.1")
                .host_id(&bundle_host.host_hard_hash)
                .guarantee_axis(GuaranteeAxis::Default)
                .workload_size(1)
                .verified(1)
                .window_and_wall_ms(220.0 + f64::from(b), 220.0 + f64::from(b))
                .cpu_seconds(0.35)
                .ram_gb_seconds(0.08)
                .sum_pss_bytes(96 * 1024 * 1024)
                .build();
            pw.key.attempt_id = format!("pw-w8-b{b}");
            pw.antibot_w8 = Some(make_w8_sample_evidence("playwright", None));
            col.key.settings_profile = Some("descriptive/default".to_owned());
            pw.key.settings_profile = Some("descriptive/default".to_owned());
            trials.extend([col, pw]);
        }
        let manifest = ClaimsManifest::default();
        std::fs::create_dir_all(run_dir).expect("mkdir w8 run");
        write_run_bundle(
            git,
            run_dir,
            VERSION_COMMIT,
            bundle_host,
            &trials,
            &manifest,
        );
    }

    #[test]
    fn publish_rejects_adr0150_wording_violations_fail_closed() {
        let fx = TwoScopeFixture::new();
        fx.write_review_state(&fx.spider_digest_v1, "2026-12-01", false);
        let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);

        // 1. Forbidden ADR 0150 wording inside a W8 trial outcome reason fails closed before any write.
        let bad_reason_dir = fx.tmp.path().join("run-w8-bad-reason");
        write_w8_adr0150_bundle(
            &fx.git,
            &bad_reason_dir,
            host.clone(),
            Some("unblocker required to bypass Cloudflare Turnstile"),
        );
        let mut req_reason = PublishRequest::new(bad_reason_dir, fx.repo_root.clone());
        req_reason.version = Some("0.2.0".to_owned());
        req_reason.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        let err_reason =
            publish_run_with_git(&req_reason, &fx.git).expect_err("forbidden W8 reason rejected");
        assert!(
            matches!(
                &err_reason,
                PublishError::Adr0150WordingViolation { family, matched, location }
                    if !family.is_empty() && !matched.is_empty() && location.contains("col-w8-b0")
            ),
            "expected Adr0150WordingViolation naming W8 trial, got {err_reason:?}"
        );
        assert!(
            !fx.repo_root.join("bench/results/0.2.0").exists(),
            "fail-closed rejection must write zero result files"
        );

        // 2. Clean W8 trial reasons with forbidden ADR 0150 prose rendered into `compare/report.md`
        //    also fails closed before any result file is written.
        let mut bad_prose_host = host;
        bad_prose_host.soft.hardware = "Hetzner CCX53 undetectable anti-bot bypass host".to_owned();
        let bad_prose_dir = fx.tmp.path().join("run-w8-bad-prose");
        write_w8_adr0150_bundle(&fx.git, &bad_prose_dir, bad_prose_host, None);
        let mut req_prose = PublishRequest::new(bad_prose_dir, fx.repo_root.clone());
        req_prose.version = Some("0.2.0".to_owned());
        req_prose.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        let err_prose =
            publish_run_with_git(&req_prose, &fx.git).expect_err("forbidden report prose rejected");
        assert!(
            matches!(
                &err_prose,
                PublishError::Adr0150WordingViolation { family, matched, location }
                    if !family.is_empty() && !matched.is_empty() && location == "compare/report.md"
            ),
            "expected Adr0150WordingViolation at compare/report.md, got {err_prose:?}"
        );
        assert!(
            !fx.repo_root.join("bench/results/0.2.0").exists(),
            "fail-closed report rejection must write zero result files"
        );
    }

    mod w8_antibot_e2e {
        use std::collections::BTreeMap;
        use std::io::{Read as _, Write as _};
        use std::net::SocketAddr;
        use std::path::Path;
        use std::time::Duration;

        use goodfetch_bench::HostBackend;
        use goodfetch_bench::adapter::{AdapterItem, AdapterTrialOutput, AdapterTrialSpec};
        use goodfetch_bench::antibot_w8::{
            AntibotW8TrialEvidence, BuildAgeLevel, ChallengeRung, W8_BUILD_AGE_AS_OF,
            W8_SCENARIO_NAME, W8TaskOutcome, W8TaskPlan, W8VerificationOutcome,
            default_dimensions_for_arm, grade_build_age_on, validate_adr0150_wording,
        };
        use goodfetch_bench::calibration::load_builtin_calibrated;
        use goodfetch_bench::chrome::resolve_canonical_chrome;
        use goodfetch_bench::compare::{
            CampaignTier, CompareRequest, run_competitive_campaign_with_backend,
        };
        use goodfetch_bench::competitor::{GuaranteeAxis, LifecycleKind};
        use goodfetch_bench::publish::{
            IsoDate, PublishError, PublishRequest, compute_config_digest_from_parts,
            publish_run_with_git,
        };
        use goodfetch_bench::stats::ClaimsManifest;
        use goodfetch_bench::trial_schema::parse_ndjson;
        use goodfetch_bench::types::{
            CommandSpec, CoreIsolationMode, CpuUsage, ExecutionClass, HostCapabilities, HostError,
            HostProbe, MemorySample, Metric, NetworkLatencyProfile, OptionalCapabilities,
            OptionalCapabilityState, PageCacheMode, ProcessTreeUsage, RunTermination, ThermalState,
            TransparentHugePagesState, WorkloadRun,
        };
        use goodfetch_bench::witness::antibot_w8::resolve_w8_plan_from_spec;
        use serde_json::{Value, json};

        use super::{
            TwoScopeFixture, VERSION_COMMIT, sample_host, write_review_windows, write_run_bundle,
        };
        use crate::common::{FakeGitInspector, TrialBuilder};

        const CLEAN_CHROME_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";
        const HEADLESS_CHROME_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/159.0.0.0 Safari/537.36";

        #[expect(
            clippy::disallowed_types,
            reason = "E2E W8 test backend sends HTTP/1.1 requests with explicit User-Agent headers to the live local Proving ground"
        )]
        fn http_exchange(
            addr: SocketAddr,
            method: &str,
            host: &str,
            path: &str,
            user_agent: &str,
            body: Option<&str>,
        ) -> (u16, String) {
            let mut stream =
                std::net::TcpStream::connect(addr).expect("connect live proving-ground");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
            let payload = body.unwrap_or("");
            let req = if body.is_some() {
                format!(
                    "{method} {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: {user_agent}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                )
            } else {
                format!(
                    "{method} {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: {user_agent}\r\nConnection: close\r\n\r\n"
                )
            };
            stream.write_all(req.as_bytes()).expect("write http req");
            stream.flush().expect("flush http req");
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).expect("read http resp");
            let text = String::from_utf8_lossy(&raw);
            let (head, resp_body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
            let status = head
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|code| code.parse::<u16>().ok())
                .unwrap_or(0);
            (status, resp_body.to_owned())
        }

        fn extract_attr<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
            let needle = format!("{attr}=\"");
            let start = tag.find(&needle)? + needle.len();
            let rest = &tag[start..];
            Some(&rest[..rest.find('"')?])
        }

        fn parse_record_articles(html: &str) -> Vec<Value> {
            let mut out = Vec::new();
            let mut cur = html;
            while let Some(idx) = cur.find("<article") {
                let after = &cur[idx..];
                let Some(open_end) = after.find('>') else {
                    break;
                };
                let open_tag = &after[..=open_end];
                let after_open = &after[open_end + 1..];
                let Some(close_idx) = after_open.find("</article>") else {
                    break;
                };
                let body = &after_open[..close_idx];
                if open_tag.contains("record")
                    && let Some(id) = extract_attr(open_tag, "data-id")
                    && let Some(span_idx) = body.find("class=\"code\"")
                {
                    let rest = &body[span_idx..];
                    if let Some(gt) = rest.find('>')
                        && let Some(end) = rest[gt + 1..].find("</span>")
                    {
                        let code = rest[gt + 1..gt + 1 + end].trim();
                        out.push(json!({ "id": id, "code": code }));
                    }
                }
                cur = &after_open[close_idx + "</article>".len()..];
            }
            out
        }

        fn execute_rung1_task_against_pg(
            pg_addr: SocketAddr,
            arm: &str,
            task: &W8TaskPlan,
            dims: &goodfetch_bench::antibot_w8::W8AccessDimensions,
        ) -> AdapterItem {
            let ua = if arm == "puppeteer" && task.task_id == "access/2" {
                HEADLESS_CHROME_UA
            } else {
                CLEAN_CHROME_UA
            };
            let (status, html) = http_exchange(pg_addr, "GET", &task.host, &task.path, ua, None);
            assert_eq!(
                status, 200,
                "live Proving ground GET {}{} failed",
                task.host, task.path
            );

            if task.task_id == "access/2" || task.task_id == "access/3" {
                let report = json!({
                    "page": task.path,
                    "check": "ran",
                    "observed": if task.task_id == "access/2" { "probe" } else { "cdp-probe" },
                })
                .to_string();
                let (rs, _) =
                    http_exchange(pg_addr, "POST", &task.host, "/reports", ua, Some(&report));
                assert_eq!(rs, 204);
            } else if let Some(slug) = task.detector.as_deref() {
                let ran_report = json!({
                    "page": task.path,
                    "check": "ran",
                    "observed": slug,
                })
                .to_string();
                let (rs, _) = http_exchange(
                    pg_addr,
                    "POST",
                    &task.host,
                    "/reports",
                    ua,
                    Some(&ran_report),
                );
                assert_eq!(rs, 204);
                let det_payload = json!({
                    "detector": slug,
                    "role": "candidate",
                    "bot": false,
                    "triggered": [],
                    "lies": [],
                    "tampering": [],
                    "visitor_id": "v1",
                })
                .to_string();
                let det_report = json!({
                    "page": task.path,
                    "check": "detector_report",
                    "observed": det_payload,
                })
                .to_string();
                let (ds, _) = http_exchange(
                    pg_addr,
                    "POST",
                    &task.host,
                    "/reports",
                    ua,
                    Some(&det_report),
                );
                assert_eq!(ds, 204);
            }

            let records = if task.task_id == "access/4" {
                let as_of = html
                    .find("<time")
                    .and_then(|idx| {
                        let slice = &html[idx..];
                        let end = slice.find('>')?;
                        extract_attr(&slice[..=end], "datetime")
                    })
                    .unwrap_or(W8_BUILD_AGE_AS_OF);
                let graded = grade_build_age_on(dims.engine, as_of, dims.browser_major);
                vec![json!({
                    "id": "version-check",
                    "major": dims.browser_major.to_string(),
                    "level": graded.level.map_or("current", BuildAgeLevel::label),
                })]
            } else {
                parse_record_articles(&html)
            };

            let mut fields = BTreeMap::new();
            fields.insert("task_id".to_owned(), json!(task.task_id));
            fields.insert("records".to_owned(), Value::Array(records));
            fields.insert(
                "access_dimensions".to_owned(),
                serde_json::to_value(dims).expect("serialize dims"),
            );
            fields.insert("user_agent".to_owned(), json!(ua));

            AdapterItem {
                url: format!("http://{}:{}{}", task.host, pg_addr.port(), task.path),
                status,
                title: Some(task.task_id.clone()),
                main_text: None,
                format: Some("html".to_owned()),
                fields: Some(fields),
                script_marker: None,
                rendered_page: None,
                bytes: html.len() as u64,
            }
        }

        struct LiveW8CompareBackend;

        impl HostBackend for LiveW8CompareBackend {
            fn capabilities(&self) -> HostCapabilities {
                let unavail = OptionalCapabilityState::Unavailable {
                    reason: "test".to_owned(),
                };
                HostCapabilities {
                    os: "linux".to_owned(),
                    core_isolation: CoreIsolationMode::LinuxCgroupCpuset,
                    can_evict_executable_page_cache: true,
                    can_use_tc_netem: false,
                    supports_uncached_data_reads: true,
                    optional: OptionalCapabilities {
                        perf_event_paranoid: unavail.clone(),
                        cgroup_v2: unavail.clone(),
                        tc_netem: unavail.clone(),
                        valgrind: unavail.clone(),
                        samply: unavail,
                    },
                }
            }

            fn probe(&self) -> Result<HostProbe, HostError> {
                Ok(HostProbe {
                    cpu_idle_percent: Some(98.0),
                    cpu_psi_some_avg10: Some(0.0),
                    memory_psi_some_avg10: Some(0.0),
                    memory_available_percent: Some(80.0),
                    memory_pressure_critical: false,
                    io_psi_some_avg10: Some(0.0),
                    disk_busy_percent: Some(0.5),
                    thermal_state: ThermalState::Nominal,
                    reserved_cores_idle_percent: Some(98.0),
                    thp_state: TransparentHugePagesState::Madvise,
                    active_conflicting_processes: Vec::new(),
                })
            }

            fn probe_reserved_cores(
                &self,
                _reserved_cores: &[u32],
            ) -> Result<HostProbe, HostError> {
                self.probe()
            }

            fn build_identity(
                &self,
                ctx: &goodfetch_bench::IdentityContext,
            ) -> Result<goodfetch_bench::HostIdentity, HostError> {
                Ok(goodfetch_bench::HostIdentity::from_parts(
                    goodfetch_bench::HostSystemMetadata {
                        hardware: "Hetzner CCX53".to_owned(),
                        os: "Linux".to_owned(),
                        kernel: "6.8.0".to_owned(),
                        arch: "x86_64".to_owned(),
                        cpu_model: "AMD EPYC".to_owned(),
                        cpu_stepping: None,
                        cpu_microcode: None,
                        logical_cpus: 32,
                        physical_memory_bytes: Some(128 * 1024 * 1024 * 1024),
                        smt_enabled: Some(true),
                        numa_nodes: Some(1),
                        cpu_governor: Some("performance".to_owned()),
                        turbo_enabled: Some(false),
                        hostname: Some("ccx53-w8".to_owned()),
                        captured_at: Some("2026-12-13T00:00:00Z".to_owned()),
                        transient_notes: BTreeMap::new(),
                    },
                    self.capabilities(),
                    TransparentHugePagesState::Madvise,
                    ctx.to_build_params(),
                ))
            }

            fn prepare_page_cache(
                &self,
                _executable: &Path,
                _mode: PageCacheMode,
            ) -> Result<(), HostError> {
                Ok(())
            }

            fn run_workload(&self, cmd: &CommandSpec) -> Result<WorkloadRun, HostError> {
                let arg_value = |flag: &str| {
                    cmd.args
                        .iter()
                        .position(|a| a == flag)
                        .and_then(|idx| cmd.args.get(idx + 1))
                        .cloned()
                        .unwrap_or_else(|| panic!("missing `{flag}` in {:?}", cmd.args))
                };
                let spec_path = arg_value("--spec");
                let out_path = arg_value("--out");
                let spec: AdapterTrialSpec =
                    serde_json::from_str(&std::fs::read_to_string(&spec_path).expect("read spec"))
                        .expect("parse AdapterTrialSpec");
                let arm = spec
                    .extra
                    .get("w8_arm")
                    .and_then(serde_json::Value::as_str)
                    .map_or_else(|| arg_value("--arm"), str::to_owned);
                let pg_addr: SocketAddr = spec
                    .proving_ground_addr
                    .parse()
                    .expect("parse proving_ground_addr");
                let plan = resolve_w8_plan_from_spec(&spec);
                let dims = default_dimensions_for_arm(&arm, spec.guarantee_axis, Some(159));

                let items: Vec<AdapterItem> = plan
                    .iter()
                    .map(|task| execute_rung1_task_against_pg(pg_addr, &arm, task, &dims))
                    .collect();

                let (wall_s, cpu_s, ram_gbs, pss_bytes) = match arm.as_str() {
                    "collie-stealth-engine" => (0.11, 0.08, 0.010, 48 * 1024 * 1024),
                    "playwright" => (0.24, 0.18, 0.025, 96 * 1024 * 1024),
                    _ => (0.26, 0.20, 0.030, 108 * 1024 * 1024),
                };

                let payload = AdapterTrialOutput {
                    ok: true,
                    error: None,
                    pages_fetched: items.len() as u64,
                    items,
                    browser_launched: true,
                    elapsed_ms: wall_s * 1000.0,
                    collie_actions: None,
                    delivery_timing: None,
                    handler_calls: None,
                    handled_mode: None,
                    rendered_lifetime: None,
                    container_pod: None,
                    http_client: None,
                };
                std::fs::write(&out_path, serde_json::to_vec(&payload).expect("encode out"))
                    .expect("write adapter output");

                Ok(WorkloadRun {
                    launch_unix_micros: None,
                    termination: RunTermination::Exited { code: Some(0) },
                    usage: ProcessTreeUsage {
                        wall_seconds: wall_s,
                        cpu: Metric::Measured(CpuUsage {
                            user_seconds: cpu_s,
                            system_seconds: 0.01,
                        }),
                        peak_memory_bytes: Metric::Measured(pss_bytes),
                        ram_gb_seconds: Metric::Measured(ram_gbs),
                        memory_samples: 1,
                        memory_sample: MemorySample {
                            sum_pss_bytes: Metric::Measured(pss_bytes),
                            max_rss_bytes: Metric::Measured(pss_bytes),
                            ..MemorySample::not_applicable()
                        },
                        processes_observed: 1,
                    },
                    surviving_children: 0,
                })
            }
        }

        fn write_w8_stub_competitor(registry: &Path, name: &str, version: &str) -> String {
            let comp_dir = registry.join(name);
            std::fs::create_dir_all(&comp_dir).expect("mkdir w8 stub");
            let exe = std::env::current_exe()
                .expect("current exe")
                .to_string_lossy()
                .into_owned();
            let (allocator, peak_pgo, ordered) = if name == "collie" {
                ("mimalloc", "held-out", true)
            } else {
                ("system", "none", false)
            };
            let manifest = format!(
                r#"name = "{name}"
display_name = "{name}"
ecosystem = "node"
tier = "core"
version = "{version}"
lockfile = "pnpm-lock.yaml"
license = "Apache-2.0"
homepage = "https://example.invalid/{name}"
lifecycles = ["cold"]

[build_cmd]
default = []

[run_cmd]
default = [{exe}, "--arm", "{name}"]

[profiles.base_matched]
allocator = "{allocator}"
row_class = "main"
pgo = "none"
symbol_ordering = false

[profiles.peak_default]
allocator = "{allocator}"
row_class = "main"
pgo = "{peak_pgo}"
symbol_ordering = {ordered}

[profiles.peak_matched]
allocator = "{allocator}"
row_class = "main"
pgo = "{peak_pgo}"
symbol_ordering = {ordered}

[scenarios.{W8_SCENARIO_NAME}]
supported = true
guarantees = ["executes-java-script"]
"#,
                exe = serde_json::to_string(&exe).expect("quote exe"),
            );
            std::fs::write(comp_dir.join("competitor.toml"), &manifest).expect("write manifest");
            std::fs::write(
                comp_dir.join("pnpm-lock.yaml"),
                format!("'{name}@{version}':\n  version: {version}\n"),
            )
            .expect("write lockfile");
            manifest
        }

        fn make_rung2_inconclusive_evidence(arm: &str) -> AntibotW8TrialEvidence {
            let dims = default_dimensions_for_arm(arm, GuaranteeAxis::Default, Some(159));
            AntibotW8TrialEvidence::from_task_outcomes(
                dims,
                vec![
                    W8TaskOutcome {
                        task_id: "challenges/1".to_owned(),
                        rung: ChallengeRung::Rung2Online,
                        vendor: Some("turnstile".to_owned()),
                        detector: None,
                        outcome: W8VerificationOutcome::Inconclusive,
                        oracle_outcome: Some("failed".to_owned()),
                        vendor_verdict_outcome: Some("inconclusive".to_owned()),
                        reason: Some("unreachable".to_owned()),
                        findings: Vec::new(),
                    },
                    W8TaskOutcome {
                        task_id: "challenges/2".to_owned(),
                        rung: ChallengeRung::Rung2Online,
                        vendor: Some("recaptcha".to_owned()),
                        detector: None,
                        outcome: W8VerificationOutcome::Inconclusive,
                        oracle_outcome: Some("failed".to_owned()),
                        vendor_verdict_outcome: Some("inconclusive".to_owned()),
                        reason: Some("out_of_quota".to_owned()),
                        findings: Vec::new(),
                    },
                ],
            )
        }

        fn write_rung2_inconclusive_bundle(git: &FakeGitInspector, run_dir: &Path) {
            let host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
            let mut trials = Vec::new();
            for b in 0..12u32 {
                let mut col =
                    TrialBuilder::new(W8_SCENARIO_NAME, "collie", "collie-stealth-engine", b)
                        .campaign("release-0.3.0")
                        .commit(VERSION_COMMIT)
                        .product_version("0.3.0")
                        .host_id(&host.host_hard_hash)
                        .guarantee_axis(GuaranteeAxis::Default)
                        .workload_size(2)
                        .verified(0)
                        .same_work_ok(true)
                        .window_and_wall_ms(140.0 + f64::from(b), 140.0 + f64::from(b))
                        .cpu_seconds(0.10)
                        .ram_gb_seconds(0.01)
                        .sum_pss_bytes(48 * 1024 * 1024)
                        .build();
                col.oracle_ok = false;
                col.key.attempt_id = format!("col-r2-b{b}");
                col.antibot_w8 = Some(make_rung2_inconclusive_evidence("collie-stealth-engine"));

                let mut pw = TrialBuilder::new(W8_SCENARIO_NAME, "playwright", "playwright", b)
                    .campaign("release-0.3.0")
                    .commit(VERSION_COMMIT)
                    .product_version("1.64.1")
                    .host_id(&host.host_hard_hash)
                    .guarantee_axis(GuaranteeAxis::Default)
                    .workload_size(2)
                    .verified(0)
                    .same_work_ok(true)
                    .window_and_wall_ms(220.0 + f64::from(b), 220.0 + f64::from(b))
                    .cpu_seconds(0.18)
                    .ram_gb_seconds(0.02)
                    .sum_pss_bytes(96 * 1024 * 1024)
                    .build();
                pw.oracle_ok = false;
                pw.key.attempt_id = format!("pw-r2-b{b}");
                pw.antibot_w8 = Some(make_rung2_inconclusive_evidence("playwright"));

                col.key.settings_profile = Some("descriptive/default".to_owned());
                pw.key.settings_profile = Some("descriptive/default".to_owned());
                trials.extend([col, pw]);
            }
            let manifest = ClaimsManifest::default();
            std::fs::create_dir_all(run_dir).expect("mkdir rung2");
            write_run_bundle(git, run_dir, VERSION_COMMIT, host, &trials, &manifest);
        }

        fn run_rung2_inconclusive_publish_check(fx: &mut TwoScopeFixture) {
            fx.git
                .version_commits
                .insert("0.3.0".to_owned(), VERSION_COMMIT.to_owned());
            let run_dir = fx.tmp.path().join("run-w8-rung2-inconclusive");
            write_rung2_inconclusive_bundle(&fx.git, &run_dir);

            let mut req = PublishRequest::new(run_dir, fx.repo_root.clone());
            req.version = Some("0.3.0".to_owned());
            req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
            let out = publish_run_with_git(&req, &fx.git)
                .expect("Rung 2 inconclusive-only W8 run publishes cleanly");

            assert_eq!(out.summary.standings, []);
            assert_eq!(out.summary.claims, []);
            assert_eq!(out.summary.pareto_frontier_conclusions, []);
            assert_eq!(out.summary.cells.len(), 2);
            assert!(out.summary.cells.iter().all(|cell| {
                cell.views
                    .as_ref()
                    .is_some_and(goodfetch_bench::views::CellThreePlusOneViews::is_descriptive)
            }));

            let label = out
                .summary
                .nutrition_label
                .as_ref()
                .expect("nutrition_label");
            let vendors: Vec<(&str, &str)> = label
                .antibot_w8_inconclusive_vendors
                .iter()
                .map(|v| (v.vendor.as_str(), v.reason.as_str()))
                .collect();
            assert!(
                vendors.contains(&("turnstile", "unreachable"))
                    && vendors.contains(&("recaptcha", "out_of_quota")),
                "expected turnstile + recaptcha inconclusive vendors, got {vendors:?}"
            );
            let md =
                std::fs::read_to_string(out.compare_dir.join("report.md")).expect("read report.md");
            assert!(md.contains("### Anti-Bot W8 Access Summary"));
            assert!(md.contains("turnstile"));
            assert!(md.contains("recaptcha"));
            assert_eq!(
                validate_adr0150_wording(&md, "compare/report.md"),
                Vec::new()
            );
        }

        /// Covers: story:2-20, story:2-22
        #[test]
        fn inconclusive_access_observations_keep_the_factual_report_without_rankings() {
            let mut fx = TwoScopeFixture::new();
            fx.write_review_state(&fx.spider_digest_v1, "2026-12-01", false);
            run_rung2_inconclusive_publish_check(&mut fx);
        }

        #[test]
        fn w8_antibot_e2e_rung1_compare_and_publish_with_rung2_inconclusive() {
            if resolve_canonical_chrome(None, None).is_err() {
                crate::skip_or_fail_missing_tool(
                    "W8 E2E Rung 1 compare + publish IT",
                    "no cached Chromium found",
                );
                return;
            }

            let mut fx = TwoScopeFixture::new();
            let ws_root = fx.tmp.path().join("w8-synthetic");
            let registry = ws_root.join("goodfetch-bench/competitors");
            // Register the real `collie` manifest (not a fake `collie-stealth-engine`
            // directory) so this E2E test exercises real `compare` W8 arm routing,
            // `spec.extra["w8_arm"]` + `w8_access_dimensions` wiring, and `standings`.
            let col_manifest = write_w8_stub_competitor(&registry, "collie", "0.2.0");
            let pw_manifest = write_w8_stub_competitor(&registry, "playwright", "1.64.1");
            let pup_manifest = write_w8_stub_competitor(&registry, "puppeteer", "24.10.0");

            let run_dir = fx.tmp.path().join("run-w8-rung1-live");
            std::fs::create_dir_all(&run_dir).expect("mkdir rung1");
            let ndjson_path = run_dir.join("trials.ndjson");
            let report_path = run_dir.join("report.json");

            {
                let run_git = super::super::git_at(&ws_root);
                run_git(&["init", "-q"]);
                run_git(&["config", "user.name", "Test Signer"]);
                run_git(&["config", "user.email", "test@example.com"]);
                run_git(&["add", "goodfetch-bench/competitors"]);
                run_git(&["commit", "-s", "-q", "-m", "Pin synthetic adapters"]);
            }
            let head_sha = goodfetch_bench::session::resolve_git_head_sha(&ws_root);
            let write_shipped_stub = |name: &str, pgo: bool| -> std::path::PathBuf {
                #[cfg(unix)]
                use std::os::unix::fs::PermissionsExt as _;
                let info = goodfetch_bench::compare::ShippedBinaryBuildInfo {
                    allocator: "mimalloc".to_owned(),
                    profile: "release".to_owned(),
                    pgo_corpus_sha256: pgo.then(|| {
                        goodfetch_bench::pgo::load_and_verify_pgo_manifest(
                            &goodfetch_bench::pgo::default_committed_pgo_dir(),
                        )
                        .expect("held-out profile")
                        .profdata_sha256
                    }),
                    symbol_ordering: pgo,
                    target_triple: goodfetch_bench::types::SHIPPED_LINUX_MUSL_TARGET.to_owned(),
                    commit_sha: head_sha.clone(),
                    tree_dirty: false,
                };
                let payload = serde_json::to_string(&info).expect("encode build info");
                let path = run_dir.join(name);
                let script = format!(
                    "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'goodfetch-collie 0.2.0'; exit 0; fi\nif [ \"$1\" = \"--build-info-json\" ]; then\n  printf '%s\\n' '{}'\n  exit 0\nfi\nexit 1\n",
                    payload.replace('\'', "'\\''")
                );
                std::fs::write(&path, script).expect("write stub shipped binary");
                #[cfg(unix)]
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod stub shipped binary");
                path
            };
            let base_bin = write_shipped_stub("collie-base-musl", false);
            let peak_bin = write_shipped_stub("collie-peak-musl", true);

            let cmp_req = CompareRequest {
                campaign: "release-0.2.0".to_owned(),
                tier: CampaignTier::Core,
                competitors: vec![
                    "collie-stealth-engine".to_owned(),
                    "playwright".to_owned(),
                    "stock-headful-chrome".to_owned(),
                    "puppeteer".to_owned(),
                ],
                exclude_competitors: Vec::new(),
                scenarios: vec![W8_SCENARIO_NAME.to_owned()],
                blocks: 12,
                warmup_iterations: 0,
                pages: 3,
                concurrency: 1,
                lifecycle: LifecycleKind::Cold,
                include_base_default: false,
                allow_dev_slot: false,
                quiet_cores: vec![0, 1],
                allow_invalidated_artifact: false,
                network_profile: NetworkLatencyProfile::None,
                netem: false,
                seed: 4675,
                trial_timeout: Duration::from_secs(30),
                redo_ledger: None,
                redo_reason: None,
                collie_ablation: None,
                online_config: None,
                base_bin: Some(base_bin),
                peak_bin: Some(peak_bin),
                registry_dir: Some(registry),
                workspace_root: Some(ws_root),
                proving_ground_bin: None,
                lock_path: Some(fx.tmp.path().join("w8-e2e.lock")),
                ndjson_out: Some(ndjson_path.clone()),
                json_out: Some(report_path),
                reproduction_command: "goodfetch-bench compare --scenarios w8-antibot".to_owned(),
            };

            let cmp_report = run_competitive_campaign_with_backend(&cmp_req, &LiveW8CompareBackend)
                .expect("live Rung 1 W8 compare succeeds");
            assert_eq!(cmp_report.standings, []);
            assert!(cmp_report.claims_manifest.is_none());
            let records =
                parse_ndjson(&std::fs::read_to_string(&ndjson_path).expect("read ndjson"))
                    .expect("parse trials.ndjson");
            assert_eq!(
                records.len(),
                144,
                "expected 3 axis pairs x 12 blocks x 4 arms = 144 trials"
            );

            // 1. Live Proving ground W8 witness verification on every arm.
            for rec in &records {
                assert!(rec.is_descriptive());
                let w8 = rec
                    .antibot_w8
                    .as_ref()
                    .expect("every W8 trial must record antibot_w8 evidence");
                assert!(w8.tasks_planned >= 3);
                assert!(
                    rec.same_work_ok,
                    "arm `{}` failed same_work_ok",
                    rec.key.arm
                );
                match rec.key.arm.as_str() {
                    "collie-stealth-engine" => {
                        assert!(rec.oracle_ok, "collie-stealth-engine failed oracle");
                        assert_eq!(rec.false_success_count, 0);
                        assert_eq!(w8.tasks_verified, w8.tasks_planned);
                        assert_eq!(w8.tasks_refuted, 0);
                    }
                    "playwright" | "stock-headful-chrome" => {
                        assert!(rec.oracle_ok, "{} failed oracle", rec.key.arm);
                        assert_eq!(rec.false_success_count, 0);
                        assert_eq!(w8.tasks_verified, w8.tasks_planned);
                        assert_eq!(w8.tasks_refuted, 0);
                    }
                    "puppeteer" => {
                        assert!(!rec.oracle_ok, "headless-UA puppeteer must fail oracle");
                        assert_eq!(rec.false_success_count, 1);
                        assert_eq!(w8.tasks_refuted, 1);
                    }
                    other => panic!("unexpected arm `{other}`"),
                }
            }
            // 2. Preserve the runner's raw evidence and pre-run plan unchanged.
            let cmp_commit = cmp_report.commit.clone();
            let preregistered: ClaimsManifest = serde_json::from_slice(
                &std::fs::read(run_dir.join("trials.claims.json")).expect("pre-run plan"),
            )
            .expect("claims json");
            assert_eq!(preregistered, ClaimsManifest::default());
            let calibration = load_builtin_calibrated();
            assert_eq!(
                cmp_report.publishable,
                calibration
                    .as_ref()
                    .is_ok_and(|cal| cal.blocks <= cmp_req.blocks)
            );

            fx.git.files.insert(
                (
                    cmp_commit.clone(),
                    "goodfetch-bench/competitors/collie/competitor.toml".to_owned(),
                ),
                col_manifest,
            );
            fx.git.files.insert(
                (
                    cmp_commit.clone(),
                    "goodfetch-bench/competitors/collie/pnpm-lock.yaml".to_owned(),
                ),
                "'collie@0.2.0':\n  version: 0.2.0\n".to_owned(),
            );
            let pw_digest = compute_config_digest_from_parts(&pw_manifest, &BTreeMap::new())
                .expect("pw digest");
            let pup_digest = compute_config_digest_from_parts(&pup_manifest, &BTreeMap::new())
                .expect("pup digest");
            fx.git
                .version_commits
                .insert("0.2.0".to_owned(), cmp_commit.clone());
            fx.git.files.insert(
                (
                    cmp_commit.clone(),
                    "goodfetch-bench/competitors/playwright/competitor.toml".to_owned(),
                ),
                pw_manifest,
            );
            fx.git.files.insert(
                (
                    cmp_commit.clone(),
                    "goodfetch-bench/competitors/playwright/pnpm-lock.yaml".to_owned(),
                ),
                "'playwright@1.64.1':\n  version: 1.64.1\n".to_owned(),
            );
            fx.git.files.insert(
                (
                    cmp_commit.clone(),
                    "goodfetch-bench/competitors/puppeteer/competitor.toml".to_owned(),
                ),
                pup_manifest,
            );
            fx.git.files.insert(
                (
                    cmp_commit,
                    "goodfetch-bench/competitors/puppeteer/pnpm-lock.yaml".to_owned(),
                ),
                "'puppeteer@24.10.0':\n  version: 24.10.0\n".to_owned(),
            );
            let reg_toml = format!(
                r#"
repository_public_date = "2026-12-01"

[[competitor]]
name = "playwright"
config_digest = "{pw_digest}"
announced_date = "2026-12-01"
maintainer_corrected = false

[[competitor]]
name = "puppeteer"
config_digest = "{pup_digest}"
announced_date = "2026-12-01"
maintainer_corrected = false
"#
            );
            write_review_windows(&fx.repo_root, &reg_toml);

            let mut pub_req = PublishRequest::new(run_dir, fx.repo_root.clone());
            pub_req.version = Some("0.2.0".to_owned());
            pub_req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
            let result = publish_run_with_git(&pub_req, &fx.git);
            if calibration.is_err() {
                assert!(matches!(result, Err(PublishError::Calibration(_))));
            } else if !cmp_report.publishable {
                assert!(matches!(result, Err(PublishError::NotPublishable { .. })));
            } else {
                let outcome = result.expect("publish calibrated Rung 1 W8 compare run");

                // 3. W8 outcomes are disclosed without generic speed or cost comparisons.
                assert_eq!(outcome.summary.standings, []);
                assert_eq!(outcome.summary.claims, []);
                assert_eq!(outcome.summary.holm_family_size, 0);
                assert_eq!(outcome.summary.best_rival_conclusions, []);
                assert_eq!(outcome.summary.pareto_frontier_conclusions, []);
                assert_eq!(outcome.summary.cells.len(), 12);
                assert!(outcome.summary.cells.iter().all(|cell| {
                    cell.views
                        .as_ref()
                        .is_some_and(goodfetch_bench::views::CellThreePlusOneViews::is_descriptive)
                }));

                // 4. Nutrition Label and ADR 0150 wording.
                let label = outcome
                    .summary
                    .nutrition_label
                    .as_ref()
                    .expect("nutrition_label");
                assert_eq!(label.antibot_w8_cells.len(), 12);
                assert!(
                    label
                        .antibot_w8_cells
                        .iter()
                        .any(|row| row.arm == "stock-headful-chrome"),
                    "expected published Nutrition Label W8 cell for stock-headful-chrome"
                );
                assert!(
                    label
                        .antibot_w8_cells
                        .iter()
                        .all(|row| row.summary.is_some() && row.factual_summary.is_some())
                );
                let md = std::fs::read_to_string(outcome.compare_dir.join("report.md"))
                    .expect("read compare/report.md");
                assert!(md.contains("### Anti-Bot W8 Access Summary"));
                assert!(md.contains("Goodfetch Collie"));
                assert_eq!(
                    validate_adr0150_wording(&md, "compare/report.md"),
                    Vec::new()
                );
            }

            // 5. Rung 2 inconclusive handling in publish_run_with_git.
            let reg_r2 = format!(
                r#"
repository_public_date = "2026-12-01"

[[competitor]]
name = "playwright"
config_digest = "{}"
announced_date = "2026-12-01"
maintainer_corrected = false
"#,
                fx.pw_digest
            );
            write_review_windows(&fx.repo_root, &reg_r2);
            run_rung2_inconclusive_publish_check(&mut fx);
        }
    }
}
