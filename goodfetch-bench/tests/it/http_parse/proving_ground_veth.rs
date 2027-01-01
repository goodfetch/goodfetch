//! Linux integration tests exercising real symmetric `veth`/`IFB` `tc netem`
//! `goodfetch-proving-ground` observation resets and `compare --network-profile rtt-20 --netem`
//! through public `goodfetch-bench` interfaces (#4741).

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::{Child, ChildStdout, Stdio};
use std::time::Duration;

use goodfetch_bench::adapter::{AdapterItem, AdapterTrialOutput, AdapterTrialSpec};
use goodfetch_bench::backend::{HostBackend, IdentityContext};
use goodfetch_bench::compare::{
    CampaignTier, CompareRequest, run_competitive_campaign_with_backend,
};
use goodfetch_bench::competitor::{LifecycleKind, default_registry_dir};
use goodfetch_bench::identity::{HostIdentity, HostSystemMetadata};
use goodfetch_bench::network::{
    NetAdminPrivilege, NetworkShapingCapabilities, VethIfbShaper, WanProfileSpec,
};
use goodfetch_bench::proving_ground::{
    ProvingGroundHandle, ProvingGroundLaunchOptions, build_veth_serve_command_args,
    resolve_proving_ground_bin,
};
use goodfetch_bench::session::format_utc_now;
use goodfetch_bench::trial_schema::{InvalidationState, parse_ndjson};
use goodfetch_bench::types::{
    CommandSpec, CoreIsolationMode, CpuUsage, ExecutionClass, HostCapabilities, HostError,
    HostProbe, MemorySample, Metric, NetworkLatencyProfile, NetworkShaperMode,
    OptionalCapabilities, OptionalCapabilityState, PageCacheMode, ProcessTreeUsage, RunTermination,
    ThermalState, TransparentHugePagesState, WorkloadRun,
};
use goodfetch_test_support::ServeLine;
use rstest::rstest;
use tempfile::TempDir;

fn require_veth_netem(context: &str) -> Option<NetworkShapingCapabilities> {
    let caps = NetworkShapingCapabilities::probe();
    if !caps.is_ready() {
        crate::skip_or_fail_missing_tool(context, &caps.missing_reasons().join("; "));
        return None;
    }
    Some(caps)
}

/// RAII guard for a `goodfetch-proving-ground` child spawned inside an
/// ephemeral `VethIfbShaper` network namespace via public APIs.
struct NetnsProvingGroundGuard {
    shaper: VethIfbShaper,
    child: Child,
    _stdout: BufReader<ChildStdout>,
}

impl Drop for NetnsProvingGroundGuard {
    fn drop(&mut self) {
        self.shaper.terminate_netns_processes();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_netns_proving_ground(
    spec: WanProfileSpec,
    privilege: NetAdminPrivilege,
    allowed_reset_peer: Option<IpAddr>,
) -> (NetnsProvingGroundGuard, SocketAddr) {
    let program = resolve_proving_ground_bin(None).expect("resolve proving-ground binary");
    let shaper = VethIfbShaper::create(spec, privilege).expect("create veth/IFB netns");
    let bind_addr = shaper.topology().server_bind_addr();
    let mut args = build_veth_serve_command_args(4741, &bind_addr);
    if let Some(peer) = allowed_reset_peer {
        args.push("--allow-reset-peer".to_owned());
        args.push(peer.to_string());
    }
    let mut child = shaper
        .build_netns_command(&program, &args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn proving-ground inside veth netns");
    let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut line = String::new();
    stdout
        .read_line(&mut line)
        .expect("read serve line from proving-ground");
    let serve_line: ServeLine =
        serde_json::from_str(line.trim()).expect("valid ServeLine JSON from proving-ground");
    let address = serve_line.address;
    (
        NetnsProvingGroundGuard {
            shaper,
            child,
            _stdout: stdout,
        },
        address,
    )
}

#[test]
fn veth_rtt20_netem_reset_observations_succeeds_and_clears_state() {
    let Some(caps) = require_veth_netem("veth rtt-20 netem observations reset") else {
        return;
    };
    let spec = WanProfileSpec::for_profile(NetworkLatencyProfile::Rtt20).expect("rtt-20");
    let pg = ProvingGroundHandle::start_for_execution_class(
        4741,
        None,
        ExecutionClass::StrictExclusive,
        NetworkLatencyProfile::Rtt20,
        NetworkShaperMode::KernelTcNetem,
        Some(spec),
        &caps,
    )
    .expect("start Proving ground over symmetric veth/IFB netem");

    let (status, _) = pg
        .http_get(Some("catalog.test"), "/catalog/1")
        .expect("HTTP GET over shaped veth/IFB link succeeds");
    assert_eq!(status, 200);
    let before = pg.observations().expect("read observations before reset");
    assert!(
        before["requests"]
            .as_array()
            .is_some_and(|reqs| !reqs.is_empty()),
        "expected recorded request before reset: {before}"
    );

    pg.reset_observations()
        .expect("POST /observations/reset succeeds over harness veth/IFB peer");

    let after = pg.observations().expect("read observations after reset");
    assert_eq!(
        after["requests"].as_array().map(Vec::len),
        Some(0),
        "observations must be cleared after reset: {after}"
    );
}

#[test]
fn veth_rtt20_netem_benchmark_observations_reset_clears_counters() {
    let Some(caps) = require_veth_netem("veth rtt-20 netem benchmark observations reset") else {
        return;
    };
    let spec = WanProfileSpec::for_profile(NetworkLatencyProfile::Rtt20).expect("rtt-20");
    let options = ProvingGroundLaunchOptions {
        network_profile: NetworkLatencyProfile::Rtt20,
        shaper_mode: NetworkShaperMode::KernelTcNetem,
        benchmark_observations: true,
        ..ProvingGroundLaunchOptions::default()
    };
    let pg = ProvingGroundHandle::start_for_execution_class_with_options(
        4741,
        None,
        ExecutionClass::StrictExclusive,
        &options,
        Some(spec),
        &caps,
    )
    .expect("start benchmark-observations Proving ground over veth/IFB netem");

    let (status, _) = pg
        .http_get(Some("catalog.test"), "/catalog/1")
        .expect("HTTP GET over shaped veth/IFB link succeeds");
    assert_eq!(status, 200);
    let before = pg.observations().expect("read benchmark observations");
    assert_eq!(before["mode"], "benchmark_counters", "{before}");
    assert_eq!(before["total_requests"], 1, "{before}");

    pg.reset_observations()
        .expect("POST /observations/reset succeeds in benchmark_counters mode over veth");

    let after = pg
        .observations()
        .expect("read benchmark observations after reset");
    assert_eq!(after["total_requests"], 0, "{after}");
}

#[rstest]
#[case::without_allow_reset_peer(None)]
#[case::with_different_allow_reset_peer(Some(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1))))]
fn veth_rtt20_netem_refuses_reset_from_unauthorized_non_loopback_peer(
    #[case] allowed_reset_peer: Option<IpAddr>,
) {
    let Some(caps) = require_veth_netem("veth rtt-20 netem unauthorized reset refusal") else {
        return;
    };
    let spec = WanProfileSpec::for_profile(NetworkLatencyProfile::Rtt20).expect("rtt-20");
    let (_guard, address) = spawn_netns_proving_ground(spec, caps.privilege, allowed_reset_peer);
    let pg = ProvingGroundHandle::connect(address);

    let (status, _) = pg
        .http_get(Some("catalog.test"), "/catalog/1")
        .expect("HTTP GET over veth succeeds");
    assert_eq!(status, 200);

    let err = pg
        .reset_observations()
        .expect_err("unauthorized veth peer must be refused with 403");
    let msg = err.to_string();
    assert!(
        msg.contains("HTTP 403") && msg.contains("observations_reset_refused"),
        "expected 403 observations_reset_refused (allowed_reset_peer={allowed_reset_peer:?}), got: {msg}"
    );

    let after = pg
        .observations()
        .expect("read observations after refused reset");
    assert!(
        after["requests"]
            .as_array()
            .is_some_and(|reqs| !reqs.is_empty()),
        "refused reset must preserve recorded observations: {after}"
    );
}

/// Lightweight [`HostBackend`] for the `compare --network-profile rtt-20 --netem`
/// regression test: advertises the host's real `veth`/`IFB` `tc netem`
/// capability, returns quiet host probes, and executes each mock cold trial by
/// issuing a real HTTP GET against the shaped `veth` Proving ground address.
struct VethCompareBackend {
    net_caps: NetworkShapingCapabilities,
}

impl VethCompareBackend {
    fn new(net_caps: NetworkShapingCapabilities) -> Self {
        Self { net_caps }
    }

    fn quiet_probe() -> HostProbe {
        HostProbe {
            cpu_idle_percent: Some(98.5),
            cpu_psi_some_avg10: Some(0.1),
            memory_psi_some_avg10: Some(0.0),
            memory_available_percent: Some(75.0),
            memory_pressure_critical: false,
            io_psi_some_avg10: Some(0.1),
            disk_busy_percent: Some(1.0),
            thermal_state: ThermalState::Nominal,
            reserved_cores_idle_percent: Some(98.5),
            thp_state: TransparentHugePagesState::Madvise,
            active_conflicting_processes: Vec::new(),
        }
    }
}

impl HostBackend for VethCompareBackend {
    fn capabilities(&self) -> HostCapabilities {
        HostCapabilities {
            os: "linux".to_owned(),
            core_isolation: CoreIsolationMode::LinuxCgroupCpuset,
            can_evict_executable_page_cache: true,
            can_use_tc_netem: self.net_caps.is_ready(),
            supports_uncached_data_reads: true,
            optional: OptionalCapabilities {
                perf_event_paranoid: OptionalCapabilityState::Unavailable {
                    reason: "test".to_owned(),
                },
                cgroup_v2: OptionalCapabilityState::Unavailable {
                    reason: "test".to_owned(),
                },
                tc_netem: self.net_caps.to_optional_state(),
                valgrind: OptionalCapabilityState::Unavailable {
                    reason: "test".to_owned(),
                },
                samply: OptionalCapabilityState::Unavailable {
                    reason: "test".to_owned(),
                },
            },
        }
    }

    fn probe(&self) -> Result<HostProbe, HostError> {
        Ok(Self::quiet_probe())
    }

    fn probe_reserved_cores(&self, _reserved_cores: &[u32]) -> Result<HostProbe, HostError> {
        Ok(Self::quiet_probe())
    }

    fn build_identity(&self, ctx: &IdentityContext) -> Result<HostIdentity, HostError> {
        Ok(HostIdentity::from_parts(
            HostSystemMetadata {
                hardware: "Test Linux veth/IFB Host".to_owned(),
                os: "Linux".to_owned(),
                kernel: "6.8.0".to_owned(),
                arch: std::env::consts::ARCH.to_owned(),
                cpu_model: "Test CPU".to_owned(),
                cpu_stepping: Some("1".to_owned()),
                cpu_microcode: Some("0x1".to_owned()),
                logical_cpus: 8,
                physical_memory_bytes: Some(32 * 1024 * 1024 * 1024),
                smt_enabled: Some(true),
                numa_nodes: Some(1),
                cpu_governor: Some("performance".to_owned()),
                turbo_enabled: Some(false),
                hostname: Some("test-veth-host".to_owned()),
                captured_at: Some(format_utc_now()),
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

    fn run_workload(&self, spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
        let spec_pos = spec
            .args
            .iter()
            .position(|a| a == "--spec")
            .expect("--spec flag present");
        let spec_path = &spec.args[spec_pos + 1];
        let raw_spec = std::fs::read_to_string(spec_path).expect("read AdapterTrialSpec");
        let trial_spec: AdapterTrialSpec =
            serde_json::from_str(&raw_spec).expect("parse AdapterTrialSpec");

        let pg_addr: SocketAddr = trial_spec
            .proving_ground_addr
            .parse()
            .expect("parse proving_ground_addr");
        assert!(
            !pg_addr.ip().is_loopback(),
            "compare --network-profile rtt-20 --netem must target non-loopback veth peer, got {pg_addr}"
        );
        let pg = ProvingGroundHandle::connect(pg_addr);

        let before = pg
            .observations()
            .expect("read observations at start of trial");
        assert_eq!(
            before["requests"].as_array().map(Vec::len),
            Some(0),
            "compare's POST /observations/reset must clear previous block observations before each trial: {before}"
        );

        let parsed_url = url::Url::parse(&trial_spec.seed_url).expect("parse seed_url");
        let host = parsed_url.host_str().expect("seed_url host");
        let path = parsed_url.path();
        let (status, body) = pg
            .http_get(Some(host), path)
            .expect("HTTP GET over shaped veth/IFB link succeeds");
        assert_eq!(status, 200);

        let out_pos = spec
            .args
            .iter()
            .position(|a| a == "--out")
            .expect("--out flag present");
        let out_path = &spec.args[out_pos + 1];
        let payload = AdapterTrialOutput {
            ok: true,
            error: None,
            pages_fetched: trial_spec.expected_pages,
            items: vec![AdapterItem {
                url: trial_spec.seed_url,
                status,
                title: None,
                main_text: None,
                format: None,
                fields: None,
                script_marker: None,
                rendered_page: None,
                bytes: body.len() as u64,
            }],
            browser_launched: false,
            elapsed_ms: 25.0,
            collie_actions: None,
            delivery_timing: None,
            handler_calls: None,
            handled_mode: None,
            rendered_lifetime: None,
            teardown_error: None,
            container_pod: None,
            http_client: crate::common::fixture_client(
                &trial_spec.scenario,
                trial_spec.concurrency,
                trial_spec.timeout_ms,
            ),
        };
        std::fs::write(
            out_path,
            serde_json::to_vec(&payload).expect("encode AdapterTrialOutput"),
        )
        .expect("write out.json");

        Ok(WorkloadRun {
            launch_unix_micros: None,
            termination: RunTermination::Exited { code: Some(0) },
            usage: ProcessTreeUsage {
                wall_seconds: 0.025,
                cpu: Metric::Measured(CpuUsage {
                    user_seconds: 0.005,
                    system_seconds: 0.001,
                }),
                peak_memory_bytes: Metric::Measured(1024 * 1024),
                ram_gb_seconds: Metric::Measured(0.000_025),
                memory_samples: 1,
                memory_sample: MemorySample::not_applicable(),
                processes_observed: 1,
            },
            surviving_children: 0,
        })
    }
}

fn write_mock_competitor(registry_dir: &Path, name: &str, exe: &str) {
    let comp_dir = registry_dir.join(name);
    std::fs::create_dir_all(&comp_dir).expect("create mock competitor dir");
    let exe_json = serde_json::to_string(exe).expect("quote exe");
    let manifest = format!(
        r#"name = "{name}"
display_name = "Mock {name}"
ecosystem = "rust"
tier = "core"
version = "0.0.0"
lockfile = "competitor.toml"
license = "MIT"
homepage = "https://example.test"
lifecycles = ["cold"]

[build_cmd]
default = []

[run_cmd]
default = [{exe_json}]

[profiles.base_matched]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[profiles.peak_default]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[profiles.peak_matched]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[scenarios.raw]
supported = true
guarantees = []
"#
    );
    std::fs::write(comp_dir.join("competitor.toml"), manifest).expect("write manifest");
}

#[test]
fn compare_rtt20_netem_resets_observations_over_veth_peer() {
    let Some(caps) =
        require_veth_netem("compare --network-profile rtt-20 --netem reset regression")
    else {
        return;
    };
    let dir = TempDir::new().expect("tempdir");
    let registry = default_registry_dir(dir.path());
    let exe = std::env::current_exe()
        .expect("current exe")
        .to_string_lossy()
        .into_owned();
    write_mock_competitor(&registry, "mock-veth-cold", &exe);
    crate::common::pin_fixture_registry(dir.path());

    let ndjson_path = dir.path().join("compare-veth-reset.ndjson");
    let backend = VethCompareBackend::new(caps);
    let req = CompareRequest {
        campaign: "veth-reset-regression".to_owned(),
        tier: CampaignTier::Core,
        competitors: vec!["mock-veth-cold".to_owned()],
        exclude_competitors: Vec::new(),
        scenarios: vec!["raw".to_owned()],
        blocks: 2,
        warmup_iterations: 0,
        pages: 1,
        concurrency: 1,
        lifecycle: LifecycleKind::Cold,
        include_base_default: false,
        allow_dev_slot: false,
        quiet_cores: Vec::new(),
        allow_invalidated_artifact: false,
        network_profile: NetworkLatencyProfile::Rtt20,
        netem: true,
        seed: 4741,
        trial_timeout: Duration::from_secs(15),
        workspace_root: Some(dir.path().to_path_buf()),
        base_bin: None,
        peak_bin: None,
        registry_dir: Some(registry),
        lock_path: Some(dir.path().join("compare-veth-reset.lock")),
        proving_ground_bin: None,
        reproduction_command: "goodfetch-bench compare --network-profile rtt-20 --netem".to_owned(),
        ndjson_out: Some(ndjson_path.clone()),
        redo_ledger: None,
        redo_reason: None,
        collie_ablation: None,
        online_config: None,
        json_out: None,
    };

    let report = run_competitive_campaign_with_backend(&req, &backend)
        .expect("compare --network-profile rtt-20 --netem must reset observations over veth peer");
    let raw_ndjson = std::fs::read_to_string(&ndjson_path).expect("read compare ndjson");
    let records = parse_ndjson(&raw_ndjson).expect("parse compare ndjson");
    assert_eq!(records.len(), 6);
    assert_eq!(report.total_trial_records, records.len());
    assert!(
        records.iter().all(|r| r.failed_reason.is_none()
            && r.same_work_ok
            && r.oracle_ok
            && r.invalidation == InvalidationState::Valid),
        "every veth rtt-20 netem trial must pass cleanly: {records:?}"
    );
    assert_eq!(report.execution_class, ExecutionClass::StrictExclusive);
    assert_eq!(
        report.host.network_shaper_mode,
        NetworkShaperMode::KernelTcNetem
    );
    assert_eq!(
        report.targets_summary.cell.network_profile,
        NetworkLatencyProfile::Rtt20
    );
    assert!(
        report
            .views
            .iter()
            .all(|v| v.invalidation == InvalidationState::Valid),
        "expected valid views across veth rtt-20 netem blocks: {:?}",
        report.views
    );
}
