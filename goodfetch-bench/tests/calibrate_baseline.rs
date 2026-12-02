//! Hermetic unit + integration tests for Spec #4145 harness code:
//! - Persistent calibration config (`calibration.toml` -> `stats`, `compare`, `release_gate`)
//! - End-to-end network shaping (`tc netem` fail-closed `UnsupportedOnOs` + Proving ground shaper)
//! - `just bench calibrate-aa` (`PlatformPreCheckRecord`, A/A FPR, variance decomposition, class comparison)
//! - `just bench baseline-0` (Layers 1-3 orchestrator, self-checks, `release-gate` `baseline_established`,
//!   private archival bundle, E-Divisive checkpoint JSONL, verbatim reproduction command, Innovation Brief)
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous integration tests write and inspect temporary fixture files"
)]

use std::collections::BTreeMap;
use std::path::Path;

use goodfetch_bench::baseline::{
    BASELINE_0_COLLIE_ABLATION_CONTROLS, BASELINE_0_EXTRACTION_TEMPLATES,
    BASELINE_0_FOXHOUND_ABLATION_FEATURES, BASELINE_0_LAYER1_FAMILIES,
    BASELINE_0_REPORT_SCHEMA_VERSION, Baseline0Request, EDIVISIVE_CHECKPOINT_SCHEMA_VERSION,
    EDivisiveCheckpoint, extract_reproduction_command, parse_smoke_reproduction_command,
    run_baseline_0_self_checks, run_baseline_0_with_backend,
};
use goodfetch_bench::calibrate::{
    CALIBRATE_REPORT_SCHEMA_VERSION, CalibrateAaRequest, DEFAULT_AA_BLOCKS,
    ENVP_PADDING_SIZES_BYTES, decompose_variance, run_calibrate_aa_with_backend,
};
use goodfetch_bench::calibration::{
    CalibrationConfig, MIN_CALIBRATED_BLOCKS, load_builtin_calibration, load_calibration_from_path,
};
use goodfetch_bench::proving_ground::build_serve_command_args;
use goodfetch_bench::release_gate::ReleaseGateDecisionKind;
use goodfetch_bench::session::{HostSessionParams, open_host_session};
use goodfetch_bench::stats::PairedStatsConfig;
use goodfetch_bench::trial_schema::{InvalidationState, parse_ndjson};
use goodfetch_bench::types::{
    CommandSpec, CoreIsolationMode, ExecutionClass, HostCapabilities, HostError, HostFailureStatus,
    HostProbe, NetworkLatencyProfile, NetworkShaperMode, OptionalCapabilities,
    OptionalCapabilityState, PageCacheMode, ThermalState, TransparentHugePagesState, WorkloadRun,
};
use goodfetch_bench::{HostBackend, HostIdentity, HostSystemMetadata, IdentityContext};

struct MockHostBackend {
    caps: HostCapabilities,
    probe: HostProbe,
}

impl MockHostBackend {
    fn quiet_linux(can_use_tc_netem: bool) -> Self {
        Self {
            caps: HostCapabilities {
                os: "linux".to_owned(),
                core_isolation: CoreIsolationMode::LinuxCgroupCpuset,
                can_evict_executable_page_cache: true,
                can_use_tc_netem,
                supports_uncached_data_reads: true,
                optional: OptionalCapabilities {
                    perf_event_paranoid: OptionalCapabilityState::Available {
                        detail: "perf_event_paranoid=1".to_owned(),
                    },
                    cgroup_v2: OptionalCapabilityState::Available {
                        detail: "user.slice delegated".to_owned(),
                    },
                    tc_netem: if can_use_tc_netem {
                        OptionalCapabilityState::Available {
                            detail: "tc present with CAP_NET_ADMIN".to_owned(),
                        }
                    } else {
                        OptionalCapabilityState::Unavailable {
                            reason: "tc present without CAP_NET_ADMIN".to_owned(),
                        }
                    },
                    valgrind: OptionalCapabilityState::Available {
                        detail: "valgrind-3.24.0".to_owned(),
                    },
                    samply: OptionalCapabilityState::Available {
                        detail: "samply 0.13.1".to_owned(),
                    },
                },
            },
            probe: HostProbe {
                cpu_idle_percent: Some(96.5),
                cpu_psi_some_avg10: Some(0.1),
                memory_psi_some_avg10: Some(0.0),
                memory_available_percent: Some(78.0),
                memory_pressure_critical: false,
                io_psi_some_avg10: Some(0.0),
                disk_busy_percent: Some(0.5),
                reserved_cores_idle_percent: Some(97.0),
                active_conflicting_processes: Vec::new(),
                thermal_state: ThermalState::Nominal,
                thp_state: TransparentHugePagesState::Madvise,
            },
        }
    }
}

impl HostBackend for MockHostBackend {
    fn capabilities(&self) -> HostCapabilities {
        self.caps.clone()
    }

    fn probe(&self) -> Result<HostProbe, HostError> {
        Ok(self.probe.clone())
    }

    fn build_identity(&self, ctx: &IdentityContext) -> Result<HostIdentity, HostError> {
        Ok(HostIdentity::from_parts(
            HostSystemMetadata {
                hardware: "Hetzner CCX53".to_owned(),
                os: "Ubuntu 24.04".to_owned(),
                kernel: "6.8.0-generic".to_owned(),
                arch: "x86_64".to_owned(),
                cpu_model: "AMD EPYC-Milan".to_owned(),
                logical_cpus: 32,
                physical_memory_bytes: Some(128 * 1024 * 1024 * 1024),
                smt_enabled: Some(false),
                turbo_enabled: Some(false),
            },
            self.caps.clone(),
            self.probe.thp_state,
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

    fn run_workload(&self, _spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
        Err(HostError::Io {
            context: "mock backend does not spawn real workloads".to_owned(),
            source: std::io::Error::other("mock"),
        })
    }
}

#[test]
fn builtin_calibration_preserves_safe_pre_baseline_0_defaults() {
    let cfg = load_builtin_calibration();
    assert_eq!(cfg.blocks, 5);
    assert!((cfg.rope_delta - 0.05).abs() < 1e-12);
    assert!((cfg.alpha - 0.05).abs() < 1e-12);
    assert!(!cfg.calibrated);

    let stats_cfg = PairedStatsConfig::confirmatory("foxhound");
    assert!((stats_cfg.rope_delta - cfg.rope_delta).abs() < 1e-12);
    assert!((stats_cfg.alpha - cfg.alpha).abs() < 1e-12);
}

#[test]
fn calibration_loader_rejects_invalid_blocks_below_floor() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("bad-calibration.toml");
    std::fs::write(
        &path,
        "schema_version = 1\ncalibrated = true\nsource = \"test\"\nblocks = 3\nrope_delta = 0.05\nalpha = 0.05\nbootstrap_resamples = 2000\nadblock_callgrind_tolerance_pct = 1.0\n",
    )
    .expect("write bad toml");
    let err = load_calibration_from_path(&path).expect_err("blocks < 5 must fail closed");
    assert!(
        err.to_string().contains("blocks"),
        "unexpected error: {err}"
    );
}

#[test]
fn host_session_fails_closed_when_netem_requested_without_kernel_support() {
    let backend = MockHostBackend::quiet_linux(false);
    let dir = tempfile::tempdir().expect("tempdir");
    let lock_path = dir.path().join("host.lock");
    let Err(err) = open_host_session(
        &HostSessionParams {
            lock_label: "compare-netem-test",
            execution_class: ExecutionClass::StrictExclusive,
            allow_invalidated_artifact: false,
            requires_timed_gate: true,
            page_cache: PageCacheMode::Unchanged,
            network_shaper: NetworkShaperMode::KernelTcNetem,
            quiet_cores: &[],
            lock_path: Some(&lock_path),
            build_profile: "release",
            reproduction_command: "goodfetch-bench compare --netem --network-profile rtt-100",
        },
        &backend,
    ) else {
        panic!("missing tc netem must fail closed with UnsupportedOnOs");
    };

    let msg = err.to_string();
    assert!(
        msg.contains(HostFailureStatus::UnsupportedOnOs.code()),
        "expected unsupported_on_os, got: {msg}"
    );
}

#[test]
fn host_session_stamps_network_shaper_mode_into_host_identity() {
    let backend = MockHostBackend::quiet_linux(true);
    let dir = tempfile::tempdir().expect("tempdir");
    let lock_path = dir.path().join("host.lock");
    let session = open_host_session(
        &HostSessionParams {
            lock_label: "compare-netem-ok",
            execution_class: ExecutionClass::StrictExclusive,
            allow_invalidated_artifact: false,
            requires_timed_gate: true,
            page_cache: PageCacheMode::Unchanged,
            network_shaper: NetworkShaperMode::KernelTcNetem,
            quiet_cores: &[],
            lock_path: Some(&lock_path),
            build_profile: "release",
            reproduction_command: "goodfetch-bench compare --netem --network-profile rtt-100",
        },
        &backend,
    )
    .expect("session with tc netem capability should succeed");
    assert_eq!(
        session.host_identity.network_shaper_mode,
        NetworkShaperMode::KernelTcNetem
    );
}

#[test]
fn proving_ground_serve_args_wire_netem_and_userspace_shaper_profiles() {
    let unshaped = build_serve_command_args(
        4144,
        "127.0.0.1:0",
        NetworkLatencyProfile::None,
        NetworkShaperMode::None,
    );
    assert!(
        unshaped
            .windows(2)
            .any(|w| w == ["--network-profile", "none"])
    );
    assert!(!unshaped.iter().any(|a| a == "--shaper"));

    let netem_100 = build_serve_command_args(
        4144,
        "127.0.0.1:0",
        NetworkLatencyProfile::Rtt100,
        NetworkShaperMode::KernelTcNetem,
    );
    assert!(
        netem_100
            .windows(2)
            .any(|w| w == ["--network-profile", "rtt-100"])
    );
    assert!(netem_100.windows(2).any(|w| w == ["--shaper", "netem"]));

    let proxy_300 = build_serve_command_args(
        4144,
        "127.0.0.1:0",
        NetworkLatencyProfile::Rtt300,
        NetworkShaperMode::ProvingGroundUserSpace,
    );
    assert!(
        proxy_300
            .windows(2)
            .any(|w| w == ["--network-profile", "rtt-300"])
    );
    assert!(proxy_300.windows(2).any(|w| w == ["--shaper", "proxy"]));

    let _unused: BTreeMap<String, CalibrationConfig> = BTreeMap::new();
}

#[test]
fn calibrate_aa_dry_run_captures_precheck_variance_and_writes_valid_config() {
    let backend = MockHostBackend::quiet_linux(true);
    let dir = tempfile::tempdir().expect("tempdir");
    let lock_path = dir.path().join("cal.lock");
    let cfg_path = dir.path().join("calibration.toml");
    let json_path = dir.path().join("calibrate-aa.json");

    let req = CalibrateAaRequest {
        blocks: DEFAULT_AA_BLOCKS,
        alpha: 0.05,
        seed: 4178,
        dry_run: true,
        allow_dev_slot: false,
        allow_invalidated_artifact: false,
        quiet_cores: vec![0, 1, 2, 3],
        lock_path: Some(lock_path),
        write_config: Some(cfg_path.clone()),
        json_out: Some(json_path.clone()),
        reproduction_command: "just bench calibrate-aa --dry-run".to_owned(),
    };

    let report = run_calibrate_aa_with_backend(&req, &backend).expect("calibrate-aa dry-run");
    assert_eq!(report.schema_version, CALIBRATE_REPORT_SCHEMA_VERSION);
    assert!(report.dry_run);
    assert!(!report.publishable, "dry-run must never be publishable");

    // Platform pre-check completeness.
    assert!(report.precheck.psi_cpu_some_avg10.is_some());
    assert!(report.precheck.psi_memory_some_avg10.is_some());
    assert!(report.precheck.psi_io_some_avg10.is_some());
    assert!(report.precheck.server_cpu_headroom_percent.is_some());
    assert!(matches!(
        report.precheck.cgroup_v2,
        OptionalCapabilityState::Available { .. }
    ));
    assert!(matches!(
        report.precheck.tc_netem,
        OptionalCapabilityState::Available { .. }
    ));
    assert!(matches!(
        report.precheck.valgrind,
        OptionalCapabilityState::Available { .. }
    ));
    assert!(matches!(
        report.precheck.samply,
        OptionalCapabilityState::Available { .. }
    ));
    assert!(matches!(
        report.precheck.perf_event_paranoid,
        OptionalCapabilityState::Available { .. }
    ));
    let cores = report
        .precheck
        .allowed_cpus
        .as_ref()
        .expect("disjoint core assignment should be planned");
    assert_ne!(cores.proving_ground_cores, Vec::<u32>::new());
    assert_ne!(cores.tool_cores, Vec::<u32>::new());
    assert!(
        cores
            .proving_ground_cores
            .iter()
            .all(|c| !cores.tool_cores.contains(c)),
        "proving ground and tool cores must be disjoint"
    );

    // Intra-binary A/A (B = 15, FPR <= alpha).
    assert_eq!(report.intra_binary_aa.blocks, 15);
    assert!(
        report.intra_binary_aa.fpr_within_alpha,
        "empirical FPR {} exceeded alpha {}",
        report.intra_binary_aa.empirical_fpr, report.intra_binary_aa.alpha
    );
    assert_eq!(report.intra_binary_aa.invalidated_host_blocks, 0);

    // Variance decomposition & class comparison.
    assert_eq!(
        report.variance.envp_padding_bytes,
        ENVP_PADDING_SIZES_BYTES.to_vec()
    );
    assert!(report.variance.sigma_exec >= 0.0);
    assert!(report.variance.sigma_build >= 0.0);
    assert!(report.variance.sigma_env >= 0.0);
    assert!(report.variance.sigma_total >= report.variance.sigma_exec);
    assert_eq!(
        report.class_comparison.dev_isolated_quiet_cores,
        vec![0, 1, 2, 3]
    );
    assert!(report.class_comparison.dev_to_strict_ratio > 0.0);

    // Self-check & persisted config round-trip.
    assert!(
        report.self_check.passed,
        "self-check failures: {:?}",
        report.self_check.failures
    );
    assert!(report.derived_config.blocks >= MIN_CALIBRATED_BLOCKS);
    assert!(json_path.is_file());
    let reloaded = load_calibration_from_path(&cfg_path).expect("reload written calibration.toml");
    assert_eq!(reloaded, report.derived_config);
}

#[test]
fn variance_decomposition_separates_exec_build_and_env_components() {
    let intra = vec![0.01, -0.01, 0.02, -0.02, 0.005, -0.005];
    let builds = vec![0.0, 0.03, -0.03];
    let envs = vec![0.0, 0.004, -0.004];
    let var = decompose_variance(&intra, &builds, &envs);
    assert!(var.sigma_exec > 0.0);
    assert!(var.sigma_build > var.sigma_env);
    let rss = (var.sigma_exec.powi(2) + var.sigma_build.powi(2) + var.sigma_env.powi(2)).sqrt();
    assert!((var.sigma_total - rss).abs() < 1e-12);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end Baseline 0 dry-run test verifies plan, self-check, release-gate, archive, checkpoint, reproduction command, and Innovation Brief together"
)]
fn baseline_0_dry_run_orchestrates_layers_release_gate_archive_checkpoint_and_brief() {
    let backend = MockHostBackend::quiet_linux(true);
    let dir = tempfile::tempdir().expect("tempdir");
    let lock_path = dir.path().join("b0.lock");
    let archive_dir = dir.path().join("private-archive");
    let checkpoint_path = dir.path().join("perf-checkpoints.jsonl");
    let brief_path = dir.path().join("innovation-brief.md");
    let json_path = dir.path().join("baseline-0.json");

    let req = Baseline0Request {
        candidate_version: "0.1.0-baseline0".to_owned(),
        commit: Some("deadbeef1234567890".to_owned()),
        calibration_config: None,
        dry_run: true,
        allow_dev_slot: false,
        allow_userspace_shaper: false,
        lock_path: Some(lock_path),
        archive_dir: Some(archive_dir.clone()),
        checkpoint_out: Some(checkpoint_path.clone()),
        brief_out: Some(brief_path.clone()),
        json_out: Some(json_path.clone()),
        reproduction_command: "just bench baseline-0 --dry-run".to_owned(),
    };

    let report = run_baseline_0_with_backend(&req, &backend).expect("baseline-0 dry-run");
    assert_eq!(report.schema_version, BASELINE_0_REPORT_SCHEMA_VERSION);
    assert!(report.dry_run);
    assert!(!report.publishable, "dry-run must never be publishable");

    // Layers 1-3 plan completeness.
    assert_eq!(
        report.plan.layer1_families.len(),
        BASELINE_0_LAYER1_FAMILIES.len()
    );
    assert_eq!(
        report.plan.layer2_foxhound_features,
        BASELINE_0_FOXHOUND_ABLATION_FEATURES
    );
    assert_eq!(
        report.plan.layer2_collie_controls,
        BASELINE_0_COLLIE_ABLATION_CONTROLS
    );
    assert_eq!(
        report.plan.layer2_collie_pages,
        vec!["/plain".to_owned(), "/ads".to_owned()]
    );
    assert_eq!(
        report.plan.layer2_extraction_templates,
        BASELINE_0_EXTRACTION_TEMPLATES
    );
    assert_eq!(report.plan.layer2_open_loop_targets.len(), 5);
    assert_eq!(report.plan.layer3_axes.len(), 3);
    assert_eq!(
        report.plan.layer3_network_profiles,
        NetworkLatencyProfile::BASELINE_0_PROFILES.to_vec()
    );
    assert_eq!(report.plan.network_shaper, NetworkShaperMode::KernelTcNetem);

    // Self-checks & release-gate baseline_established.
    assert!(
        report.self_check.passed,
        "baseline-0 self-check failures: {:?}",
        report.self_check.failures
    );
    assert_eq!(report.release_gate.decision, ReleaseGateDecisionKind::Pass);
    let established = report
        .release_gate
        .baseline_established
        .as_ref()
        .expect("release-gate must emit non-empty baseline_established");
    assert!(established.verified_cells >= 2);
    assert!(established.products.contains(&"foxhound".to_owned()));
    assert!(established.products.contains(&"collie".to_owned()));

    // #4180 Private archive bundle.
    let archive = report.archive.as_ref().expect("archive bundle written");
    assert!(!archive.public_claims_on_main);
    assert!(archive.trials_ndjson.is_file());
    assert!(archive.calibration_toml.is_file());
    assert!(archive.host_identity_json.is_file());
    assert!(archive.host_identity_md.is_file());
    assert!(archive.report_md.is_file());
    assert!(archive.innovation_brief_md.is_file());
    assert!(archive.manifest_json.is_file());

    // #4180 E-Divisive checkpoint JSONL compatibility.
    let ckpt_raw = std::fs::read_to_string(&checkpoint_path).expect("read checkpoint jsonl");
    let lines: Vec<&str> = ckpt_raw.lines().collect();
    assert_eq!(lines.len(), 1);
    let parsed_ckpt: EDivisiveCheckpoint =
        serde_json::from_str(lines[0]).expect("parse E-Divisive checkpoint JSONL");
    assert_eq!(
        parsed_ckpt.schema_version,
        EDIVISIVE_CHECKPOINT_SCHEMA_VERSION
    );
    assert_eq!(parsed_ckpt.commit, "deadbeef1234567890");
    assert_eq!(parsed_ckpt.kind, "milestone");
    assert!(!parsed_ckpt.metrics.is_empty());

    // #4180 Verbatim reproduction command extraction & smoke validation.
    let extracted_cmd = extract_reproduction_command(&report.report_markdown)
        .expect("reproduction command embedded in report.md");
    assert_eq!(extracted_cmd, report.smoke_reproduction_command);
    let tokens = parse_smoke_reproduction_command(&extracted_cmd)
        .expect("valid Layer 1 smoke reproduction command");
    assert_eq!(tokens[0], "just");
    assert_eq!(tokens[1], "bench");
    assert_eq!(tokens[2], "micro");

    // #4180 Innovation Brief ranking.
    assert!(brief_path.is_file());
    assert!(report.innovation_brief.ranked_bottlenecks.len() >= 2);
    assert_eq!(report.innovation_brief.ranked_bottlenecks[0].rank, 1);
    assert!(report.innovation_brief.markdown.contains("CPU·s"));
    assert!(report.innovation_brief.markdown.contains("RAM·GB·s"));
    assert!(
        report
            .innovation_brief
            .markdown
            .contains("$/1,000 verified")
    );
    assert!(report.innovation_brief.markdown.contains("On-CPU %"));
    assert!(report.innovation_brief.markdown.contains("Off-CPU %"));

    // Self-check must fail closed when a strict-exclusive trial is invalidated or fails oracle.
    let ndjson_raw = std::fs::read_to_string(&archive.trials_ndjson).expect("read trials.ndjson");
    let mut poisoned = parse_ndjson(&ndjson_raw).expect("parse archived ndjson");
    poisoned[0].invalidation = InvalidationState::InvalidatedHost {
        reason: "cpu busy".to_owned(),
    };
    poisoned[0].same_work_ok = false;
    poisoned[0].oracle_ok = false;
    let bad_check = run_baseline_0_self_checks(
        &poisoned,
        &report.release_gate,
        ExecutionClass::StrictExclusive,
    );
    assert!(!bad_check.passed);
    assert!(!bad_check.zero_invalidated_host_blocks);
    assert!(!bad_check.all_same_work_ok);
    assert!(!bad_check.all_oracle_ok);

    assert!(json_path.is_file());
}

#[test]
fn baseline_0_fails_closed_when_tc_netem_unavailable_and_userspace_not_allowed() {
    let backend = MockHostBackend::quiet_linux(false);
    let dir = tempfile::tempdir().expect("tempdir");
    let req = Baseline0Request {
        dry_run: true,
        allow_userspace_shaper: false,
        lock_path: Some(dir.path().join("b0-netem.lock")),
        ..Baseline0Request::default()
    };
    let err = run_baseline_0_with_backend(&req, &backend)
        .expect_err("baseline-0 must fail closed without kernel tc netem");
    assert!(
        err.to_string()
            .contains(HostFailureStatus::UnsupportedOnOs.code()),
        "expected unsupported_on_os, got: {err}"
    );
}
