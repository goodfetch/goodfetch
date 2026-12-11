//! End-to-end Linux `HostBackend` integration tests exercising the real
//! parent-and-child fixture executable (#4153).
#![expect(
    unsafe_code,
    reason = "verifies zero surviving child PIDs via libc::kill(pid, 0)"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use goodfetch_bench::adapter::{AdapterError, AdapterTrialSpec, WarmAdapterSession};
use goodfetch_bench::competitor::{
    CompileAxis, GuaranteeAxis, LoadedCompetitor, ProfileMapping, load_competitor_dir,
};
use goodfetch_bench::{
    CommandSpec, ExecutionClass, HostBackend, HostCapabilities, HostError, HostFailureStatus,
    HostIdentity, HostLockManager, HostProbe, IdentityContext, LinuxHostBackend, Metric,
    NetworkShaperMode, OptimizationFlag, OptionalCapabilityState, PageCacheMode, PgoDisclosure,
    RunTermination, WorkloadRun,
};

fn fixture_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_bench_tree_fixture"))
}

fn is_pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 queries process existence without delivering a signal.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        && let Some((_, rest)) = stat.rsplit_once(')')
        && rest.split_whitespace().next() == Some("Z")
    {
        return false;
    }
    true
}

#[test]
fn linux_backend_measures_whole_process_tree_and_builds_identity() {
    let backend = LinuxHostBackend::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("child.pid");
    let lock_path = HostLockManager::lock_path_in(dir.path());
    let _lock = HostLockManager::acquire(&lock_path, "linux-it-tree").expect("acquire lock");

    let spec = CommandSpec {
        program: fixture_exe(),
        args: vec![
            "--pid-file".to_owned(),
            pid_file.to_string_lossy().into_owned(),
            "--alloc-mib".to_owned(),
            "8".to_owned(),
            "--cpu-ms".to_owned(),
            "100".to_owned(),
            "--hold-ms".to_owned(),
            "150".to_owned(),
        ],
        cwd: None,
        env: BTreeMap::new(),
        timeout: Duration::from_secs(10),
        page_cache: PageCacheMode::Warm,
        pinned_cores: vec![0, 1],
        sample_interval: Duration::from_millis(15),
    };

    let run = backend.run_workload(&spec).expect("run workload on Linux");

    assert_eq!(run.termination, RunTermination::Exited { code: Some(0) });
    assert_eq!(run.surviving_children, 0);
    assert!(
        run.usage
            .cpu
            .copied_value()
            .is_some_and(|c| c.total_seconds() > 0.01),
        "expected measurable CPU·s, got {:?}",
        run.usage.cpu
    );
    assert!(
        run.usage.peak_memory_bytes.copied_value().unwrap_or(0) >= 6 * 1024 * 1024,
        "expected >= 6 MiB peak memory across parent+child, got {:?}",
        run.usage.peak_memory_bytes
    );
    assert!(
        run.usage
            .ram_gb_seconds
            .copied_value()
            .is_some_and(|v| v > 0.0),
        "expected positive RAM·GB·s, got {:?}",
        run.usage.ram_gb_seconds
    );
    assert!(
        run.usage.memory_samples >= 1,
        "expected at least one memory sample"
    );
    assert!(
        run.usage
            .memory_sample
            .sum_pss_bytes
            .copied_value()
            .unwrap_or(0)
            > 0,
        "expected smaps_rollup sum(PSS) reading, got {:?}",
        run.usage.memory_sample
    );

    let child_pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("fixture wrote child pid")
        .trim()
        .parse()
        .expect("valid child pid");
    assert!(
        !is_pid_alive(child_pid),
        "child PID {child_pid} must not survive clean exit"
    );

    // Probe and HostIdentity card.
    let probe = backend.probe().expect("Linux probe");
    assert!(probe.cpu_idle_percent.is_some());
    assert!(probe.memory_available_percent.is_some());

    let identity = backend
        .build_identity(&IdentityContext {
            allocator: "mimalloc".to_owned(),
            build_profile: "release".to_owned(),
            pgo: PgoDisclosure::Disabled,
            symbol_ordering: OptimizationFlag::Disabled,
            pinned_versions: BTreeMap::from([("goodfetch".to_owned(), "0.0.0".to_owned())]),
            execution_class: ExecutionClass::StrictExclusive,
            core_assignment: None,
            page_cache_mode: PageCacheMode::Cold,
            network_shaper_mode: NetworkShaperMode::ProvingGroundUserSpace,
            reproduction_command: "goodfetch-bench run".to_owned(),
        })
        .expect("build Linux HostIdentity");
    assert_eq!(identity.capabilities.os, "linux");
    assert!(identity.capabilities.can_evict_executable_page_cache);
    assert!(identity.hard.physical_memory_bytes.unwrap_or(0) > 0);
    assert!(identity.host_hard_hash.starts_with("sha256:"));
    assert_eq!(identity.host_hard_hash, identity.hard.host_hard_hash());
}

#[test]
fn linux_cold_wall_clock_is_decoupled_from_memory_sampler_interval() {
    let backend = LinuxHostBackend::new();
    // Run a very fast sub-25ms executable with a large 200ms memory sampler interval.
    // Because exit detection uses blocking waitid(WNOWAIT) on a dedicated waiter thread,
    // wall_seconds must reflect actual execution time rather than quantizing to 200ms.
    let spec = CommandSpec {
        program: PathBuf::from("/bin/true"),
        args: Vec::new(),
        cwd: None,
        env: BTreeMap::new(),
        timeout: Duration::from_secs(5),
        page_cache: PageCacheMode::Cold,
        pinned_cores: Vec::new(),
        sample_interval: Duration::from_millis(200),
    };

    let run = backend.run_workload(&spec).expect("run fast cold command");
    assert_eq!(run.termination, RunTermination::Exited { code: Some(0) });
    assert_eq!(run.surviving_children, 0);
    assert!(
        run.usage.wall_seconds < 0.15,
        "sub-25ms cold workload wall_seconds ({:.4}s) must not be quantized to 200ms sample_interval",
        run.usage.wall_seconds
    );
}

#[test]
fn linux_backend_timeout_kills_entire_process_tree_leaving_zero_orphans() {
    let backend = LinuxHostBackend::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("orphan-check.pid");

    let spec = CommandSpec {
        program: fixture_exe(),
        args: vec![
            "--pid-file".to_owned(),
            pid_file.to_string_lossy().into_owned(),
            "--alloc-mib".to_owned(),
            "4".to_owned(),
            "--cpu-ms".to_owned(),
            "20".to_owned(),
            "--hold-ms".to_owned(),
            "20000".to_owned(),
        ],
        cwd: None,
        env: BTreeMap::new(),
        timeout: Duration::from_millis(500),
        page_cache: PageCacheMode::Cold,
        pinned_cores: Vec::new(),
        sample_interval: Duration::from_millis(20),
    };

    let run = backend
        .run_workload(&spec)
        .expect("timeout run returns structured WorkloadRun");

    assert_eq!(run.termination, RunTermination::TimedOut);
    assert_eq!(run.surviving_children, 0);

    let child_pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("fixture wrote child pid before timeout")
        .trim()
        .parse()
        .expect("valid child pid");
    assert!(
        !is_pid_alive(child_pid),
        "child PID {child_pid} must be terminated atomically with zero orphans"
    );
}

fn load_warm_fixture_competitor(dir: &std::path::Path) -> (LoadedCompetitor, ProfileMapping) {
    let comp_dir = dir.join("warm-fixture");
    std::fs::create_dir_all(&comp_dir).expect("create fixture competitor dir");
    let exe = serde_json::to_string(&fixture_exe().to_string_lossy().into_owned())
        .expect("quote fixture path");
    let manifest = format!(
        r#"name = "warm-fixture"
display_name = "Warm Fixture"
ecosystem = "rust"
tier = "core"
version = "0.0.0"
lockfile = "competitor.toml"
license = "MIT"
homepage = "https://example.test"
lifecycles = ["cold", "warm"]

[build_cmd]
default = []

[run_cmd]
default = [{exe}]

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
guarantees = ["no-browser-on-http"]
"#
    );
    std::fs::write(comp_dir.join("competitor.toml"), manifest).expect("write manifest");
    let loaded = load_competitor_dir(&comp_dir, dir).expect("load fixture competitor");
    let profile = loaded
        .manifest
        .profiles
        .get(CompileAxis::Base, GuaranteeAxis::Matched)
        .expect("base_matched profile")
        .clone();
    (loaded, profile)
}

fn warm_fixture_spec(extra: BTreeMap<String, serde_json::Value>) -> AdapterTrialSpec {
    AdapterTrialSpec {
        scenario: "raw".to_owned(),
        seed_url: "http://127.0.0.1:8080/".to_owned(),
        proving_ground_addr: "127.0.0.1:8080".to_owned(),
        expected_pages: 1,
        concurrency: 1,
        compile_axis: CompileAxis::Base,
        guarantee_axis: GuaranteeAxis::Matched,
        profile_name: "base-matched".to_owned(),
        respect_robots: false,
        render_js: false,
        extract_main_content: false,
        timeout_ms: 15_000,
        extra,
    }
}

struct NoCgroupLinuxBackend {
    inner: LinuxHostBackend,
}

impl HostBackend for NoCgroupLinuxBackend {
    fn capabilities(&self) -> HostCapabilities {
        let mut caps = self.inner.capabilities();
        caps.optional.cgroup_v2 = OptionalCapabilityState::Unavailable {
            reason: "simulated missing systemd-run --user".to_owned(),
        };
        caps
    }

    fn probe(&self) -> Result<HostProbe, HostError> {
        self.inner.probe()
    }

    fn build_identity(&self, ctx: &IdentityContext) -> Result<HostIdentity, HostError> {
        self.inner.build_identity(ctx)
    }

    fn prepare_page_cache(
        &self,
        executable: &std::path::Path,
        mode: PageCacheMode,
    ) -> Result<(), HostError> {
        self.inner.prepare_page_cache(executable, mode)
    }

    fn run_workload(&self, spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
        self.inner.run_workload(spec)
    }
}

#[test]
fn linux_warm_cgroup_v2_captures_process_group_child_memory_and_count() {
    let backend = LinuxHostBackend::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("warm-pgroup-child.pid");
    let (comp, profile) = load_warm_fixture_competitor(dir.path());

    let mut session = WarmAdapterSession::start_with_class(
        &backend,
        &comp,
        &profile,
        &[],
        PageCacheMode::Unchanged,
        Duration::from_secs(10),
        ExecutionClass::StrictExclusive,
    )
    .expect("start warm session inside Linux cgroup v2");

    let mut extra = BTreeMap::new();
    extra.insert("child_alloc_mib".to_owned(), serde_json::json!(24));
    extra.insert("child_cpu_ms".to_owned(), serde_json::json!(80));
    extra.insert("child_hold_ms".to_owned(), serde_json::json!(250));
    extra.insert("child_new_pgroup".to_owned(), serde_json::json!(true));
    extra.insert(
        "pid_file".to_owned(),
        serde_json::json!(pid_file.to_string_lossy().into_owned()),
    );

    let exec = session
        .run_trial("warm-pgroup-1", &warm_fixture_spec(extra))
        .expect("run warm trial");
    assert_eq!(exec.termination, RunTermination::Exited { code: Some(0) });
    assert!(
        exec.usage.processes_observed >= 2,
        "warm cgroup v2 must observe parent + process_group(0) child (>= 2), got {}",
        exec.usage.processes_observed
    );
    let min_child_bytes = 18 * 1024 * 1024;
    assert!(
        matches!(exec.usage.memory_sample.sum_pss_bytes, Metric::Measured(v) if v >= min_child_bytes),
        "expected Measured sum(PSS) >= 18 MiB capturing process_group(0) child, got {:?}",
        exec.usage.memory_sample.sum_pss_bytes
    );
    assert!(
        matches!(exec.usage.memory_sample.sum_uss_bytes, Metric::Measured(v) if v >= min_child_bytes),
        "expected Measured sum(USS) >= 18 MiB, got {:?}",
        exec.usage.memory_sample.sum_uss_bytes
    );
    assert!(
        matches!(exec.usage.memory_sample.cgroup_working_set_bytes, Metric::Measured(v) if v >= min_child_bytes),
        "expected Measured cgroup working set (memory.current - inactive_file) >= 18 MiB, got {:?}",
        exec.usage.memory_sample.cgroup_working_set_bytes
    );
    assert!(
        matches!(exec.usage.memory_sample.cgroup_peak_bytes, Metric::Measured(v) if v >= min_child_bytes),
        "expected Measured memory.peak >= 18 MiB, got {:?}",
        exec.usage.memory_sample.cgroup_peak_bytes
    );
    assert!(
        matches!(exec.usage.cpu, Metric::Measured(c) if c.total_seconds() > 0.01),
        "expected Measured cgroup cpu.stat delta > 0.01s, got {:?}",
        exec.usage.cpu
    );
    assert!(
        matches!(exec.usage.ram_gb_seconds, Metric::Measured(v) if v > 0.0),
        "expected Measured RAM·GB·s > 0, got {:?}",
        exec.usage.ram_gb_seconds
    );

    let survivors = session.close();
    assert_eq!(survivors, 0, "clean warm shutdown must report 0 survivors");
    let child_pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("child pid written")
        .trim()
        .parse()
        .expect("valid child pid");
    assert!(!is_pid_alive(child_pid));
}

#[test]
fn linux_warm_absent_cgroup_v2_fails_closed_strict_and_emits_partial_dev_isolated() {
    let backend = NoCgroupLinuxBackend {
        inner: LinuxHostBackend::new(),
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let (comp, profile) = load_warm_fixture_competitor(dir.path());

    // StrictExclusive must fail closed with UnsupportedOnOs when cgroup v2 is unavailable.
    let err = match WarmAdapterSession::start_with_class(
        &backend,
        &comp,
        &profile,
        &[],
        PageCacheMode::Unchanged,
        Duration::from_secs(10),
        ExecutionClass::StrictExclusive,
    ) {
        Ok(session) => {
            let _ = session.close();
            panic!("strict-exclusive warm session without cgroup v2 must fail closed");
        }
        Err(err) => err,
    };
    assert!(
        matches!(
            err,
            AdapterError::Host(ref host_err)
                if host_err.failure_status() == Some(HostFailureStatus::UnsupportedOnOs)
        ),
        "expected Host(UnsupportedOnOs), got {err:?}"
    );

    // DevIsolated falls back to recursive /proc children traversal (never pgid-filtered)
    // and tags emitted telemetry Metric::Partial.
    let mut session = WarmAdapterSession::start_with_class(
        &backend,
        &comp,
        &profile,
        &[],
        PageCacheMode::Unchanged,
        Duration::from_secs(10),
        ExecutionClass::DevIsolated,
    )
    .expect("dev-isolated warm fallback starts cleanly");

    let mut extra = BTreeMap::new();
    extra.insert("child_alloc_mib".to_owned(), serde_json::json!(24));
    extra.insert("child_cpu_ms".to_owned(), serde_json::json!(80));
    extra.insert("child_hold_ms".to_owned(), serde_json::json!(250));
    extra.insert("child_new_pgroup".to_owned(), serde_json::json!(true));

    let exec = session
        .run_trial("warm-dev-fallback-1", &warm_fixture_spec(extra))
        .expect("run dev-isolated warm trial");
    assert_eq!(exec.termination, RunTermination::Exited { code: Some(0) });
    assert!(
        exec.usage.processes_observed >= 2,
        "dev-isolated recursive /proc traversal must not be pgid-filtered (>= 2), got {}",
        exec.usage.processes_observed
    );
    let min_child_bytes = 18 * 1024 * 1024;
    assert!(
        matches!(exec.usage.peak_memory_bytes, Metric::Partial { value, .. } if value >= min_child_bytes),
        "expected Partial peak_memory_bytes >= 18 MiB, got {:?}",
        exec.usage.peak_memory_bytes
    );
    assert!(
        matches!(exec.usage.memory_sample.sum_pss_bytes, Metric::Partial { value, .. } if value >= min_child_bytes),
        "expected Partial sum(PSS) >= 18 MiB, got {:?}",
        exec.usage.memory_sample.sum_pss_bytes
    );
    assert!(
        matches!(exec.usage.cpu, Metric::Partial { .. }),
        "expected Partial cpu metric in dev-isolated fallback, got {:?}",
        exec.usage.cpu
    );
    assert!(
        matches!(exec.usage.ram_gb_seconds, Metric::Partial { .. }),
        "expected Partial ram_gb_seconds metric in dev-isolated fallback, got {:?}",
        exec.usage.ram_gb_seconds
    );
    assert_eq!(session.close(), 0);
}

#[test]
fn linux_warm_close_detects_leaked_pgroup_descendant_and_kills_via_cgroup_kill() {
    let backend = LinuxHostBackend::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("warm-leaked-child.pid");
    let (comp, profile) = load_warm_fixture_competitor(dir.path());

    let mut session = WarmAdapterSession::start_with_class(
        &backend,
        &comp,
        &profile,
        &[],
        PageCacheMode::Unchanged,
        Duration::from_secs(10),
        ExecutionClass::StrictExclusive,
    )
    .expect("start warm session inside Linux cgroup v2");

    let mut extra = BTreeMap::new();
    extra.insert("child_alloc_mib".to_owned(), serde_json::json!(8));
    extra.insert("child_cpu_ms".to_owned(), serde_json::json!(20));
    extra.insert("child_hold_ms".to_owned(), serde_json::json!(30_000));
    extra.insert("child_new_pgroup".to_owned(), serde_json::json!(true));
    extra.insert("leak_child".to_owned(), serde_json::json!(true));
    extra.insert(
        "pid_file".to_owned(),
        serde_json::json!(pid_file.to_string_lossy().into_owned()),
    );

    let exec = session
        .run_trial("warm-leak-1", &warm_fixture_spec(extra))
        .expect("run leaking warm trial");
    assert_eq!(exec.termination, RunTermination::Exited { code: Some(0) });

    let leaked_pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("leaked child pid written")
        .trim()
        .parse()
        .expect("valid leaked pid");
    assert!(
        is_pid_alive(leaked_pid),
        "leaked child PID {leaked_pid} must be alive before close()"
    );

    let survivors = session.close();
    assert!(
        survivors >= 1,
        "close() must report non-zero surviving_children for leaked descendant, got {survivors}"
    );
    assert!(
        !is_pid_alive(leaked_pid),
        "leaked child PID {leaked_pid} must be terminated cleanly by cgroup.kill"
    );
}
