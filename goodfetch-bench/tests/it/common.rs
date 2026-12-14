//! Shared hermetic integration-test fixtures and builders for `goodfetch-bench`
//! (`tests/it/common.rs`, ADR 0025).
//!
//! Centralizes the fake `GitInspector`, `HostIdentity` factory, calibrated
//! `CalibrationConfig`, valid shipped-musl `TrialProvenance`, and fluent
//! `Layer3TrialRecord` builder so integration tests never duplicate test doubles.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use goodfetch_bench::calibration::{CalibrationConfig, load_builtin_calibration};
use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, LifecycleKind};
use goodfetch_bench::identity::{HostIdentity, HostIdentityBuildParams, HostSystemMetadata};
use goodfetch_bench::publish::{
    GitInspector, PublishError, PublishVersion, REVIEW_WINDOWS_REL_PATH,
    compute_config_digest_from_parts,
};
use goodfetch_bench::stats::{ClaimsManifest, PreRegisteredClaim, StandingComparison};
use goodfetch_bench::trial_schema::{
    InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, Layer3TrialRecord, PairingKey,
};
use goodfetch_bench::types::{
    ComparisonVersionTrack, CoreIsolationMode, CpuUsage, ExecutableCacheEvidence, ExecutionClass,
    HostCapabilities, MemorySample, Metric, NetworkLatencyProfile, NetworkShaperMode,
    OptimizationFlag, OptionalCapabilities, OptionalCapabilityState, PageCacheMode, PgoDisclosure,
    ProcessTreeUsage, SHIPPED_LINUX_MUSL_TARGET, TransparentHugePagesState, TrialProvenance,
    WitnessEligibility, is_first_party_arm_name,
};

pub(crate) const VERSION_COMMIT: &str = "1111111111111111111111111111111111111111";
pub(crate) const HARNESS_FIX_COMMIT: &str = "2222222222222222222222222222222222222222";
pub(crate) const PRODUCT_CHANGE_COMMIT: &str = "3333333333333333333333333333333333333333";
pub(crate) const INTER_VERSION_COMMIT: &str = "4444444444444444444444444444444444444444";

#[derive(Default)]
pub(crate) struct FakeGitInspector {
    pub version_commits: BTreeMap<String, String>,
    pub diffs: BTreeMap<(String, String), Vec<String>>,
    pub main_commits: BTreeSet<String>,
    pub files: BTreeMap<(String, String), String>,
    pub dirty_files: Vec<String>,
}

impl FakeGitInspector {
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
        git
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

pub(crate) fn spider_manifest(version: &str) -> String {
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

pub(crate) fn crawlee_manifest(version: &str) -> String {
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

pub(crate) fn playwright_manifest(version: &str) -> String {
    format!(
        r#"name = "playwright"
display_name = "Playwright"
ecosystem = "node"
tier = "core"
version = "{version}"
lockfile = "pnpm-lock.yaml"
license = "Apache-2.0"
homepage = "https://playwright.dev"
lifecycles = ["cold", "warm"]
"#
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
    for name in competitors {
        let dir = format!("goodfetch-bench/competitors/{name}");
        let manifest_path = format!("{dir}/competitor.toml");
        let manifest = git
            .file_at_commit(repo_root, commit, &manifest_path)
            .expect("read manifest")
            .expect("manifest exists");
        let mut extras = BTreeMap::new();
        for path in git
            .list_dir_at_commit(repo_root, commit, &dir)
            .expect("list competitor dir")
        {
            if path == manifest_path
                || path.ends_with("Cargo.lock")
                || path.ends_with("pnpm-lock.yaml")
                || path.ends_with("uv.lock")
            {
                continue;
            }
            if let Some(rel) = path.strip_prefix(&format!("{dir}/"))
                && let Some(contents) = git
                    .file_at_commit(repo_root, commit, &path)
                    .expect("read extra")
            {
                extras.insert(rel.to_owned(), contents.into_bytes());
            }
        }
        let digest = compute_config_digest_from_parts(&manifest, &extras).expect("config digest");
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
