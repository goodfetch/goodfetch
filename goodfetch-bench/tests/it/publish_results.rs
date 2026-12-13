//! Hermetic integration tests for benchmark result and comparison report
//! publication (ADRs 0025, 0032, 0072, 0075, 0094, 0097; tickets #2452, #179).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use goodfetch_bench::calibration::{
    CalibrationConfigError, load_builtin_calibration, save_calibration_to_path,
};
use goodfetch_bench::compare::{
    COMPETITIVE_REPORT_SCHEMA_VERSION, CompetitiveReport, TargetsSummary,
};
use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use goodfetch_bench::identity::{HostIdentity, HostIdentityBuildParams, HostSystemMetadata};
use goodfetch_bench::publish::{
    BENCHMARKS_DOC_REL_PATH, ClaimDirection, GitInspector, HoldStatus, IsoDate, PublishError,
    PublishRequest, PublishVersion, PublishedCompareReport, PublishedSummary, PublishedVerdicts,
    REVIEW_WINDOWS_REL_PATH, ReleaseAssetManifest, SystemGitInspector,
    compute_config_digest_from_parts, publish_run_with_git, redact_trace_content, sha256_prefixed,
};
use goodfetch_bench::stats::{
    ClaimsManifest, MIN_EXPLORATORY_BLOCKS, PairedStatsConfig, PreRegisteredClaim,
    StandingComparison, StandingVerdict, compare_campaign_arms, wilson_ci95,
};
use goodfetch_bench::trial_schema::{
    InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, Layer3TrialRecord, PairingKey,
    RedoInvalidationReason, apply_interleaved_redo, serialize_ndjson,
};
use goodfetch_bench::types::{
    CoreIsolationMode, CpuUsage, ExecutionClass, HostCapabilities, MemorySample, Metric,
    NetworkShaperMode, OptimizationFlag, OptionalCapabilities, OptionalCapabilityState,
    PageCacheMode, PgoDisclosure, ProcessTreeUsage, TransparentHugePagesState,
};
use goodfetch_bench::views::{ComputeRateCard, build_views};

const VERSION_COMMIT: &str = "1111111111111111111111111111111111111111";
const HARNESS_FIX_COMMIT: &str = "2222222222222222222222222222222222222222";
const PRODUCT_CHANGE_COMMIT: &str = "3333333333333333333333333333333333333333";
const INTER_VERSION_COMMIT: &str = "4444444444444444444444444444444444444444";

#[derive(Default)]
struct FakeGitInspector {
    version_commits: BTreeMap<String, String>,
    diffs: BTreeMap<(String, String), Vec<String>>,
    main_commits: BTreeSet<String>,
    files: BTreeMap<(String, String), String>,
    dirty_files: Vec<String>,
}

impl FakeGitInspector {
    fn standard() -> Self {
        let mut git = Self::default();
        git.version_commits
            .insert("0.2.0".to_owned(), VERSION_COMMIT.to_owned());
        git.version_commits
            .insert("1.0.0".to_owned(), VERSION_COMMIT.to_owned());
        git.diffs.insert(
            (VERSION_COMMIT.to_owned(), HARNESS_FIX_COMMIT.to_owned()),
            vec!["goodfetch-bench/src/compare.rs".to_owned()],
        );
        git.diffs.insert(
            (VERSION_COMMIT.to_owned(), PRODUCT_CHANGE_COMMIT.to_owned()),
            vec![
                "goodfetch-bench/src/compare.rs".to_owned(),
                "crates/foxhound/goodfetch-foxhound/src/lib.rs".to_owned(),
            ],
        );
        git.main_commits.insert(VERSION_COMMIT.to_owned());
        git.main_commits.insert(INTER_VERSION_COMMIT.to_owned());
        git
    }

    fn with_file(mut self, commit: &str, rel_path: &str, contents: &str) -> Self {
        self.files.insert(
            (commit.to_owned(), rel_path.to_owned()),
            contents.to_owned(),
        );
        self
    }

    fn with_competitor(
        self,
        commit: &str,
        arm: &str,
        manifest_toml: &str,
        lockfile_name: &str,
        lockfile_contents: &str,
    ) -> Self {
        self.with_file(
            commit,
            &format!("goodfetch-bench/competitors/{arm}/competitor.toml"),
            manifest_toml,
        )
        .with_file(
            commit,
            &format!("goodfetch-bench/competitors/{arm}/{lockfile_name}"),
            lockfile_contents,
        )
    }
}

impl GitInspector for FakeGitInspector {
    fn version_commit(
        &self,
        _repo_root: &Path,
        version: &PublishVersion,
    ) -> Result<String, PublishError> {
        self.version_commits
            .get(version.as_str())
            .cloned()
            .ok_or_else(|| PublishError::GitError {
                detail: format!("unknown fake version tag v{version}"),
            })
    }

    fn diff_files(
        &self,
        _repo_root: &Path,
        from_commit: &str,
        to_commit: &str,
    ) -> Result<Vec<String>, PublishError> {
        Ok(self
            .diffs
            .get(&(from_commit.to_owned(), to_commit.to_owned()))
            .cloned()
            .unwrap_or_default())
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
        Ok(self.dirty_files.clone())
    }
}

fn spider_manifest(version: &str) -> String {
    format!(
        r#"name = "spider"
display_name = "Spider"
ecosystem = "rust"
tier = "core"
version = "{version}"
lockfile = "Cargo.lock"
license = "MIT"
homepage = "https://github.com/spider-rs/spider"
lifecycles = ["cold", "warm"]
"#
    )
}

fn crawlee_manifest(version: &str) -> String {
    format!(
        r#"name = "crawlee-js"
display_name = "Crawlee (JS)"
ecosystem = "node"
tier = "core"
version = "{version}"
lockfile = "pnpm-lock.yaml"
license = "Apache-2.0"
homepage = "https://crawlee.dev"
lifecycles = ["cold", "warm"]
"#
    )
}

fn sample_host(hardware: &str, execution_class: ExecutionClass) -> HostIdentity {
    let mut pinned = BTreeMap::new();
    pinned.insert("foxhound".to_owned(), "0.2.0".to_owned());
    pinned.insert("collie".to_owned(), "0.2.0".to_owned());
    pinned.insert("spider".to_owned(), "2.53.9".to_owned());
    pinned.insert("crawlee-js".to_owned(), "3.18.2".to_owned());

    let unavailable = || OptionalCapabilityState::Unavailable {
        reason: "synthetic test host".to_owned(),
    };
    HostIdentity::from_parts(
        HostSystemMetadata {
            hardware: hardware.to_owned(),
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
            hostname: Some("ccx53-publish-test".to_owned()),
            captured_at: Some("2026-12-10T18:00:00Z".to_owned()),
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
            execution_class,
            core_assignment: None,
            page_cache_mode: PageCacheMode::Warm,
            network_shaper_mode: NetworkShaperMode::ProvingGroundUserSpace,
            reproduction_command: "goodfetch-bench compare --tier core --blocks 5 --seed 4144"
                .to_owned(),
        },
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "synthetic Layer 3 trial factory parameterizes test scenarios cleanly"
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
    Layer3TrialRecord {
        schema_version: LAYER3_TRIAL_SCHEMA_VERSION.to_owned(),
        key: PairingKey {
            campaign: "release-0.2.0".to_owned(),
            product_version: product_version.to_owned(),
            commit: commit.to_owned(),
            run_id: "run-001".to_owned(),
            host_id: "hetzner-ccx53".to_owned(),
            workload_digest: format!("workload-{family}"),
            workload_size: None,
            allocator: None,
            settings_profile: None,
            compile_axis: CompileAxis::Peak,
            guarantee_axis: GuaranteeAxis::Matched,
            concurrency: 16,
            block,
            task: "site-1000".to_owned(),
            arm: arm.to_owned(),
            attempt_id: format!("{family}-{arm}-b{block}"),
        },
        family: family.to_owned(),
        product: arm.to_owned(),
        lifecycle: LifecycleKind::Warm,
        network_profile: goodfetch_bench::types::NetworkLatencyProfile::None,
        window_ms,
        wall_ms: window_ms,
        verified_results,
        false_success_count: 0,
        same_work_ok,
        oracle_ok: true,
        timed_out: false,
        failed_reason: None,
        usage: ProcessTreeUsage {
            cpu: Metric::Measured(CpuUsage {
                user_seconds: window_ms / 1000.0 * 0.8,
                system_seconds: window_ms / 1000.0 * 0.2,
            }),
            peak_memory_bytes: Metric::Measured(64 * 1024 * 1024),
            ram_gb_seconds: Metric::Measured(0.05),
            memory_samples: 10,
            memory_sample: MemorySample::not_applicable(),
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
        witness_eligibility: goodfetch_bench::types::WitnessEligibility::Eligible,
        rendered_lifetime: None,
        action_witness: None,
        provenance: None,
    }
}

fn manifest_from_fixture_standings(
    standings: &[StandingComparison],
    trials: &[Layer3TrialRecord],
) -> ClaimsManifest {
    let claims = standings
        .iter()
        .map(|st| PreRegisteredClaim {
            id: None,
            candidate_arm: st.candidate_arm.clone(),
            rival_arm: st.rival_arm.clone(),
            family: st.family.clone(),
            compile_axis: st.compile_axis,
            guarantee_axis: st.guarantee_axis,
            concurrency: st.concurrency,
            primary_metric: st.primary_metric,
            workload_size: st.workload_size,
            workload_digest: Some(st.workload_digest.clone()),
            lifecycle: Some(st.lifecycle),
            host_hard_hash: Some(st.host_hard_hash.clone()),
            settings_profile: st.settings_profile.clone(),
            candidate_allocator: st.candidate_allocator.clone(),
            rival_allocator: st.rival_allocator.clone(),
            candidate_build: None,
            rival_build: None,
        })
        .collect();
    let mut planned_set = BTreeSet::new();
    for t in trials.iter().filter(|t| t.is_active()) {
        planned_set.insert(t.planned_block_join_key());
    }
    ClaimsManifest {
        claims,
        planned_blocks: planned_set.into_iter().collect(),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "synthetic run fixture populates CompetitiveReport, NDJSON trials, and calibrated calibration.toml"
)]
fn build_synthetic_run(
    run_dir: &Path,
    commit: &str,
    blocks: u32,
    host: HostIdentity,
    same_work_ok: bool,
) -> (CompetitiveReport, Vec<Layer3TrialRecord>) {
    let mut trials = Vec::new();
    for b in 0..blocks {
        // Foxhound ahead of spider on `raw` (lower window_ms => higher verified/s).
        trials.push(make_trial(
            commit,
            "raw",
            "foxhound",
            "0.2.0",
            b,
            400.0 + f64::from(b),
            1000,
            same_work_ok,
        ));
        trials.push(make_trial(
            commit,
            "raw",
            "spider",
            "2.53.9",
            b,
            900.0 + f64::from(b),
            1000,
            true,
        ));
        // Foxhound behind crawlee-js on `polite` (loss) to verify losses are published too.
        trials.push(make_trial(
            commit,
            "polite",
            "foxhound",
            "0.2.0",
            b,
            1200.0 + f64::from(b),
            1000,
            true,
        ));
        trials.push(make_trial(
            commit,
            "polite",
            "crawlee-js",
            "3.18.2",
            b,
            500.0 + f64::from(b),
            1000,
            true,
        ));
        // Collie inconclusive vs crawlee-js on `browser` (alternating blocks).
        let collie_ms = if b % 2 == 0 { 400.0 } else { 1400.0 };
        let rival_ms = if b % 2 == 0 { 1400.0 } else { 400.0 };
        trials.push(make_trial(
            commit, "browser", "collie", "0.2.0", b, collie_ms, 100, true,
        ));
        trials.push(make_trial(
            commit,
            "browser",
            "crawlee-js",
            "3.18.2",
            b,
            rival_ms,
            100,
            true,
        ));
    }

    let rate_card = ComputeRateCard::default_public();
    let views = build_views(&trials, &rate_card).expect("build views");
    let standings = compare_campaign_arms(
        &trials,
        &["foxhound", "collie"],
        &PairedStatsConfig::confirmatory("foxhound"),
    );

    let manifest = manifest_from_fixture_standings(&standings, &trials);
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

    std::fs::create_dir_all(run_dir).expect("mkdir run_dir");
    std::fs::write(
        run_dir.join("report.json"),
        serde_json::to_string_pretty(&report).expect("serialize report"),
    )
    .expect("write report.json");
    std::fs::write(
        run_dir.join("claims-manifest.json"),
        serde_json::to_string_pretty(&manifest).expect("serialize claims-manifest"),
    )
    .expect("write claims-manifest.json");
    std::fs::write(
        run_dir.join("trials.ndjson"),
        serialize_ndjson(&trials).expect("serialize trials"),
    )
    .expect("write trials.ndjson");
    let mut cal = load_builtin_calibration();
    cal.calibrated = true;
    "synthetic-ccx53-calibrated".clone_into(&mut cal.source);
    save_calibration_to_path(&run_dir.join("calibration.toml"), &cal)
        .expect("write calibrated calibration.toml");

    (report, trials)
}

fn setup_repo_competitors(
    repo_root: &Path,
    git: FakeGitInspector,
    commit: &str,
) -> FakeGitInspector {
    let spider_toml = spider_manifest("2.53.9");
    let spider_lock = "[[package]]\nname = \"spider\"\nversion = \"2.53.9\"\n";
    let crawlee_toml = crawlee_manifest("3.18.2");
    let crawlee_lock = "packages:\n  '@crawlee/cheerio@3.18.2':\n    version: 3.18.2\n";

    let spider_dir = repo_root.join("goodfetch-bench/competitors/spider");
    std::fs::create_dir_all(&spider_dir).expect("mkdir spider");
    std::fs::write(spider_dir.join("competitor.toml"), &spider_toml).expect("write spider toml");
    std::fs::write(spider_dir.join("Cargo.lock"), spider_lock).expect("write spider lock");
    std::fs::write(spider_dir.join("adapter.rs"), "fn main() {}\n").expect("write spider src");

    let crawlee_dir = repo_root.join("goodfetch-bench/competitors/crawlee-js");
    std::fs::create_dir_all(&crawlee_dir).expect("mkdir crawlee");
    std::fs::write(crawlee_dir.join("competitor.toml"), &crawlee_toml).expect("write crawlee toml");
    std::fs::write(crawlee_dir.join("pnpm-lock.yaml"), crawlee_lock).expect("write crawlee lock");
    std::fs::write(crawlee_dir.join("adapter.mjs"), "console.log('ok');\n")
        .expect("write crawlee src");

    git.with_competitor(commit, "spider", &spider_toml, "Cargo.lock", spider_lock)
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
        publish_run_with_git(&req, &git).expect_err("fewer than 5 blocks must fail"),
        PublishError::InsufficientTrials {
            found_blocks: 3,
            required_blocks: MIN_EXPLORATORY_BLOCKS,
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
            r#"repository_public_date = "2026-12-01"
[[competitor]]
name = "spider"
config_digest = "{digest_v1}"
announced_date = "2026-11-25"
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

    // Re-running on 2026-12-15 fills spider from the same run; maintainer_corrected skips re-hold.
    let crawlee_digest = compute_config_digest_from_parts(
        &crawlee_manifest("3.18.2"),
        &BTreeMap::from([("adapter.mjs".to_owned(), b"console.log('ok');\n".to_vec())]),
    )
    .expect("crawlee digest");
    write_review_windows(
        &repo_root,
        &format!(
            r#"repository_public_date = "2026-12-01"
[[competitor]]
name = "spider"
config_digest = "{digest_v1}"
announced_date = "2026-11-25"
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

    let mut spider_files = BTreeMap::new();
    spider_files.insert("adapter.rs".to_owned(), b"fn main() {}\n".to_vec());
    let spider_digest = compute_config_digest_from_parts(&spider_manifest("2.53.9"), &spider_files)
        .expect("digest");
    let mut crawlee_files = BTreeMap::new();
    crawlee_files.insert("adapter.mjs".to_owned(), b"console.log('ok');\n".to_vec());
    let crawlee_digest =
        compute_config_digest_from_parts(&crawlee_manifest("3.18.2"), &crawlee_files)
            .expect("digest");

    write_review_windows(
        &repo_root,
        &format!(
            r#"[[competitor]]
name = "spider"
config_digest = "{spider_digest}"
announced_date = "2026-11-01"

[[competitor]]
name = "crawlee-js"
config_digest = "{crawlee_digest}"
announced_date = "2026-11-01"
"#
        ),
    );

    let mut req = PublishRequest::new(run_dir, repo_root.clone());
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    let outcome = publish_run_with_git(&req, &git).expect("publish whole run");

    // Whole run: every cell written, nothing omitted.
    assert_eq!(outcome.summary.cells.len(), raw_report.views.len());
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

#[test]
fn system_git_inspector_verifies_real_tags_harness_diff_and_main_ancestry() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_root = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    let run_git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .current_dir(&repo_root)
            .args(args)
            .output()
            .expect("invoke git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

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
            claim.id.ends_with("-c16"),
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
    let bad_lock_git = FakeGitInspector::standard()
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

    let run_git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .current_dir(&repo_root)
            .args(args)
            .output()
            .expect("invoke git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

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
    let spider_digest = compute_config_digest_from_parts(
        &spider_manifest("2.53.9"),
        &BTreeMap::from([("adapter.rs".to_owned(), b"fn main() {}\n".to_vec())]),
    )
    .expect("spider digest");
    let crawlee_digest = compute_config_digest_from_parts(
        &crawlee_manifest("3.18.2"),
        &BTreeMap::from([("adapter.mjs".to_owned(), b"console.log('ok');\n".to_vec())]),
    )
    .expect("crawlee digest");
    write_review_windows(
        repo_root,
        &format!(
            r#"[[competitor]]
name = "spider"
config_digest = "{spider_digest}"
announced_date = "2026-11-01"

[[competitor]]
name = "crawlee-js"
config_digest = "{crawlee_digest}"
announced_date = "2026-11-01"
"#
        ),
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

fn write_variant_arm_run(run_dir: &Path) {
    let mut trials = Vec::new();
    for b in 0..5u32 {
        for (arm, ver, base_ms) in [
            ("collie", "0.2.0", 300.0),
            ("collie-guard-off", "0.2.0", 260.0),
            ("playwright-guard-off", "1.52.0", 520.0),
            ("puppeteer", "25.17.0", 610.0),
            ("stagehand", "4.4.0", 720.0),
        ] {
            trials.push(make_trial(
                VERSION_COMMIT,
                "collie",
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
        .insert("playwright".to_owned(), "1.52.0".to_owned());
    host.soft
        .pinned_versions
        .insert("puppeteer".to_owned(), "25.17.0".to_owned());
    host.soft
        .pinned_versions
        .insert("stagehand".to_owned(), "4.4.0".to_owned());

    let rate_card = ComputeRateCard::default_public();
    let views = build_views(&trials, &rate_card).expect("build views");
    let standings = compare_campaign_arms(
        &trials,
        &["collie", "collie-guard-off"],
        &PairedStatsConfig::confirmatory("collie"),
    );
    let manifest = manifest_from_fixture_standings(&standings, &trials);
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
        standings,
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

    std::fs::create_dir_all(run_dir).expect("mkdir run_dir");
    std::fs::write(
        run_dir.join("report.json"),
        serde_json::to_string_pretty(&report).expect("serialize report"),
    )
    .expect("write report.json");
    std::fs::write(
        run_dir.join("claims-manifest.json"),
        serde_json::to_string_pretty(&manifest).expect("serialize claims-manifest"),
    )
    .expect("write claims-manifest.json");
    std::fs::write(
        run_dir.join("trials.ndjson"),
        serialize_ndjson(&trials).expect("serialize trials"),
    )
    .expect("write trials.ndjson");
    let mut cal = load_builtin_calibration();
    cal.calibrated = true;
    "synthetic-ccx53-calibrated".clone_into(&mut cal.source);
    save_calibration_to_path(&run_dir.join("calibration.toml"), &cal)
        .expect("write calibrated calibration.toml");
}

#[test]
fn variant_arms_resolve_manifests_and_licenses_cleanly() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo_root = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    std::fs::create_dir_all(&repo_root).expect("mkdir repo");

    let git = setup_variant_arm_git();
    write_variant_arm_run(&run_dir);

    let mut req = PublishRequest::new(run_dir, repo_root);
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    let outcome =
        publish_run_with_git(&req, &git).expect("variant arms must publish without path errors");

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
    let expected_standings = compare_campaign_arms(
        &trials,
        &["foxhound", "collie"],
        &PairedStatsConfig::confirmatory("foxhound"),
    );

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

    let run_git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .current_dir(&repo_root)
            .args(args)
            .output()
            .expect("invoke git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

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
    let (_, mut merged) = build_synthetic_run(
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
        let batch = vec![
            make_trial(
                VERSION_COMMIT,
                "raw",
                "foxhound",
                "0.2.0",
                block,
                fh_ms,
                1000,
                true,
            ),
            make_trial(
                VERSION_COMMIT,
                "raw",
                "spider",
                "2.53.9",
                block,
                sp_ms,
                1000,
                true,
            ),
        ];
        merged = apply_interleaved_redo(&merged, &batch, ts, seed, Some(reason))
            .expect("apply interleaved redo");
    }

    std::fs::write(
        run_dir.join("trials.ndjson"),
        serialize_ndjson(&merged).expect("serialize merged trials"),
    )
    .expect("write merged trials.ndjson");

    let mut req = PublishRequest::new(run_dir, repo_root);
    req.version = Some("0.2.0".to_owned());
    req.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
    let outcome = publish_run_with_git(&req, &git).expect("publish with interleaved --redo");

    let redo = &outcome.summary.redo_disclosure;
    assert_eq!(redo.total_redo_blocks, 3);
    assert_eq!(redo.total_redo_trials, 6);
    assert_eq!(redo.archived_trials, 6);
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
    // - raw/foxhound fails 1/6 (<= 20% -> Lachin ordinal worst-rank);
    // - polite/foxhound fails 2/6 (> 20% -> Unreliable) and polite/crawlee-js fails 1/6.
    for trial in &mut trials {
        if (trial.family == "raw" && trial.key.arm == "foxhound" && trial.key.block == 0)
            || (trial.family == "polite" && trial.key.arm == "foxhound" && trial.key.block < 2)
            || (trial.family == "polite" && trial.key.arm == "crawlee-js" && trial.key.block == 5)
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
        .find(|c| c.family == "raw" && c.arm == "foxhound")
        .expect("raw foxhound cell");
    let raw_fh_views = raw_fh.views.as_ref().expect("published raw foxhound views");
    assert_eq!(raw_fh_views.blocks_total, 6);
    assert_eq!(raw_fh_views.blocks_completed, 5);
    assert!((raw_fh_views.completion_rate - (5.0 / 6.0)).abs() < 1e-12);
    assert_eq!(raw_fh.completion_ci95, wilson_ci95(5, 6));

    let raw_row = outcome
        .summary
        .standings
        .iter()
        .find(|s| s.family == "raw" && s.candidate_arm == "foxhound" && s.rival_arm == "spider")
        .expect("raw foxhound vs spider standing");
    assert_eq!(raw_row.ordinal_worst_rank_applied, Some(true));
    let raw_st = raw_row.standing.as_ref().expect("published raw standing");
    assert_eq!(raw_st.candidate_blocks_ok, 5);
    assert_eq!(raw_st.rival_blocks_ok, 6);
    assert_eq!(raw_st.candidate_completion_ci95, wilson_ci95(5, 6));
    assert_eq!(raw_st.rival_completion_ci95, wilson_ci95(6, 6));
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
    assert_eq!(polite_row.ordinal_worst_rank_applied, Some(true));
    let polite_st = polite_row.standing.as_ref().expect("polite standing");
    assert_eq!(polite_st.verdict, StandingVerdict::Unreliable);
    assert_eq!(polite_st.candidate_completion_ci95, wilson_ci95(4, 6));
    assert_eq!(polite_st.rival_completion_ci95, wilson_ci95(5, 6));

    let report_md =
        std::fs::read_to_string(outcome.compare_dir.join("report.md")).expect("read report.md");
    assert!(report_md.contains("Wilson 95% CI"));
    assert!(report_md.contains("ordinal worst-rank"));
    assert!(report_md.contains("83.3%"));
    assert!(report_md.contains("unreliable"));
}

fn write_dedicated_puppeteer_stagehand_run(run_dir: &Path, commit: &str) {
    let mut trials = Vec::new();
    for b in 0..5u32 {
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
    std::fs::create_dir_all(run_dir).expect("mkdir run");
    std::fs::write(
        run_dir.join("report.json"),
        serde_json::to_string_pretty(&report).expect("ser report"),
    )
    .expect("write report.json");
    std::fs::write(
        run_dir.join("claims-manifest.json"),
        serde_json::to_string_pretty(&manifest).expect("ser claims-manifest"),
    )
    .expect("write claims-manifest.json");
    std::fs::write(
        run_dir.join("trials.ndjson"),
        serialize_ndjson(&trials).expect("ser trials"),
    )
    .expect("write trials.ndjson");
    let mut cal = load_builtin_calibration();
    cal.calibrated = true;
    "synthetic-ccx53-calibrated".clone_into(&mut cal.source);
    save_calibration_to_path(&run_dir.join("calibration.toml"), &cal)
        .expect("write calibration.toml");
}

fn dedicated_puppeteer_stagehand_files() -> Vec<(&'static str, &'static str)> {
    let collie_toml = r#"name = "collie"
display_name = "Goodfetch Collie"
ecosystem = "rust"
tier = "core"
version = "0.2.0"
lockfile = "stdlib"
license = "Apache-2.0"
lifecycles = ["cold", "warm"]
"#;
    let puppeteer_toml = r#"name = "puppeteer"
display_name = "Puppeteer"
ecosystem = "node"
tier = "full"
version = "25.17.0"
lockfile = "../puppeteer-stagehand/pnpm-lock.yaml"
license = "Apache-2.0"
homepage = "https://pptr.dev"
lifecycles = ["cold", "warm"]
"#;
    let stagehand_toml = r#"name = "stagehand"
display_name = "Stagehand"
ecosystem = "node"
tier = "full"
version = "4.4.0"
lockfile = "../puppeteer-stagehand/pnpm-lock.yaml"
license = "MIT"
homepage = "https://github.com/browserbase/stagehand"
lifecycles = ["cold", "warm"]
"#;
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
    write_dedicated_puppeteer_stagehand_run(&fake_run, VERSION_COMMIT);
    let mut fake_git = FakeGitInspector::standard();
    for &(rel, contents) in &files {
        fake_git = fake_git.with_file(VERSION_COMMIT, rel, contents);
    }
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

    let run_git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .current_dir(&real_repo)
            .args(args)
            .output()
            .expect("invoke git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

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

    write_dedicated_puppeteer_stagehand_run(&real_run, &commit);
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

mod review_deferral_and_dual_editions_4791 {
    use super::*;
    use goodfetch_bench::publish::{
        DependentConclusionStatus, ReviewWindowEntry, ReviewWindowsRegistry,
    };

    #[test]
    fn correction_inherits_remaining_initial_and_later_14_day_review_wait() {
        let initial_public = IsoDate::parse("2026-12-01").expect("date");
        let reg = ReviewWindowsRegistry {
            repository_public_date: Some(initial_public),
            competitors: vec![
                // Documented correction during initial 14-day wait (2026-12-01..2026-12-15):
                // must inherit remaining wait until 2026-12-15, never publish early on 2026-12-10.
                ReviewWindowEntry {
                    name: "spider".to_owned(),
                    config_digest: "sha256:spider-v1".to_owned(),
                    announced_date: Some(IsoDate::parse("2026-12-05").expect("date")),
                    announcement_url: None,
                    maintainer_corrected: true,
                    inherited_window_start: None,
                },
                // Later config review started 2026-12-20 (closes 2027-01-03); maintainer correction
                // submitted 2026-12-25 inherits remaining wait until 2027-01-03 (no new 14-day reset).
                ReviewWindowEntry {
                    name: "crawlee-js".to_owned(),
                    config_digest: "sha256:crawlee-v2-fixed".to_owned(),
                    announced_date: Some(IsoDate::parse("2026-12-25").expect("date")),
                    announcement_url: None,
                    maintainer_corrected: true,
                    inherited_window_start: Some(IsoDate::parse("2026-12-20").expect("date")),
                },
            ],
        };

        assert_eq!(
            reg.evaluate(
                "spider",
                "sha256:spider-v1",
                IsoDate::parse("2026-12-10").expect("date"),
            ),
            HoldStatus::HeldUntil {
                until: IsoDate::parse("2026-12-15").expect("date"),
            },
            "correction during initial 14-day window must inherit remaining wait"
        );
        assert_eq!(
            reg.evaluate(
                "spider",
                "sha256:spider-v1",
                IsoDate::parse("2026-12-15").expect("date"),
            ),
            HoldStatus::Published
        );

        assert_eq!(
            reg.evaluate(
                "crawlee-js",
                "sha256:crawlee-v2-fixed",
                IsoDate::parse("2026-12-28").expect("date"),
            ),
            HoldStatus::HeldUntil {
                until: IsoDate::parse("2027-01-03").expect("date"),
            },
            "correction during later config review must inherit remaining wait from inherited_window_start"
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

    #[expect(
        clippy::too_many_lines,
        reason = "replays held rival, unaffected scope, Holm family invariance, disclosure recomputation, and dual dated editions end-to-end"
    )]
    #[test]
    fn later_review_defers_dependent_best_rival_and_frontier_preserves_holm_and_retains_both_dated_editions()
     {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_root = tmp.path().join("repo");
        std::fs::create_dir_all(&repo_root).expect("mkdir repo");

        // Build a run with TWO scopes:
        // - `raw` (`foxhound`, `spider`, `crawlee-js`): spider will be held during later config review.
        // - `browser` (`collie`, `playwright`): unaffected by spider's hold.
        let mut git =
            setup_repo_competitors(&repo_root, FakeGitInspector::standard(), VERSION_COMMIT);
        let pw_manifest = r#"name = "playwright"
version = "1.64.1"
lockfile = "pnpm-lock.yaml"
"#;
        let pw_lock = "'playwright@1.64.1':\n  version: 1.64.1\n";
        git = git
            .with_competitor(
                VERSION_COMMIT,
                "playwright",
                pw_manifest,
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
                pw_manifest,
                "pnpm-lock.yaml",
                pw_lock,
            )
            .with_file(
                HARNESS_FIX_COMMIT,
                "goodfetch-bench/competitors/playwright/adapter.mjs",
                "console.log('pw');\n",
            );

        let build_two_scope_run = |run_dir: &Path, commit: &str| {
            std::fs::create_dir_all(run_dir).expect("mkdir run");
            let mut host = sample_host("Hetzner CCX53", ExecutionClass::StrictExclusive);
            host.soft
                .pinned_versions
                .insert("playwright".to_owned(), "1.64.1".to_owned());

            let mut trials = Vec::new();
            let mut planned_blocks = Vec::new();
            let blocks = 12u32;
            for b in 0..blocks {
                let jitter = f64::from(b % 3) * 0.4;
                let fox = make_trial(
                    commit,
                    "raw",
                    "foxhound",
                    "0.2.0",
                    b,
                    100.0 + jitter,
                    100,
                    true,
                );
                let spi = make_trial(
                    commit,
                    "raw",
                    "spider",
                    "2.53.9",
                    b,
                    130.0 + jitter,
                    100,
                    true,
                );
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
                trials.push(fox);
                trials.push(spi);
                trials.push(crw);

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
                trials.push(col);
                trials.push(pw);
            }

            let manifest = ClaimsManifest {
                claims: vec![
                    PreRegisteredClaim {
                        id: Some("raw-foxhound-vs-spider".to_owned()),
                        candidate_arm: "foxhound".to_owned(),
                        rival_arm: "spider".to_owned(),
                        family: "raw".to_owned(),
                        compile_axis: CompileAxis::Peak,
                        guarantee_axis: GuaranteeAxis::Matched,
                        concurrency: 16,
                        primary_metric:
                            goodfetch_bench::stats::PrimaryMetric::ThroughputVerifiedPerSec,
                        workload_size: None,
                        workload_digest: Some("workload-raw".to_owned()),
                        lifecycle: Some(LifecycleKind::Warm),
                        host_hard_hash: Some("hetzner-ccx53".to_owned()),
                        settings_profile: None,
                        candidate_allocator: None,
                        rival_allocator: None,
                        candidate_build: None,
                        rival_build: None,
                    },
                    PreRegisteredClaim {
                        id: Some("raw-foxhound-vs-crawlee".to_owned()),
                        candidate_arm: "foxhound".to_owned(),
                        rival_arm: "crawlee-js".to_owned(),
                        family: "raw".to_owned(),
                        compile_axis: CompileAxis::Peak,
                        guarantee_axis: GuaranteeAxis::Matched,
                        concurrency: 16,
                        primary_metric:
                            goodfetch_bench::stats::PrimaryMetric::ThroughputVerifiedPerSec,
                        workload_size: None,
                        workload_digest: Some("workload-raw".to_owned()),
                        lifecycle: Some(LifecycleKind::Warm),
                        host_hard_hash: Some("hetzner-ccx53".to_owned()),
                        settings_profile: None,
                        candidate_allocator: None,
                        rival_allocator: None,
                        candidate_build: None,
                        rival_build: None,
                    },
                    PreRegisteredClaim {
                        id: Some("browser-collie-vs-playwright".to_owned()),
                        candidate_arm: "collie".to_owned(),
                        rival_arm: "playwright".to_owned(),
                        family: "browser".to_owned(),
                        compile_axis: CompileAxis::Peak,
                        guarantee_axis: GuaranteeAxis::Matched,
                        concurrency: 16,
                        primary_metric:
                            goodfetch_bench::stats::PrimaryMetric::ThroughputVerifiedPerSec,
                        workload_size: None,
                        workload_digest: Some("workload-browser".to_owned()),
                        lifecycle: Some(LifecycleKind::Warm),
                        host_hard_hash: Some("hetzner-ccx53".to_owned()),
                        settings_profile: None,
                        candidate_allocator: None,
                        rival_allocator: None,
                        candidate_build: None,
                        rival_build: None,
                    },
                ],
                planned_blocks,
            };

            let rate_card = ComputeRateCard::default_public();
            let views = build_views(&trials, &rate_card).expect("views");
            let report = CompetitiveReport {
                schema_version: COMPETITIVE_REPORT_SCHEMA_VERSION.to_owned(),
                campaign: "release-0.2.0".to_owned(),
                commit: commit.to_owned(),
                execution_class: ExecutionClass::StrictExclusive,
                publishable: true,
                host,
                axes: vec![(CompileAxis::Peak, GuaranteeAxis::Matched)],
                rate_card,
                views,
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
                serde_json::to_string_pretty(&report).expect("json"),
            )
            .expect("write report");
            std::fs::write(
                run_dir.join("trials.ndjson"),
                serialize_ndjson(&trials).expect("ndjson"),
            )
            .expect("write trials");
            std::fs::write(
                run_dir.join("claims-manifest.json"),
                serde_json::to_string_pretty(&manifest).expect("manifest json"),
            )
            .expect("write claims-manifest");
            let mut cal = load_builtin_calibration();
            cal.calibrated = true;
            cal.blocks = 12;
            cal.source = "ccx53-test".to_owned();
            save_calibration_to_path(&run_dir.join("calibration.toml"), &cal).expect("write cal");
        };

        let spider_digest_v1 = compute_config_digest_from_parts(
            &spider_manifest("2.53.9"),
            &BTreeMap::from([("adapter.rs".to_owned(), b"fn main() {}\n".to_vec())]),
        )
        .expect("spider v1 digest");
        let spider_digest_fixed = compute_config_digest_from_parts(
            &spider_manifest("2.53.9"),
            &BTreeMap::from([(
                "adapter.rs".to_owned(),
                b"fn main() { /* corrected */ }\n".to_vec(),
            )]),
        )
        .expect("spider fixed digest");
        let crawlee_digest = compute_config_digest_from_parts(
            &crawlee_manifest("3.18.2"),
            &BTreeMap::from([("adapter.mjs".to_owned(), b"console.log('ok');\n".to_vec())]),
        )
        .expect("crawlee digest");
        let pw_digest = compute_config_digest_from_parts(
            pw_manifest,
            &BTreeMap::from([("adapter.mjs".to_owned(), b"console.log('pw');\n".to_vec())]),
        )
        .expect("pw digest");

        // Edition 1 (2026-12-20): initial 14-day window (public 2026-12-01 -> 2026-12-15) has elapsed,
        // crawlee-js & playwright are published, spider's config changed on 2026-12-18 (held until 2027-01-01).
        write_review_windows(
            &repo_root,
            &format!(
                r#"repository_public_date = "2026-12-01"
[[competitor]]
name = "spider"
config_digest = "{spider_digest_v1}"
announced_date = "2026-12-18"
maintainer_corrected = false

[[competitor]]
name = "crawlee-js"
config_digest = "{crawlee_digest}"
announced_date = "2026-12-01"
maintainer_corrected = false

[[competitor]]
name = "playwright"
config_digest = "{pw_digest}"
announced_date = "2026-12-01"
maintainer_corrected = false
"#
            ),
        );

        let run1_dir = tmp.path().join("run1");
        build_two_scope_run(&run1_dir, VERSION_COMMIT);
        let mut req1 = PublishRequest::new(run1_dir, repo_root.clone());
        req1.version = Some("0.2.0".to_owned());
        req1.publish_date = Some(IsoDate::parse("2026-12-20").expect("date"));
        let ed1 = publish_run_with_git(&req1, &git).expect("publish edition 1 with held spider");

        // Full preregistered family size = 3 kept for ONE Holm adjustment.
        assert_eq!(ed1.summary.holm_family_size, 3);
        let ed1_crawlee_standing = ed1
            .summary
            .standings
            .iter()
            .find(|s| s.rival_arm == "crawlee-js")
            .expect("crawlee standing")
            .standing
            .as_ref()
            .expect("unaffected crawlee standing must be published");
        let ed1_crawlee_adj_p = ed1_crawlee_standing.adjusted_p_value.expect("adj_p");

        // Held spider row retained with status, figures withheld.
        let ed1_spider_cell = ed1
            .summary
            .cells
            .iter()
            .find(|c| c.arm == "spider")
            .expect("spider row retained");
        assert!(ed1_spider_cell.hold_status.is_held());
        assert!(ed1_spider_cell.views.is_none());

        // Dependent `raw` best-rival and Pareto frontier DEFERRED naming `spider`;
        // unaffected `browser` best-rival and Pareto frontier PUBLISHED.
        let ed1_raw_best = ed1
            .summary
            .best_rival_conclusions
            .iter()
            .find(|c| c.family == "raw")
            .expect("raw best-rival entry");
        assert!(
            matches!(
                &ed1_raw_best.status,
                DependentConclusionStatus::Deferred { held_arms, .. } if held_arms == &vec!["spider".to_owned()]
            ),
            "raw best-rival must be deferred due to held spider: {:?}",
            ed1_raw_best.status
        );
        assert!(ed1_raw_best.best_rival_arm.is_none());

        let ed1_raw_frontier = ed1
            .summary
            .pareto_frontier_conclusions
            .iter()
            .find(|c| c.family == "raw")
            .expect("raw frontier entry");
        assert!(
            matches!(
                &ed1_raw_frontier.status,
                DependentConclusionStatus::Deferred { held_arms, .. } if held_arms == &vec!["spider".to_owned()]
            ),
            "raw Pareto frontier must be deferred due to held spider: {:?}",
            ed1_raw_frontier.status
        );
        assert_eq!(ed1_raw_frontier.frontier_arms, Vec::<String>::new());

        let ed1_browser_best = ed1
            .summary
            .best_rival_conclusions
            .iter()
            .find(|c| c.family == "browser")
            .expect("browser best-rival entry");
        assert_eq!(
            ed1_browser_best.status,
            DependentConclusionStatus::Published
        );
        assert_eq!(
            ed1_browser_best.best_rival_arm.as_deref(),
            Some("playwright")
        );

        let ed1_browser_frontier = ed1
            .summary
            .pareto_frontier_conclusions
            .iter()
            .find(|c| c.family == "browser")
            .expect("browser frontier entry");
        assert_eq!(
            ed1_browser_frontier.status,
            DependentConclusionStatus::Published
        );
        assert!(
            !ed1_browser_frontier.frontier_arms.is_empty(),
            "unaffected browser frontier must be published"
        );

        // Edition 2 (2027-01-02): spider disclosed after maintainer correction on HARNESS_FIX_COMMIT.
        write_review_windows(
            &repo_root,
            &format!(
                r#"repository_public_date = "2026-12-01"
[[competitor]]
name = "spider"
config_digest = "{spider_digest_fixed}"
announced_date = "2026-12-22"
maintainer_corrected = true
inherited_window_start = "2026-12-18"

[[competitor]]
name = "crawlee-js"
config_digest = "{crawlee_digest}"
announced_date = "2026-12-01"
maintainer_corrected = false

[[competitor]]
name = "playwright"
config_digest = "{pw_digest}"
announced_date = "2026-12-01"
maintainer_corrected = false
"#
            ),
        );

        let run2_dir = tmp.path().join("run2");
        build_two_scope_run(&run2_dir, HARNESS_FIX_COMMIT);
        let mut req2 = PublishRequest::new(run2_dir, repo_root.clone());
        req2.version = Some("0.2.0".to_owned());
        req2.publish_date = Some(IsoDate::parse("2027-01-02").expect("date"));
        req2.correction_link = Some("https://github.com/goodfetch/goodfetch/pull/9998".to_owned());
        let ed2 = publish_run_with_git(&req2, &git)
            .expect("publish dated correction edition after disclosure");

        // Recomputed conclusions now PUBLISHED for `raw` (spider beats crawlee-js as best rival).
        assert_eq!(ed2.summary.holm_family_size, 3);
        let ed2_crawlee_adj_p = ed2
            .summary
            .standings
            .iter()
            .find(|s| s.rival_arm == "crawlee-js")
            .expect("crawlee standing")
            .standing
            .as_ref()
            .expect("published")
            .adjusted_p_value
            .expect("adj_p");
        assert!(
            (ed1_crawlee_adj_p - ed2_crawlee_adj_p).abs() < 1e-12,
            "holding vs disclosing spider must NEVER change Holm adjusted p-value of unaffected claim: {ed1_crawlee_adj_p} vs {ed2_crawlee_adj_p}"
        );

        let ed2_raw_best = ed2
            .summary
            .best_rival_conclusions
            .iter()
            .find(|c| c.family == "raw")
            .expect("raw best-rival");
        assert_eq!(ed2_raw_best.status, DependentConclusionStatus::Published);
        assert_eq!(ed2_raw_best.best_rival_arm.as_deref(), Some("spider"));

        let ed2_raw_frontier = ed2
            .summary
            .pareto_frontier_conclusions
            .iter()
            .find(|c| c.family == "raw")
            .expect("raw frontier");
        assert_eq!(
            ed2_raw_frontier.status,
            DependentConclusionStatus::Published
        );
        assert_ne!(ed2_raw_frontier.frontier_arms, Vec::<String>::new());

        // BOTH dated editions must be retained on disk (original 0.2.0 untouched + dated correction folder)!
        assert_ne!(
            ed1.result_dir, ed2.result_dir,
            "dated correction must NOT overwrite prior dated edition"
        );
        let ed1_disk: PublishedSummary = serde_json::from_str(
            &std::fs::read_to_string(ed1.result_dir.join("summary.json"))
                .expect("original edition preserved"),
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
                .is_held(),
            "original dated report must remain unmodified with held spider"
        );
        let ed2_disk: PublishedSummary = serde_json::from_str(
            &std::fs::read_to_string(ed2.result_dir.join("summary.json"))
                .expect("correction edition written"),
        )
        .expect("parse ed2");
        assert_eq!(ed2_disk.published_date.to_string(), "2027-01-02");
        assert_eq!(
            ed2_disk
                .harness_correction
                .as_ref()
                .and_then(|c| c.prior_edition_folder.as_deref()),
            Some("0.2.0")
        );

        // Root benchmarks page links BOTH dated editions!
        let doc = std::fs::read_to_string(repo_root.join(BENCHMARKS_DOC_REL_PATH))
            .expect("read benchmarks.md");
        assert!(doc.contains("2026-12-20"));
        assert!(doc.contains("2027-01-02"));
        assert!(doc.contains("bench/results/0.2.0/compare/report.md"));
        assert!(doc.contains(&ed2.summary.compare_report_path));
    }
}
