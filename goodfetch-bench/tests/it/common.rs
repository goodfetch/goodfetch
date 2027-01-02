//! Shared hermetic integration-test fixtures and builders for `goodfetch-bench`
//! (`tests/it/common.rs`, ADR 0025).
//!
//! Centralizes the fake `GitInspector`, `HostIdentity` factory, calibrated
//! `CalibrationConfig`, valid shipped-musl `TrialProvenance`, and fluent
//! `Layer3TrialRecord` builder so integration tests never duplicate test doubles.

pub(crate) mod driver;
#[cfg(unix)]
pub(crate) mod engine_script;
#[cfg(target_os = "linux")]
pub(crate) mod shutdown;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use goodfetch_bench::calibration::{CalibrationConfig, load_builtin_calibration};
use goodfetch_bench::compare::RequestedRivalProfile;
use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use goodfetch_bench::identity::{HostIdentity, HostIdentityBuildParams, HostSystemMetadata};
use goodfetch_bench::publish::{
    GitInspector, PublishError, PublishVersion, REVIEW_WINDOWS_REL_PATH,
    compute_config_digest_from_parts,
};
use goodfetch_bench::release_gate::{ReleaseGateDecision, ReleaseGateInput, ReleaseGateMode};
use goodfetch_bench::stats::{ClaimsManifest, PreRegisteredClaim, StandingComparison};
use goodfetch_bench::trial_schema::{
    InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, Layer3TrialRecord, PairingKey,
};
use goodfetch_bench::types::{
    BrowserCacheVerifyMode, BrowserLifetimeScope, BrowserOpeningMetrics, ComparisonVersionTrack,
    CoreIsolationMode, CpuUsage, ExecutableCacheEvidence, ExecutionClass, HostCapabilities,
    LendingIsolationEvidence, MemorySample, Metric, NetworkLatencyProfile, NetworkShaperMode,
    OptimizationFlag, OptionalCapabilities, OptionalCapabilityState, PageCacheMode, PgoDisclosure,
    ProcessStartIdentity, ProcessTreeUsage, RenderedLifetimeEvidence, SHIPPED_LINUX_MUSL_TARGET,
    SandboxCondition, SessionReuseScope, SiteTraffic, TransparentHugePagesState, TrialProvenance,
    TrialWorkload, WitnessEligibility, is_first_party_arm_name,
};

pub(crate) const VERSION_COMMIT: &str = "1111111111111111111111111111111111111111";
pub(crate) const HARNESS_FIX_COMMIT: &str = "2222222222222222222222222222222222222222";
pub(crate) const PRODUCT_CHANGE_COMMIT: &str = "3333333333333333333333333333333333333333";
pub(crate) const INTER_VERSION_COMMIT: &str = "4444444444444444444444444444444444444444";

/// Other tests can link and unlink the same executable during the version
/// probe. Keep the executable's Unix identity local while sharing its assets.
pub(crate) fn private_chrome_cache(
    env: &goodfetch_test_support::TestEnv,
) -> Result<std::path::PathBuf, goodfetch_test_support::BrowserCacheError> {
    let root = goodfetch_test_support::browser_cache(env)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        let exe = goodfetch_test_support::chrome_for_testing(&root);
        if exe.starts_with(goodfetch_test_support::chrome_for_testing_files(&root))
            && exe.symlink_metadata()?.is_file()
            && exe.metadata()?.nlink() > 1
        {
            // Replace the test-local link only. Copying onto it would overwrite
            // the installation, including the executable in other test homes.
            let copy = tempfile::NamedTempFile::new_in(&root)?.into_temp_path();
            std::fs::copy(&exe, &copy)?;
            copy.persist(&exe).map_err(|error| error.error)?;
        }
    }
    Ok(root)
}

/// Strict campaigns must read the local registry at its recorded commit.
#[cfg(unix)]
pub(crate) fn pin_fixture_registry(root: &Path) {
    for args in [
        &["init", "--quiet"][..],
        &["add", "goodfetch-bench/competitors"],
        &["commit", "-s", "--quiet", "-m", "Pin synthetic adapters"],
    ] {
        let out = std::process::Command::new("git")
            .current_dir(root)
            .args(["-c", "core.autocrlf=false"])
            .args([
                "-c",
                "user.name=Test Signer",
                "-c",
                "user.email=test@example.com",
            ])
            .args(args)
            .output()
            .expect("run fixture git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Capture the measured programs before a test changes the reviewed files.
#[derive(serde::Serialize)]
pub(crate) struct FixtureSelection {
    pub profiles: Vec<RequestedRivalProfile>,
    pub descriptive_blocks: Vec<serde_json::Value>,
    pub configuration_digests: BTreeMap<String, String>,
}

impl FixtureSelection {
    pub(crate) fn write(&self, run: &Path) {
        std::fs::write(
            run.join("trials.profiles.json"),
            serde_json::to_vec_pretty(self).unwrap(),
        )
        .unwrap();
    }
}

#[derive(Default)]
pub(crate) struct FakeGitInspector {
    pub version_commits: BTreeMap<String, String>,
    pub diffs: BTreeMap<(String, String), Vec<String>>,
    pub main_commits: BTreeSet<String>,
    pub files: BTreeMap<(String, String), String>,
    pub dirty_files: Vec<String>,
}

impl FakeGitInspector {
    /// Fixture programs are self-contained in their manifest directories.
    /// A shared lockfile directory alone does not identify a measured program.
    pub(crate) fn program_digests(&self, commit: &str) -> BTreeMap<String, String> {
        const ROOT: &str = "goodfetch-bench/competitors/";
        let mut digests = BTreeMap::new();
        for ((revision, path), manifest) in &self.files {
            if revision != commit {
                continue;
            }
            let Some((name, "competitor.toml")) =
                path.strip_prefix(ROOT).and_then(|p| p.split_once('/'))
            else {
                continue;
            };
            let dir = format!("{ROOT}{name}/");
            let files = self
                .files
                .iter()
                .filter(|((rev, _), _)| rev == commit)
                .filter_map(|((_, path), body)| {
                    Some((
                        path.strip_prefix(&dir)?.to_owned(),
                        body.as_bytes().to_vec(),
                    ))
                })
                .collect();
            let digest =
                compute_config_digest_from_parts(manifest, &files).expect("fixture program");
            digests.insert(name.to_owned(), digest);
        }
        digests
    }

    /// Supply any unmeasured selections independently of the submitted report.
    pub(crate) fn selection(&self, commit: &str, trials: &[Layer3TrialRecord]) -> FixtureSelection {
        let profiles: BTreeSet<_> = trials
            .iter()
            .filter_map(RequestedRivalProfile::from_trial)
            .collect();
        FixtureSelection {
            profiles: profiles.into_iter().collect(),
            descriptive_blocks: trials
                .iter()
                .filter(|row| {
                    row.is_descriptive() && RequestedRivalProfile::from_trial(row).is_some()
                })
                .map(|row| {
                    serde_json::json!({
                        "slot": row.planned_block_join_key(),
                        "arm": row.key.arm,
                        "product": row.product,
                        "allocator": row.key.allocator,
                    })
                })
                .collect(),
            configuration_digests: self.program_digests(commit),
        }
    }

    pub(crate) fn standard() -> Self {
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
        git.with_products(VERSION_COMMIT, "0.2.0")
            .with_products(HARNESS_FIX_COMMIT, "0.2.0")
            .with_products(INTER_VERSION_COMMIT, "0.1.0")
    }

    pub(crate) fn with_products(self, commit: &str, version: &str) -> Self {
        self.with_file(
            commit,
            "goodfetch-bench/competitors/foxhound/competitor.toml",
            &fixture_version(
                include_str!("../../competitors/foxhound/competitor.toml"),
                version,
            ),
        )
        .with_file(
            commit,
            "goodfetch-bench/competitors/collie/competitor.toml",
            &fixture_version(
                include_str!("../../competitors/collie/competitor.toml"),
                version,
            ),
        )
    }

    pub(crate) fn with_file(mut self, commit: &str, rel_path: &str, contents: &str) -> Self {
        self.files.insert(
            (commit.to_owned(), rel_path.to_owned()),
            contents.to_owned(),
        );
        self
    }

    pub(crate) fn with_competitor(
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

fn fixture_version(source: &str, version: &str) -> String {
    let mut manifest: toml::Value = toml::from_str(source).unwrap();
    manifest["version"] = toml::Value::String(version.to_owned());
    toml::to_string(&manifest).unwrap()
}

pub(crate) fn spider_manifest(version: &str) -> String {
    fixture_version(
        include_str!("../../competitors/spider/competitor.toml"),
        version,
    )
}

pub(crate) fn crawlee_manifest(version: &str) -> String {
    fixture_version(
        include_str!("../../competitors/crawlee-js/competitor.toml"),
        version,
    )
}

pub(crate) fn playwright_manifest(version: &str) -> String {
    fixture_version(
        include_str!("../../competitors/playwright/competitor.toml"),
        version,
    )
}

/// Every synthetic candidate and previous build has its own source tree.
/// A revision outside this set has no measured capabilities.
fn release_registry() -> &'static FakeGitInspector {
    static REGISTRY: std::sync::LazyLock<FakeGitInspector> = std::sync::LazyLock::new(|| {
        let mut git = FakeGitInspector::standard()
            .with_products("deadbeef", "0.2.0")
            .with_products("c0ffeec0", "0.2.0");
        for manifest in [
            include_str!("../../competitors/spider/competitor.toml"),
            include_str!("../../competitors/crawlee-js/competitor.toml"),
            include_str!("../../competitors/playwright/competitor.toml"),
            include_str!("../../competitors/puppeteer/competitor.toml"),
            include_str!("../../competitors/stagehand/competitor.toml"),
        ] {
            let name = toml::from_str::<goodfetch_bench::competitor::CompetitorManifest>(manifest)
                .unwrap()
                .name;
            let path = format!("goodfetch-bench/competitors/{name}/competitor.toml");
            for commit in [
                VERSION_COMMIT,
                INTER_VERSION_COMMIT,
                HARNESS_FIX_COMMIT,
                "deadbeef",
                "c0ffeec0",
            ] {
                git = git.with_file(commit, &path, manifest);
            }
        }
        git
    });
    &REGISTRY
}

pub(crate) fn evaluate_fixture_input(
    input: &ReleaseGateInput,
    mode: ReleaseGateMode,
) -> ReleaseGateDecision {
    goodfetch_bench::release_gate::evaluate_release_gate_input_with_git(
        input,
        mode,
        Path::new("fixture"),
        release_registry(),
    )
}

pub(crate) fn evaluate_fixture_path(path: &Path, mode: ReleaseGateMode) -> ReleaseGateDecision {
    goodfetch_bench::release_gate::evaluate_release_gate_path_with_git(
        path,
        mode,
        Path::new("fixture"),
        release_registry(),
    )
}

pub(crate) fn sample_host(hardware: &str, execution_class: ExecutionClass) -> HostIdentity {
    let mut pinned = BTreeMap::new();
    pinned.insert("foxhound".to_owned(), "0.2.0".to_owned());
    pinned.insert("collie".to_owned(), "0.2.0".to_owned());
    pinned.insert("spider".to_owned(), "2.53.9".to_owned());
    pinned.insert("crawlee-js".to_owned(), "3.18.2".to_owned());
    pinned.insert("playwright".to_owned(), "1.64.1".to_owned());
    sample_host_with_pinned(hardware, execution_class, pinned)
}

pub(crate) fn sample_host_with_pinned(
    hardware: &str,
    execution_class: ExecutionClass,
    pinned_versions: BTreeMap<String, String>,
) -> HostIdentity {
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
            pinned_versions,
            execution_class,
            core_assignment: None,
            page_cache_mode: PageCacheMode::Unchanged,
            network_shaper_mode: NetworkShaperMode::ProvingGroundUserSpace,
            reproduction_command: "goodfetch-bench compare --tier core --blocks 5 --seed 4144"
                .to_owned(),
        },
    )
}

pub(crate) fn valid_trial_provenance(arm: &str, compile_axis: CompileAxis) -> TrialProvenance {
    let base_arm = arm.strip_suffix("@previous").unwrap_or(arm);
    let first_party = is_first_party_arm_name(base_arm);
    let axis_label = compile_axis.label();
    TrialProvenance {
        execution_class: Some(ExecutionClass::StrictExclusive),
        descriptive_reason: None,
        workload: None,
        shipped_build: None,
        binary_target_triple: first_party.then(|| SHIPPED_LINUX_MUSL_TARGET.to_owned()),
        binary_path: Some(format!("/opt/goodfetch/bin/{base_arm}-{axis_label}")),
        binary_sha256: Some(format!("sha256:test-{base_arm}-{axis_label}")),
        declared_shared_binary: false,
        used_linked_fallback: false,
        undeclared_binary_reuse: false,
        requested_executable_cache: Some(PageCacheMode::Unchanged),
        executable_cache_evidence: ExecutableCacheEvidence::NotRequired,
        document_cache_state: None,
        expected_browser_sandbox: None,
        observed_browser_sandbox: None,
        declared_guarantees: Vec::new(),
        required_guarantees: Vec::new(),
        unavoidable_clean_stop_work: None,
        recovery_capability: None,
        version_track: Some(ComparisonVersionTrack::Functional),
        default_pacing_override: None,
    }
}

/// Give a generated comparison fixture concrete inputs before any test-specific
/// removal, substitution or other corruption of the resulting run.
pub(crate) fn plan_fixture_workloads(trials: &mut [Layer3TrialRecord], plan: &mut ClaimsManifest) {
    let mut keys = BTreeMap::new();
    for row in trials {
        if row.is_descriptive() {
            continue;
        }
        let before = row.planned_block_join_key();
        if !capture_fixture_workload(row) {
            continue;
        }
        keys.insert(before, row.planned_block_join_key());
    }
    for key in &mut plan.planned_blocks {
        if let Some(concrete) = keys.get(key) {
            key.clone_from(concrete);
        }
    }
    for claim in &mut plan.claims {
        if let Some((_, concrete)) = keys.iter().find(|(old, _)| {
            old.family.as_deref() == Some(&claim.family)
                && old.compile_axis == claim.compile_axis
                && old.guarantee_axis == claim.guarantee_axis
                && old.concurrency == claim.concurrency
                && old.workload_size == claim.workload_size
                && claim
                    .workload_digest
                    .as_ref()
                    .is_none_or(|d| d == &old.workload_digest)
        }) {
            claim.workload_digest = Some(concrete.workload_digest.clone());
            claim.workload_size = concrete.workload_size;
            claim
                .settings_profile
                .clone_from(&concrete.settings_profile);
            claim.concurrency = concrete.concurrency;
            claim.lifecycle = Some(concrete.lifecycle);
            claim
                .candidate_allocator
                .get_or_insert_with(|| fixture_allocator(&claim.candidate_arm, claim.compile_axis));
            claim
                .rival_allocator
                .get_or_insert_with(|| fixture_allocator(&claim.rival_arm, claim.compile_axis));
        }
    }
}

pub(crate) fn plan_gate_fixture(
    mut input: goodfetch_bench::release_gate::ReleaseGateInput,
) -> goodfetch_bench::release_gate::ReleaseGateInput {
    let plan = input.claims_manifest.as_mut().expect("predeclared fixture");
    plan_fixture_workloads(&mut input.candidate_trials, plan);
    for row in &mut input.previous_release_trials {
        capture_fixture_workload(row);
    }
    input
}

fn fixture_allocator(arm: &str, axis: CompileAxis) -> String {
    match arm.trim_end_matches("@previous") {
        product if is_first_party_arm_name(product) => "mimalloc",
        "spider" if axis == CompileAxis::Peak => "jemalloc",
        "playwright" | "crawlee-js" | "puppeteer" | "stagehand" | "puppeteer-stagehand" => "v8",
        "colly" => "go-runtime",
        _ => "system",
    }
    .to_owned()
}

pub(crate) fn fixture_browser(
    start: u64,
    chrome_version: Option<String>,
) -> RenderedLifetimeEvidence {
    let process = |pid| ProcessStartIdentity {
        pid,
        start_time_ticks: Some(start),
        boot_id: Some("fixture".to_owned()),
    };
    RenderedLifetimeEvidence {
        driver_process: process(100),
        engine_process: Some(process(200)),
        engine_instance_id: format!("engine-{start}"),
        browser_processes: vec![process(300)],
        browser_instance_ids: vec![format!("browser-{start}")],
        browser_lifetime: BrowserLifetimeScope::FreshPerJob,
        session_reuse: SessionReuseScope::FreshPerJob,
        requested_page_cache: PageCacheMode::Unchanged,
        applied_page_cache: PageCacheMode::Unchanged,
        requested_browser_cache_verify: BrowserCacheVerifyMode::Changed,
        applied_browser_cache_verify: BrowserCacheVerifyMode::Changed,
        opening_metrics: BrowserOpeningMetrics::default(),
        identity_settings: None,
        lending_isolation: LendingIsolationEvidence::all_preserved(),
        sandbox: SandboxCondition::Full,
        chrome_version,
    }
}

fn fixture_traffic(family: &str, host: &str, size: u64) -> SiteTraffic {
    let mut traffic = SiteTraffic::default();
    if family == "polite" {
        for n in 1..=size.min(1_000) {
            let origin = format!("polite-{n}.localhost");
            let pages = 1 + (size - n) / 1_000;
            traffic.robots_by_host.insert(origin.clone(), 1);
            traffic.requests_by_host.insert(origin, pages + 1);
        }
    } else {
        let count = match family {
            "raw" | "realistic" => size + (size + 3) / 10,
            "browser" => 151,
            _ => size,
        };
        traffic.requests_by_host.insert(host.to_owned(), count);
    }
    traffic.total_requests = traffic.requests_by_host.values().sum();
    traffic.case_requests = traffic.total_requests - traffic.robots_by_host.values().sum::<u64>();
    traffic.peak_inflight = Some(1);
    traffic.peak_inflight_by_host = traffic
        .requests_by_host
        .keys()
        .map(|name| (name.clone(), 1))
        .collect();
    traffic
}

fn fixture_browser_controls(row: &mut Layer3TrialRecord) -> BTreeMap<String, serde_json::Value> {
    let version = "159.0.8154.6";
    row.lifecycle = LifecycleKind::Cold;
    let mut lifetime = fixture_browser(u64::from(row.key.block) + 1, Some(version.to_owned()));
    let mut controls = BTreeMap::from([(
        "expected_chrome_version".to_owned(),
        serde_json::json!(version),
    )]);
    if row.family == "rendered" {
        lifetime.session_reuse = SessionReuseScope::SharedWithinJob;
        if row
            .key
            .arm
            .strip_suffix("@previous")
            .unwrap_or(&row.key.arm)
            == "foxhound"
        {
            lifetime.identity_settings = Some(
                goodfetch_bench::witness::rendered::build_rendered_identity_settings(
                    goodfetch_bench::types::RenderedIdentityProfile::SharedPublicIdentity,
                    row.key.concurrency,
                    None,
                    goodfetch_bench::types::SessionRotationSettings::default(),
                    true,
                    "live",
                    lifetime.applied_browser_cache_verify,
                    true,
                )
                .unwrap(),
            );
        }
        controls.insert(
            "identity_profile".to_owned(),
            serde_json::json!("shared_public_identity"),
        );
    }
    row.rendered_lifetime = Some(lifetime);
    if let Some(proof) = row.provenance.as_mut() {
        proof.expected_browser_sandbox = Some(SandboxCondition::Full);
        proof.observed_browser_sandbox = Some(SandboxCondition::Full);
    }
    controls
}

pub(crate) fn fixture_warmups(trials: &[Layer3TrialRecord]) -> u64 {
    trials
        .iter()
        .filter(|row| {
            row.lifecycle == LifecycleKind::Warm
                && row
                    .provenance
                    .as_ref()
                    .is_some_and(|p| p.workload.is_some())
        })
        .map(|row| {
            (
                &row.key.arm,
                &row.family,
                &row.key.workload_digest,
                row.key.compile_axis,
                &row.key.allocator,
            )
        })
        .collect::<BTreeSet<_>>()
        .len() as u64
}

/// Bind a synthetic Product executable to the same version, source and axis
/// as the prepared fixture. Later changes to any one field must fail replay.
pub(crate) fn fixture_product_build(key: &PairingKey, proof: &mut TrialProvenance) {
    use goodfetch_bench::types::{ShippedBinaryBuildInfo, ShippedProductBuild};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use sha2::{Digest, Sha256};

    let arm = key.arm.strip_suffix("@previous").unwrap_or(&key.arm);
    let product = match arm {
        "foxhound" => Product::Foxhound,
        "collie" => Product::Collie,
        _ => return,
    };
    let peak = key.compile_axis == CompileAxis::Peak;
    let build_info = ShippedBinaryBuildInfo {
        allocator: "mimalloc".into(),
        profile: "release".into(),
        pgo_corpus_sha256: peak.then(|| {
            let committed: goodfetch_bench::pgo::PgoTrainingManifest = serde_json::from_str(
                include_str!("../../../ci/pgo/x86_64-unknown-linux-musl/manifest.json"),
            )
            .unwrap();
            committed.profdata_sha256
        }),
        symbol_ordering: peak,
        target_triple: SHIPPED_LINUX_MUSL_TARGET.to_owned(),
        commit_sha: key.commit.clone(),
        tree_dirty: false,
    };
    let build = ShippedProductBuild {
        product,
        version: ProductVersion::parse(&key.product_version).unwrap(),
        build_info,
    };
    let hash = Sha256::digest(serde_json::to_vec(&build).unwrap());
    proof.binary_sha256 = Some(format!("sha256:{hash:x}"));
    proof.shipped_build = Some(Box::new(build));
}

pub(crate) fn fixture_client(
    family: &str,
    workers: u32,
    timeout_ms: u64,
) -> Option<Box<goodfetch_bench::types::HttpClientEvidence>> {
    use goodfetch_bench::types::{
        DocumentCacheState, HttpClientEvidence, HttpClientSettings, HttpScope,
    };

    let policy = match family {
        "polite" => HttpScope::Job,
        "raw" | "realistic" | "handled" | "extraction" => HttpScope::Disabled,
        _ => return None,
    };
    Some(Box::new(HttpClientEvidence {
        page_attempts: None,
        budget_rejections: None,
        settings: HttpClientSettings {
            worker_limit: Some(workers),
            page_budget: None,
            request_timeout_ms: Some(timeout_ms),
            retry_limit: Some(0),
            transport_retry_limit: None,
            client_scope: Some(HttpScope::Job),
            policy_scope: Some(policy),
            document_cache: Some(DocumentCacheState::Bypassed),
        },
    }))
}

pub(crate) fn capture_fixture_workload(row: &mut Layer3TrialRecord) -> bool {
    let controls = if matches!(row.family.as_str(), "browser" | "rendered") {
        fixture_browser_controls(row)
    } else if row.family == "extraction" {
        BTreeMap::from([
            (
                "extraction_method".into(),
                serde_json::json!("title, article.item > p"),
            ),
            ("format".into(), serde_json::json!("text")),
        ])
    } else if row.family == "raw" && row.lifecycle == LifecycleKind::Cold {
        if let Some(proof) = row.provenance.as_mut() {
            proof.requested_executable_cache = Some(PageCacheMode::Cold);
            proof.executable_cache_evidence = ExecutableCacheEvidence::Verified {
                applied: PageCacheMode::Cold,
                method: "posix_fadvise_dontneed".to_owned(),
            };
        }
        BTreeMap::from([(
            "executable_page_cache".to_owned(),
            serde_json::json!("cold"),
        )])
    } else {
        BTreeMap::new()
    };
    let family = row.family.as_str();
    let (host, guarantees): (&str, &[&str]) = match family {
        "raw" | "realistic" => ("realistic.localhost", &["no-browser-on-http"]),
        "handled" => ("article.localhost", &["no-browser-on-http"]),
        "polite" => (
            "polite-1.localhost",
            &["no-browser-on-http", "respects-robots-txt"],
        ),
        "extraction" => (
            "article.localhost",
            &["no-browser-on-http", "extracts-main-content"],
        ),
        "browser" => ("page-load.test", &["executes-java-script"]),
        "rendered" => ("rendered.localhost", &["executes-java-script"]),
        _ => return false,
    };
    let key = &mut row.key;
    let size = if family == "browser" {
        // A browser job represents a single navigation, irrespective of
        // the crawl count supplied by a multi-family fixture generator.
        key.concurrency = 1;
        row.verified_results = row.verified_results.min(1);
        1
    } else {
        key.workload_size.unwrap_or(if row.verified_results == 0 {
            100
        } else {
            row.verified_results
        })
    };
    key.workload_size = Some(size);
    key.settings_profile
        .get_or_insert_with(|| key.guarantee_axis.label().to_owned());
    key.allocator
        .get_or_insert_with(|| fixture_allocator(&key.arm, key.compile_axis));
    let work = TrialWorkload {
        http_client: fixture_client(family, key.concurrency, 30_000),
        launch_unix_micros: None,
        verified_warmups: u32::from(row.lifecycle == LifecycleKind::Warm),
        inputs: goodfetch_bench::types::JobInputs {
            requested_pages: size,
            requested_concurrency: key.concurrency,
            seed: 4172,
            warmup_iterations: u32::from(row.lifecycle == LifecycleKind::Warm),
            target: if family == "browser" {
                format!("{host}/plain")
            } else {
                format!("{host}/sites/{size}/1")
            },
            timeout_ms: 30_000,
            respect_robots: family == "polite",
            render_js: matches!(family, "browser" | "rendered"),
            extract_main_content: family == "extraction",
            controls,
        },
        adapter_reported_browser_launch: Some(matches!(family, "browser" | "rendered")),
        service_options: BTreeMap::new(),
        traffic: Some(fixture_traffic(family, host, size)),
        adapter_reported_success: Some(row.failed_reason.is_none()),
    };
    key.workload_digest = work.inputs.comparison_digest(
        family,
        size,
        key.concurrency,
        row.network_profile,
        row.lifecycle,
        key.guarantee_axis,
    );
    if let Some(proof) = row.provenance.as_mut() {
        fixture_product_build(key, proof);
        proof.document_cache_state = work
            .http_client
            .as_ref()
            .and_then(|c| c.settings.document_cache);
        proof.workload = Some(work);
        proof.required_guarantees = guarantees.iter().map(|g| (*g).to_owned()).collect();
        proof
            .declared_guarantees
            .clone_from(&proof.required_guarantees);
    }
    true
}

pub(crate) fn calibrated_config(blocks: u32) -> CalibrationConfig {
    CalibrationConfig {
        calibrated: true,
        source: "ccx53-test-calibrated".to_owned(),
        blocks,
        aa_replicates_tested: Some(299),
        aa_false_positives: Some(0),
        aa_zero_false_positives_met: Some(true),
        variance_blocks: Some(blocks),
        ..load_builtin_calibration()
    }
}

pub(crate) fn manifest_from_fixture_standings(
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

pub(crate) fn write_review_windows(
    repo_root: &Path,
    git: &FakeGitInspector,
    commit: &str,
    competitors: &[&str],
    announced_date: &str,
) {
    let mut toml = format!("repository_public_date = \"{announced_date}\"\n");
    let programs = git.program_digests(commit);
    for name in competitors {
        let digest = &programs[*name];
        let _ = write!(
            toml,
            "\n[[competitor]]\nname = \"{name}\"\nconfig_digest = \"{digest}\"\nannounced_date = \"{announced_date}\"\n"
        );
    }
    let path = repo_root.join(REVIEW_WINDOWS_REL_PATH);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, toml).expect("write review-windows.toml");
}

/// Fluent builder for synthetic [`Layer3TrialRecord`] fixtures with valid
/// shipped-musl [`TrialProvenance`] by default.
pub(crate) struct TrialBuilder {
    record: Layer3TrialRecord,
}

impl TrialBuilder {
    pub(crate) fn new(family: &str, product: &str, arm: &str, block: u32) -> Self {
        let provenance = valid_trial_provenance(arm, CompileAxis::Peak);
        Self {
            record: Layer3TrialRecord {
                schema_version: LAYER3_TRIAL_SCHEMA_VERSION.to_owned(),
                key: PairingKey {
                    campaign: "synthetic-bench".to_owned(),
                    product_version: "0.2.0".to_owned(),
                    commit: VERSION_COMMIT.to_owned(),
                    run_id: "run-001".to_owned(),
                    host_id: "ccx53-quiet".to_owned(),
                    workload_digest: format!("workload-{family}-c16"),
                    workload_size: None,
                    allocator: None,
                    settings_profile: None,
                    compile_axis: CompileAxis::Peak,
                    guarantee_axis: GuaranteeAxis::Matched,
                    concurrency: 16,
                    block,
                    task: "t0".to_owned(),
                    arm: arm.to_owned(),
                    attempt_id: format!("{family}-{arm}-b{block}-t0"),
                },
                family: family.to_owned(),
                product: product.to_owned(),
                lifecycle: LifecycleKind::Warm,
                network_profile: NetworkLatencyProfile::None,
                window_ms: 100.0,
                wall_ms: 100.0,
                verified_results: 100,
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
                    wall_seconds: 0.1,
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
                provenance: Some(provenance),
                antibot_w8: None,
            },
        }
    }

    pub(crate) fn campaign(mut self, campaign: &str) -> Self {
        campaign.clone_into(&mut self.record.key.campaign);
        self
    }

    pub(crate) fn commit(mut self, commit: &str) -> Self {
        commit.clone_into(&mut self.record.key.commit);
        self
    }

    pub(crate) fn product_version(mut self, version: &str) -> Self {
        version.clone_into(&mut self.record.key.product_version);
        self
    }

    pub(crate) fn host_id(mut self, host_id: &str) -> Self {
        host_id.clone_into(&mut self.record.key.host_id);
        self
    }

    pub(crate) fn task(mut self, task: &str) -> Self {
        task.clone_into(&mut self.record.key.task);
        self.record.key.attempt_id = format!(
            "{}-{}-c{}-b{}-{task}",
            self.record.key.arm,
            self.record.family,
            self.record.key.concurrency,
            self.record.key.block
        );
        self
    }

    pub(crate) fn workload_size(mut self, size: u64) -> Self {
        self.record.key.workload_size = Some(size);
        self.record.key.workload_digest = format!("workload-{}-sz{size}", self.record.family);
        self
    }

    pub(crate) fn workload_digest(mut self, digest: &str) -> Self {
        digest.clone_into(&mut self.record.key.workload_digest);
        self
    }

    pub(crate) fn settings_profile(mut self, profile: &str) -> Self {
        self.record.key.settings_profile = Some(profile.to_owned());
        self
    }

    pub(crate) fn allocator(mut self, alloc: &str) -> Self {
        self.record.key.allocator = Some(alloc.to_owned());
        self
    }

    pub(crate) fn window_and_wall_ms(mut self, window_ms: f64, wall_ms: f64) -> Self {
        self.record.window_ms = window_ms;
        self.record.wall_ms = wall_ms;
        self.record.usage.wall_seconds = wall_ms / 1000.0;
        self
    }

    pub(crate) fn verified(mut self, verified: u64) -> Self {
        self.record.verified_results = verified;
        self
    }

    pub(crate) fn same_work_ok(mut self, ok: bool) -> Self {
        self.record.same_work_ok = ok;
        self
    }

    pub(crate) fn cpu_seconds(mut self, total_cpu: f64) -> Self {
        self.record.usage.cpu = Metric::Measured(CpuUsage {
            user_seconds: total_cpu * 0.8,
            system_seconds: total_cpu * 0.2,
        });
        self
    }

    pub(crate) fn ram_gb_seconds(mut self, ram_gb_s: f64) -> Self {
        self.record.usage.ram_gb_seconds = Metric::Measured(ram_gb_s);
        self
    }

    pub(crate) fn run_id(mut self, run_id: &str) -> Self {
        run_id.clone_into(&mut self.record.key.run_id);
        self
    }

    pub(crate) fn concurrency(mut self, concurrency: u32) -> Self {
        self.record.key.concurrency = concurrency;
        self
    }

    pub(crate) fn compile_axis(mut self, axis: CompileAxis) -> Self {
        self.record.key.compile_axis = axis;
        self.record.provenance = Some(valid_trial_provenance(&self.record.key.arm, axis));
        self
    }

    pub(crate) fn guarantee_axis(mut self, axis: GuaranteeAxis) -> Self {
        self.record.key.guarantee_axis = axis;
        self
    }

    pub(crate) fn provenance(mut self, provenance: Option<TrialProvenance>) -> Self {
        self.record.provenance = provenance;
        self
    }

    pub(crate) fn sum_pss_bytes(mut self, pss: u64) -> Self {
        self.record.usage.peak_memory_bytes = Metric::Measured(pss);
        self.record.usage.memory_sample.sum_pss_bytes = Metric::Measured(pss);
        self
    }

    pub(crate) fn build(self) -> Layer3TrialRecord {
        self.record
    }
}
