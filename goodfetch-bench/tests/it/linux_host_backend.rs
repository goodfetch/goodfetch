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

fn assert_allowed_cpus_unsupported(result: Result<WorkloadRun, HostError>) {
    let err = result.expect_err("pinned workload without rootless cgroup v2 must fail closed");
    assert!(
        matches!(
            &err,
            HostError::UnsupportedOnOs { capability, .. } if capability.contains("AllowedCPUs")
        ),
        "expected HostError::UnsupportedOnOs(AllowedCPUs), got {err:?}"
    );
}

fn assert_strict_warm_unsupported(result: Result<WarmAdapterSession, AdapterError>) {
    let err = match result {
        Ok(session) => {
            session.close().expect("close unexpected warm session");
            panic!("strict-exclusive warm session without rootless cgroup v2 must fail closed");
        }
        Err(err) => err,
    };
    assert!(
        matches!(
            err,
            AdapterError::Host(ref host_err)
                if host_err.failure_status() == Some(HostFailureStatus::UnsupportedOnOs)
        ),
        "expected AdapterError::Host(UnsupportedOnOs), got {err:?}"
    );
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

    if crate::linux_lacks_rootless_cgroup_v2() {
        assert_allowed_cpus_unsupported(backend.run_workload(&spec));
    } else {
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
    }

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
    // Run a very fast sub-25ms executable with a large 250ms memory sampler interval
    // (the containment clamp ceiling). Because exit detection uses blocking
    // waitid(WNOWAIT) on a dedicated waiter thread, wall_seconds must reflect actual
    // execution time rather than quantizing to sample_interval. Take up to 3 runs so
    // a single transient systemd-user D-Bus spike under parallel stress does not
    // cause a false positive, while any real quantization bug (>= 250ms on every run)
    // still fails deterministically.
    let spec = CommandSpec {
        program: PathBuf::from("/bin/true"),
        args: Vec::new(),
        cwd: None,
        env: BTreeMap::new(),
        timeout: Duration::from_secs(5),
        page_cache: PageCacheMode::Cold,
        pinned_cores: Vec::new(),
        sample_interval: Duration::from_millis(250),
    };

    let mut observed = Vec::with_capacity(3);
    for _ in 0..3 {
        let run = backend.run_workload(&spec).expect("run fast cold command");
        assert_eq!(run.termination, RunTermination::Exited { code: Some(0) });
        assert_eq!(run.surviving_children, 0);
        observed.push(run.usage.wall_seconds);
        if run.usage.wall_seconds < 0.20 {
            break;
        }
    }
    let min_wall = observed.iter().copied().fold(f64::INFINITY, f64::min);
    assert!(
        min_wall < 0.20,
        "sub-25ms cold workload wall_seconds ({observed:?}s) must not be quantized to 250ms sample_interval"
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

#[test]
fn linux_backend_kills_leaked_background_child_after_fast_parent_exit() {
    let backend = LinuxHostBackend::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("fast-orphan.pid");

    // Parent forks a long-lived child in its process group, writes its PID, and
    // exits immediately (well before the 250ms sampler tick) so containment
    // must still detect, kill, and settle the orphan before returning.
    let spec = CommandSpec {
        program: PathBuf::from("/bin/sh"),
        args: vec![
            "-c".to_owned(),
            "sleep 30 & echo $! > \"$1\"".to_owned(),
            "sh".to_owned(),
            pid_file.to_string_lossy().into_owned(),
        ],
        cwd: None,
        env: BTreeMap::new(),
        timeout: Duration::from_secs(5),
        page_cache: PageCacheMode::Unchanged,
        pinned_cores: Vec::new(),
        sample_interval: Duration::from_millis(250),
    };

    let run = backend
        .run_workload(&spec)
        .expect("fast parent exit returns structured WorkloadRun");
    assert_eq!(run.termination, RunTermination::Exited { code: Some(0) });
    assert_eq!(run.surviving_children, 0);

    let child_pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("shell wrote background child pid before exiting")
        .trim()
        .parse()
        .expect("valid child pid");
    assert!(
        !is_pid_alive(child_pid),
        "background child PID {child_pid} left by fast-exiting parent must be dead"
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
    let (comp, mut profile) = load_warm_fixture_competitor(dir.path());
    // Keep the worker alive for every smaps_rollup read, including the last
    // snapshot between the done reply and the end of trial accounting.
    profile.run_args.push("--session-pgroup".to_owned());

    let session_res = WarmAdapterSession::start_with_class(
        &backend,
        &comp,
        &profile,
        &[],
        PageCacheMode::Unchanged,
        Duration::from_secs(10),
        ExecutionClass::StrictExclusive,
    );
    if crate::linux_lacks_rootless_cgroup_v2() {
        assert_strict_warm_unsupported(session_res);
        return;
    }
    let mut session = session_res.expect("start warm session inside Linux cgroup v2");

    let mut extra = BTreeMap::new();
    extra.insert("child_alloc_mib".to_owned(), serde_json::json!(24));
    extra.insert("child_cpu_ms".to_owned(), serde_json::json!(80));
    extra.insert("child_hold_ms".to_owned(), serde_json::json!(250));
    extra.insert(
        "pid_file".to_owned(),
        serde_json::json!(pid_file.to_string_lossy().into_owned()),
    );

    let exec = session
        .run_trial(&backend, "warm-pgroup-1", &warm_fixture_spec(extra))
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

    let child_pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("child pid written")
        .trim()
        .parse()
        .expect("valid child pid");
    assert!(is_pid_alive(child_pid), "worker must stay alive until quit");
    let stat = std::fs::read_to_string(format!("/proc/{child_pid}/stat")).expect("worker stat");
    let (_, fields) = stat.rsplit_once(')').expect("comm field");
    let group = fields.split_whitespace().nth(2).expect("process group");
    assert_eq!(group, child_pid.to_string(), "worker must lead its group");

    let survivors = session.close().expect("close warm session");
    assert_eq!(survivors, 0, "clean warm shutdown must report 0 survivors");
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
            session.close().expect("close unexpected warm session");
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
        .run_trial(&backend, "warm-dev-fallback-1", &warm_fixture_spec(extra))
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
    assert_eq!(session.close().expect("close warm session"), 0);
}

#[test]
fn linux_warm_close_detects_leaked_pgroup_descendant_and_kills_via_cgroup_kill() {
    let backend = LinuxHostBackend::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("warm-leaked-child.pid");
    let (comp, profile) = load_warm_fixture_competitor(dir.path());

    let session_res = WarmAdapterSession::start_with_class(
        &backend,
        &comp,
        &profile,
        &[],
        PageCacheMode::Unchanged,
        Duration::from_secs(10),
        ExecutionClass::StrictExclusive,
    );
    if crate::linux_lacks_rootless_cgroup_v2() {
        assert_strict_warm_unsupported(session_res);
        return;
    }
    let mut session = session_res.expect("start warm session inside Linux cgroup v2");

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
        .run_trial(&backend, "warm-leak-1", &warm_fixture_spec(extra))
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

    let survivors = session.close().expect("close warm session");
    assert!(
        survivors >= 1,
        "close() must report non-zero surviving_children for leaked descendant, got {survivors}"
    );
    assert!(
        !is_pid_alive(leaked_pid),
        "leaked child PID {leaked_pid} must be terminated cleanly by cgroup.kill"
    );
}

#[test]
fn linux_three_way_core_pinning_and_bounded_proving_ground_launch_enforces_zero_smt_overlap() {
    use goodfetch_bench::gate::plan_three_way_cores;
    use goodfetch_bench::platform::linux::{discover_native_cpu_topology, parse_cpu_list};
    use goodfetch_bench::proving_ground::{ProvingGroundHandle, ProvingGroundLaunchOptions};
    use goodfetch_bench::types::CoreIsolationMode;

    let topo = discover_native_cpu_topology().expect("Linux sysfs CPU topology must be readable");
    assert!(
        !topo.physical_cores.is_empty(),
        "expected at least one physical core"
    );

    let assigned = plan_three_way_cores(
        &topo,
        CoreIsolationMode::LinuxCgroupCpuset,
        ExecutionClass::StrictExclusive,
        &[],
    );
    if topo.physical_cores.len() < 2 {
        assert!(
            assigned.is_none(),
            "hosts with fewer than 2 physical cores cannot form a disjoint strict assignment"
        );
        return;
    }
    let assigned = assigned.expect("strict-exclusive three-way core assignment on Linux host");
    topo.verify_three_way_disjoint(&assigned)
        .expect("three-way assignment must have zero SMT sibling overlap");
    assert_ne!(assigned.proving_ground_cores, [] as [u32; 0]);
    assert_ne!(assigned.tool_cores, [] as [u32; 0]);
    if topo.physical_cores.len() >= 3 {
        assert_ne!(assigned.harness_cores, [] as [u32; 0]);
    }

    // Launch Proving ground pinned to its physical cores with bounded workers and
    // lock-free `--benchmark-observations`.
    let pg_workers = assigned
        .proving_ground_workers()
        .expect("non-empty proving_ground_cores yields bounded worker count");
    let pg = ProvingGroundHandle::start_with_options(
        4690,
        None,
        &ProvingGroundLaunchOptions {
            workers: Some(pg_workers),
            benchmark_observations: true,
            pinned_cores: assigned.proving_ground_cores.clone(),
            ..ProvingGroundLaunchOptions::default()
        },
    )
    .expect("start pinned Proving ground with bounded workers and benchmark observations");
    let pg_pid = pg.pid().expect("spawned Proving ground exposes PID");
    assert_eq!(pg.workers(), Some(pg_workers));
    assert!(pg.benchmark_observations());

    let status = std::fs::read_to_string(format!("/proc/{pg_pid}/status"))
        .expect("read Proving ground /proc/<pid>/status");
    let allowed_raw = status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .expect("Cpus_allowed_list present in /proc/<pid>/status");
    let actual_cpus = parse_cpu_list(allowed_raw);
    let mut expected_cpus = assigned.proving_ground_cores.clone();
    expected_cpus.sort_unstable();
    assert_eq!(
        actual_cpus, expected_cpus,
        "Proving ground must be kernel-pinned strictly to proving_ground_cores"
    );

    let bench_obs = pg
        .observations()
        .expect("GET /observations in benchmark mode");
    assert_eq!(
        bench_obs.get("mode").and_then(serde_json::Value::as_str),
        Some("benchmark_counters"),
        "benchmark_observations launch must tag /observations with mode=benchmark_counters"
    );
    drop(pg);

    // Default `ProvingGroundHandle::start` (used by `validate`) must NEVER enable
    // `--benchmark-observations`, preserving the full `requests` array.
    let default_pg = ProvingGroundHandle::start(4690, None).expect("start default Proving ground");
    assert!(!default_pg.benchmark_observations());
    let default_obs = default_pg
        .observations()
        .expect("GET /observations in default mode");
    assert!(
        default_obs.get("mode").is_none(),
        "default Proving ground observations must not set benchmark_counters mode"
    );
    assert!(
        default_obs.get("requests").is_some(),
        "default Proving ground observations must preserve full requests array"
    );
}

struct ScriptedHeadroomTelemetry {
    cpu_step: std::cell::Cell<u32>,
    overflow_step: std::cell::Cell<u32>,
    cpu_delta_seconds: f64,
    overflow_delta: u64,
}

impl ScriptedHeadroomTelemetry {
    fn new(cpu_delta_seconds: f64, overflow_delta: u64) -> Self {
        Self {
            cpu_step: std::cell::Cell::new(0),
            overflow_step: std::cell::Cell::new(0),
            cpu_delta_seconds,
            overflow_delta,
        }
    }
}

impl goodfetch_bench::headroom::HeadroomTelemetrySource for ScriptedHeadroomTelemetry {
    fn sample_pg_cpu_seconds(&self, _pg_pid: u32) -> Result<f64, String> {
        let n = self.cpu_step.get();
        self.cpu_step.set(n + 1);
        Ok(if n == 0 {
            1.0
        } else {
            1.0 + self.cpu_delta_seconds
        })
    }

    fn sample_listen_overflows(
        &self,
    ) -> Result<Option<goodfetch_bench::types::ListenOverflowCounters>, String> {
        let n = self.overflow_step.get();
        self.overflow_step.set(n + 1);
        Ok(Some(if n == 0 {
            goodfetch_bench::types::ListenOverflowCounters {
                listen_overflows: 10,
                listen_drops: 10,
            }
        } else {
            goodfetch_bench::types::ListenOverflowCounters {
                listen_overflows: 10 + self.overflow_delta,
                listen_drops: 10 + self.overflow_delta,
            }
        }))
    }

    fn require_listen_overflow_check(&self) -> bool {
        true
    }
}

#[test]
fn linux_headroom_certification_pins_oha_and_fails_closed_on_cpu_and_listen_overflow_breaches() {
    use std::os::unix::fs::PermissionsExt as _;

    use goodfetch_bench::headroom::{
        HeadroomBreach, HeadroomRequest, certify_headroom_with_backend_and_telemetry,
    };
    use goodfetch_bench::platform::linux::{discover_native_cpu_topology, parse_cpu_list};

    let dir = tempfile::tempdir().expect("tempdir");
    let affinity_file = dir.path().join("oha-affinity.txt");
    let stub_oha = dir.path().join("stub-oha-linux.sh");
    let script = format!(
        "#!/bin/sh\n\
if [ \"$1\" = \"--version\" ]; then echo 'oha 1.4.0'; exit 0; fi\n\
grep '^Cpus_allowed_list:' /proc/self/status > '{}' || true\n\
cat <<'EOF'\n\
{{\"summary\":{{\"successRate\":1.0,\"total\":1.0,\"average\":0.001,\"requestsPerSec\":500.0}},\"latencyPercentiles\":{{\"p95\":0.002,\"p99\":0.004}},\"statusCodeDistribution\":{{\"200\":500}},\"errorDistribution\":{{}}}}\n\
EOF\n",
        affinity_file.display()
    );
    std::fs::write(&stub_oha, script).expect("write stub oha");
    std::fs::set_permissions(&stub_oha, std::fs::Permissions::from_mode(0o755))
        .expect("chmod stub oha");

    let topo = discover_native_cpu_topology().expect("Linux topology");
    let quiet_cores: Vec<u32> = topo
        .physical_cores
        .iter()
        .take(3)
        .map(|c| c.primary_cpu)
        .collect();
    assert!(!quiet_cores.is_empty(), "need at least 1 physical core");

    let backend = LinuxHostBackend::new();
    let mut req = HeadroomRequest::for_target_rps(100.0);
    req.duration_secs = 1;
    req.concurrency = 4;
    req.oha_bin = Some(stub_oha);
    req.allow_dev_slot = true;
    req.allow_invalidated_artifact = true;
    req.quiet_cores = quiet_cores;
    req.lock_path = Some(dir.path().join("linux-headroom.lock"));

    // 1. Passing: 5x headroom, 20% PG CPU (< 50%), 0 listen overflows, oha pinned to harness_cores.
    let pass_report = certify_headroom_with_backend_and_telemetry(
        &req,
        &backend,
        &ScriptedHeadroomTelemetry::new(0.20, 0),
    )
    .expect("passing headroom run");
    assert!(pass_report.certified);
    pass_report.ensure_certified().expect("certified");
    let assigned = pass_report
        .core_assignment
        .as_ref()
        .expect("core assignment");
    topo.verify_three_way_disjoint(assigned)
        .expect("zero SMT sibling overlap");
    if req.quiet_cores.len() >= 3 {
        assert!(
            !assigned.harness_cores.is_empty(),
            "hosts with >= 3 physical cores must assign harness_cores for oha pinning"
        );
    }
    if !assigned.harness_cores.is_empty() {
        let oha_affinity_raw = std::fs::read_to_string(&affinity_file).expect("read oha affinity");
        let oha_allowed = parse_cpu_list(oha_affinity_raw.split_once(':').map_or("", |(_, v)| v));
        assert_eq!(
            oha_allowed, assigned.harness_cores,
            "oha load generator must be kernel-pinned to harness_cores"
        );
    }

    // 2. CPU ceiling breach: 0.75 CPU-s over ~1.0s on 1 PG core >= 50%.
    let cpu_report = certify_headroom_with_backend_and_telemetry(
        &req,
        &backend,
        &ScriptedHeadroomTelemetry::new(0.75, 0),
    )
    .expect("cpu breach report returned");
    assert!(!cpu_report.certified);
    assert!(
        cpu_report
            .breaches
            .iter()
            .any(|b| matches!(b, HeadroomBreach::ProvingGroundCpuCeilingExceeded { .. }))
    );
    assert!(
        cpu_report
            .ensure_certified()
            .expect_err("CPU ceiling breach must fail closed")
            .to_string()
            .contains("proving_ground_cpu_ceiling_exceeded")
    );

    // 3. ListenOverflows delta breach: delta = 2 > 0.
    let overflow_report = certify_headroom_with_backend_and_telemetry(
        &req,
        &backend,
        &ScriptedHeadroomTelemetry::new(0.15, 2),
    )
    .expect("overflow breach report returned");
    assert!(!overflow_report.certified);
    assert!(overflow_report.breaches.iter().any(|b| matches!(
        b,
        HeadroomBreach::ListenOverflowDetected {
            listen_overflow_delta: 2,
            ..
        }
    )));
    assert!(
        overflow_report
            .ensure_certified()
            .expect_err("ListenOverflows breach must fail closed")
            .to_string()
            .contains("listen_overflow_detected")
    );
}

/// Serializes live Linux CPU-0 / `app.slice` PSI integration tests across parallel
/// `cargo nextest` worker processes so one test's synthetic external CPU burner never
/// perturbs another test's quiet-host assertion.
struct LivePsiTestGuard {
    _file: std::fs::File,
}

impl LivePsiTestGuard {
    fn acquire() -> Self {
        let path = std::env::temp_dir().join("goodfetch-bench-linux-live-psi-it.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .expect("open live PSI IT lockfile");
        file.lock().expect("lock live PSI IT lockfile");
        Self { _file: file }
    }
}

#[test]
fn linux_live_probe_mid_block_after_cold_workload_returns_finite_non_negative_psi() {
    use std::process::{Command, Stdio};
    use std::time::{SystemTime, UNIX_EPOCH};

    let _live_guard = LivePsiTestGuard::acquire();

    let backend = LinuxHostBackend::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("mid-block-cold.pid");

    // Capture a block-start baseline via `probe()`.
    let _baseline = backend.probe().expect("live Linux block-start probe");

    let spec = CommandSpec {
        program: fixture_exe(),
        args: vec![
            "--pid-file".to_owned(),
            pid_file.to_string_lossy().into_owned(),
            "--alloc-mib".to_owned(),
            "4".to_owned(),
            "--cpu-ms".to_owned(),
            "40".to_owned(),
            "--hold-ms".to_owned(),
            "60".to_owned(),
        ],
        cwd: None,
        env: BTreeMap::new(),
        timeout: Duration::from_secs(10),
        page_cache: PageCacheMode::Warm,
        pinned_cores: vec![0],
        sample_interval: Duration::from_millis(15),
    };
    let run = backend.run_workload(&spec);
    if crate::linux_lacks_rootless_cgroup_v2() {
        assert_allowed_cpus_unsupported(run);
        return;
    }
    let run = run.expect("run cold workload");
    assert_eq!(run.termination, RunTermination::Exited { code: Some(0) });
    assert_eq!(run.surviving_children, 0);

    let mid_probe = backend
        .probe_mid_block(&[])
        .expect("live Linux probe_mid_block");
    assert!(mid_probe.cpu_idle_percent.is_some());
    if let Some(cpu_psi) = mid_probe.cpu_psi_some_avg10 {
        assert!(cpu_psi.is_finite() && cpu_psi >= 0.0, "got {cpu_psi}");
    }
    if let Some(io_psi) = mid_probe.io_psi_some_avg10 {
        assert!(io_psi.is_finite() && io_psi >= 0.0, "got {io_psi}");
    }
    assert!(
        !mid_probe
            .active_conflicting_processes
            .iter()
            .any(|p| p == "bench_tree_fixture"),
        "own SUT fixture must never be reported as a conflicting process: {:?}",
        mid_probe.active_conflicting_processes
    );

    // Live CCX53 / Linux kernel proof: when rootless systemd-run cgroup v2 is
    // available, genuine external CPU contention in a DIFFERENT scope MUST NOT
    // be masked by our prior cold SUT scope (proves live non-masking + unticked
    // delta_total detection on the real kernel!).
    if matches!(
        backend.capabilities().optional.cgroup_v2,
        OptionalCapabilityState::Available { .. }
    ) && std::path::Path::new("/proc/pressure/cpu").is_file()
    {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let ext_unit = format!("goodfetch-it-ext-{}-{stamp}.scope", std::process::id());
        // Two concurrent CPU-burning processes (parent + child of `bench_tree_fixture`)
        // pinned to CPU 0 inside an external scope guarantee >= 50% run-queue stall
        // (~600ms+ in 1.2s -> > 6% 10s impulse) and exit cleanly with zero orphans.
        let ext_child = Command::new("systemd-run")
            .args([
                "--user",
                "--scope",
                "--quiet",
                &format!("--unit={ext_unit}"),
                "-p",
                "AllowedCPUs=0",
                "--",
            ])
            .arg(fixture_exe())
            .args(["--alloc-mib", "1", "--cpu-ms", "1800", "--hold-ms", "0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = ext_child {
            std::thread::sleep(Duration::from_millis(1200));
            let ext_probe = backend
                .probe_mid_block(&[])
                .expect("live probe_mid_block under external scope load");
            let _ = child.wait();
            let ext_cpu = ext_probe
                .cpu_psi_some_avg10
                .expect("live Linux CPU PSI must be readable");
            assert!(
                ext_cpu > 2.0,
                "live probe_mid_block must detect genuine external CPU contention (> 2.0%) without masking, got {ext_cpu:.2}%"
            );
        }
    }
}

fn setup_scoped_mid_block_fixture(
    root: &std::path::Path,
    self_pid: u32,
    now_ns: u128,
) -> (PathBuf, PathBuf) {
    let scope_name = format!(
        "goodfetch-warm-{self_pid}-1-{}.scope",
        now_ns - 5_000_000_000
    );
    let cg_root = root.join("cgroup");
    let app_slice = cg_root.join("user.slice/user-1000.slice/user@1000.service/app.slice");
    let own_warm = app_slice.join(&scope_name);
    std::fs::create_dir_all(&own_warm).expect("mkdir warm scope");
    // >4s warm scope with 17x-weighted CPU avg10 (9.18%) AND 2s ticker-skewed IO (avg10=0.00).
    std::fs::write(
        own_warm.join("cpu.pressure"),
        "some avg10=9.18 avg60=4.00 avg300=1.00 total=917600\n",
    )
    .expect("write warm cpu.pressure");
    std::fs::write(
        own_warm.join("io.pressure"),
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=34616\n",
    )
    .expect("write warm io.pressure");

    // Quiet external slices/cgroups on the host.
    for rel in [
        "system.slice",
        "user.slice/user-1000.slice/session-42.scope",
        "user.slice/user-1000.slice/user@1000.service/goodfetch.slice",
        "user.slice/user-1000.slice/user@1000.service/app.slice/goodfetch-disk-monitor.service",
    ] {
        let dir = cg_root.join(rel);
        std::fs::create_dir_all(&dir).expect("mkdir external cgroup");
        std::fs::write(
            dir.join("cpu.pressure"),
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=10000\n",
        )
        .expect("write ext cpu.pressure");
        std::fs::write(
            dir.join("io.pressure"),
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=10000\n",
        )
        .expect("write ext io.pressure");
    }

    let proc_root = root.join("proc");
    let sut_dir = proc_root.join("9001");
    std::fs::create_dir_all(&sut_dir).expect("mkdir sut proc");
    std::fs::write(sut_dir.join("stat"), "9001 (node) S 1 9001 9001 0 -1 0\n").expect("stat");
    std::fs::write(
        sut_dir.join("cgroup"),
        format!("0::/user.slice/user-1000.slice/user@1000.service/app.slice/{scope_name}\n"),
    )
    .expect("cgroup");
    std::fs::write(
        sut_dir.join("cmdline"),
        b"node\0/repo/node_modules/playwright/cli.js\0",
    )
    .expect("cmdline");
    (cg_root, proc_root)
}

fn strict_mid_block_gate_context(
    backend: &LinuxHostBackend,
) -> (HostIdentity, goodfetch_bench::gate::GateRequest) {
    use goodfetch_bench::gate::GateRequest;
    use goodfetch_bench::types::WorkloadKind;

    let identity = backend
        .build_identity(&IdentityContext {
            allocator: "mimalloc".to_owned(),
            build_profile: "release".to_owned(),
            pgo: PgoDisclosure::Disabled,
            symbol_ordering: OptimizationFlag::Disabled,
            pinned_versions: BTreeMap::new(),
            execution_class: ExecutionClass::StrictExclusive,
            core_assignment: None,
            page_cache_mode: PageCacheMode::Cold,
            network_shaper_mode: NetworkShaperMode::ProvingGroundUserSpace,
            reproduction_command: "goodfetch-bench compare".to_owned(),
        })
        .expect("build identity");
    let gate_req = GateRequest {
        execution_class: ExecutionClass::StrictExclusive,
        workload_kind: WorkloadKind::TimedWall,
        reserved_quiet_cores: Vec::new(),
        page_cache: PageCacheMode::Cold,
        network_shaper: NetworkShaperMode::ProvingGroundUserSpace,
        logical_cpus: 16,
        allow_invalidated_artifact: true,
    };
    (identity, gate_req)
}

#[test]
fn linux_scoped_mid_block_psi_and_conflict_scan_distinguish_sut_from_external_contention() {
    use goodfetch_bench::gate::{QuietThresholds, evaluate_mid_block_breach};
    use goodfetch_bench::platform::linux::{
        MidBlockPsiScopeRequest, scan_proc_conflicts_and_cgroups_in_root,
        scope_mid_block_psi_in_root,
    };
    use goodfetch_bench::types::{ThermalState, TransparentHugePagesState};

    let backend = LinuxHostBackend::new();
    let (identity, gate_req) = strict_mid_block_gate_context(&backend);
    let thresholds = QuietThresholds::default();
    let dir = tempfile::tempdir().expect("tempdir");
    let self_pid = 8080u32;
    let self_cg = "/user.slice/user-1000.slice/session-42.scope";
    let now_ns = 1_700_000_050_000_000_000u128;
    let (cg_root, proc_root) = setup_scoped_mid_block_fixture(dir.path(), self_pid, now_ns);

    let scan = scan_proc_conflicts_and_cgroups_in_root(&proc_root, self_pid);
    assert_eq!(scan.active_conflicting_processes, Vec::<String>::new());

    let recent_parents = ["/user.slice/user-1000.slice/user@1000.service/app.slice".to_owned()];
    let scope_probe = |host_cpu, host_io, prev| {
        scope_mid_block_psi_in_root(&MidBlockPsiScopeRequest {
            cgroup_root: &cg_root,
            self_cgroup: Some(self_cg),
            self_pid,
            user_uid: Some(1000),
            host_cpu_psi: Some(host_cpu),
            host_io_psi: Some(host_io),
            recent_sut_parent_cgroups: &recent_parents,
            external_userland_cgroups: &scan.external_userland_cgroups,
            own_sut_cgroups: &scan.own_sut_cgroups,
            own_container_ids: &scan.own_container_ids,
            completed_sut_scopes: &[],
            prev_snapshot: prev,
        })
    };
    let sut_scoped = scope_probe(3.10, 4.79, None);
    let sut_probe = HostProbe {
        cpu_idle_percent: Some(96.0),
        cpu_psi_some_avg10: sut_scoped.cpu_psi_some_avg10,
        memory_psi_some_avg10: Some(0.0),
        memory_available_percent: Some(80.0),
        memory_pressure_critical: false,
        io_psi_some_avg10: sut_scoped.io_psi_some_avg10,
        disk_busy_percent: Some(1.0),
        thermal_state: ThermalState::Nominal,
        reserved_cores_idle_percent: Some(96.0),
        thp_state: TransparentHugePagesState::Madvise,
        active_conflicting_processes: scan.active_conflicting_processes.clone(),
    };
    evaluate_mid_block_breach(&sut_probe, &gate_req, &thresholds, &identity)
        .expect("SUT-induced CPU and ticker-skewed I/O PSI must pass mid-block breach check");

    // External contention in `goodfetch.slice` MUST NOT be masked by SUT's 9.18% PSI.
    let ext_slice = cg_root.join("user.slice/user-1000.slice/user@1000.service/goodfetch.slice");
    std::fs::write(
        ext_slice.join("cpu.pressure"),
        "some avg10=4.50 avg60=2.00 avg300=1.00 total=500000\n",
    )
    .expect("write ext cpu spike");
    std::fs::write(
        ext_slice.join("io.pressure"),
        "some avg10=3.40 avg60=1.50 avg300=0.80 total=400000\n",
    )
    .expect("write ext io spike");
    let ext_scoped = scope_probe(5.20, 3.80, Some((&sut_scoped.snapshot, 2.0)));
    let ext_probe = HostProbe {
        cpu_psi_some_avg10: ext_scoped.cpu_psi_some_avg10,
        io_psi_some_avg10: ext_scoped.io_psi_some_avg10,
        ..sut_probe.clone()
    };
    let boxed = evaluate_mid_block_breach(&ext_probe, &gate_req, &thresholds, &identity)
        .expect_err("external CPU and I/O PSI must trip mid-block InvalidatedHost");
    assert_eq!(
        boxed.1.failure_status(),
        Some(HostFailureStatus::InvalidatedHost)
    );
    let msg = boxed.1.to_string();
    assert!(msg.contains("CPU PSI some avg10"), "missing CPU PSI: {msg}");
    assert!(
        msg.contains("disk I/O PSI some avg10"),
        "missing IO PSI: {msg}"
    );

    // Peer conflicting build inside the SAME shared `session-42.scope` MUST be detected.
    let peer_dir = proc_root.join("9050");
    std::fs::create_dir_all(&peer_dir).expect("mkdir peer proc");
    std::fs::write(peer_dir.join("stat"), "9050 (cargo) R 1 9050 9050 0 -1 0\n").expect("stat");
    std::fs::write(peer_dir.join("cgroup"), format!("0::{self_cg}\n")).expect("cgroup");
    std::fs::write(peer_dir.join("cmdline"), b"/usr/bin/cargo\0build\0").expect("cmdline");
    let peer_scan = scan_proc_conflicts_and_cgroups_in_root(&proc_root, self_pid);
    assert_eq!(
        peer_scan.active_conflicting_processes,
        vec!["cargo".to_owned()]
    );
    let peer_probe = HostProbe {
        active_conflicting_processes: peer_scan.active_conflicting_processes,
        ..sut_probe
    };
    let peer_err = evaluate_mid_block_breach(&peer_probe, &gate_req, &thresholds, &identity)
        .expect_err("shared-cgroup peer build must trip mid-block InvalidatedHost");
    assert!(peer_err.1.to_string().contains("cargo"));
}

#[test]
fn linux_live_probe_does_not_flag_idle_sccache_server_daemon() {
    use goodfetch_bench::platform::linux::{
        classify_conflicting_process, parse_proc_cmdline, parse_proc_stat_summary,
    };

    // Inspect live `/proc` for any persistent idle `sccache` daemon (`cmdline.len() == 1`)
    // and verify directly that `classify_conflicting_process` returns `None`, while also
    // checking whether any active multi-arg `sccache <compiler>` invocation is running.
    let mut saw_active_sccache_compile = false;
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Some(pid_str) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if pid_str.parse::<u32>().is_err() {
                continue;
            }
            let Ok(cmdline_bytes) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            let cmdline = parse_proc_cmdline(&cmdline_bytes);
            let Some(argv0) = cmdline.first() else {
                continue;
            };
            let base = argv0.rsplit('/').next().unwrap_or(argv0.as_str());
            if base != "sccache" {
                continue;
            }
            let comm = std::fs::read_to_string(entry.path().join("stat"))
                .ok()
                .and_then(|s| parse_proc_stat_summary(&s))
                .map(|s| s.comm);
            if cmdline.len() == 1 {
                assert_eq!(
                    classify_conflicting_process(&cmdline, comm.as_deref()),
                    None,
                    "live idle sccache daemon (pid={pid_str}, cmdline={cmdline:?}) must NOT be flagged"
                );
            } else if classify_conflicting_process(&cmdline, comm.as_deref()).is_some() {
                saw_active_sccache_compile = true;
            }
        }
    }

    let backend = LinuxHostBackend::new();
    let probe = backend.probe().expect("live Linux probe");
    if !saw_active_sccache_compile {
        assert!(
            !probe
                .active_conflicting_processes
                .iter()
                .any(|p| p == "sccache"),
            "idle sccache server daemon must not appear in live active_conflicting_processes: {:?}",
            probe.active_conflicting_processes
        );
    }
}

fn run_cold_true(backend: &LinuxHostBackend) {
    let spec = CommandSpec {
        program: PathBuf::from("/bin/true"),
        args: Vec::new(),
        cwd: None,
        env: BTreeMap::new(),
        timeout: Duration::from_secs(5),
        page_cache: PageCacheMode::Warm,
        pinned_cores: Vec::new(),
        sample_interval: Duration::from_millis(50),
    };
    let run = backend.run_workload(&spec).expect("run cold /bin/true");
    assert_eq!(run.termination, RunTermination::Exited { code: Some(0) });
}

fn run_external_cpu_burner_scope(prefix: &str, cpu_ms: u32) {
    use std::process::{Command, Stdio};
    use std::time::{SystemTime, UNIX_EPOCH};

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let unit = format!("{prefix}-{}-{stamp}.scope", std::process::id());
    let mut child = Command::new("systemd-run")
        .args([
            "--user",
            "--scope",
            "--quiet",
            &format!("--unit={unit}"),
            "-p",
            "AllowedCPUs=0",
            "--",
        ])
        .arg(fixture_exe())
        .args([
            "--alloc-mib",
            "1",
            "--cpu-ms",
            &cpu_ms.to_string(),
            "--hold-ms",
            "0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn external burner scope");
    let status = child.wait().expect("wait external burner scope");
    assert!(status.success(), "external burner scope exited {status}");
}

#[test]
fn linux_live_mid_block_psi_catches_exited_transient_external_scope() {
    let _live_guard = LivePsiTestGuard::acquire();
    let backend = LinuxHostBackend::new();
    if !matches!(
        backend.capabilities().optional.cgroup_v2,
        OptionalCapabilityState::Available { .. }
    ) || !std::path::Path::new("/proc/pressure/cpu").is_file()
    {
        return;
    }

    // Cold `/bin/true` SUT + transient 2.2s external scope exiting 350ms BEFORE
    // `probe_mid_block` (so systemd unlinks the external scope before the probe!) MUST breach.
    let _block_start = backend.probe().expect("block-start probe");
    run_cold_true(&backend);
    run_external_cpu_burner_scope("goodfetch-it-transient", 2200);
    std::thread::sleep(Duration::from_millis(350));

    let after_transient = backend
        .probe_mid_block(&[])
        .expect("probe_mid_block after exited transient external scope");
    let transient_cpu = after_transient
        .cpu_psi_some_avg10
        .expect("live CPU PSI must be readable");
    assert!(
        transient_cpu > 2.0,
        "exited transient external scope unlinked >=300ms before probe_mid_block must still breach (>2.0%), got {transient_cpu:.2}%"
    );
}

#[test]
fn linux_live_mid_block_psi_passes_heavy_own_sut_after_exit() {
    let _live_guard = LivePsiTestGuard::acquire();
    let backend = LinuxHostBackend::new();
    if !matches!(
        backend.capabilities().optional.cgroup_v2,
        OptionalCapabilityState::Available { .. }
    ) || !std::path::Path::new("/proc/pressure/cpu").is_file()
    {
        return;
    }

    // First verify the scoped external baseline (using a tiny `/bin/true` SUT so
    // any decaying host avg10 from an earlier test's exited transient scope is
    // excluded via ancestor delta accounting rather than skipping the assertion).
    let _warm_anchor = backend.probe().expect("initial anchor probe");
    run_cold_true(&backend);
    let baseline_external = backend
        .probe_mid_block(&[])
        .expect("scoped baseline probe before heavy own SUT");

    // Re-anchor strictly before running our heavy own SUT CPU load inside
    // `goodfetch-bench-*`, exiting >=350ms before `probe_mid_block`.
    let _block_start = backend.probe().expect("block-start probe before heavy SUT");
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("heavy-sut.pid");
    let heavy_sut_spec = CommandSpec {
        program: fixture_exe(),
        args: vec![
            "--pid-file".to_owned(),
            pid_file.to_string_lossy().into_owned(),
            "--alloc-mib".to_owned(),
            "4".to_owned(),
            "--cpu-ms".to_owned(),
            "1200".to_owned(),
            "--hold-ms".to_owned(),
            "0".to_owned(),
        ],
        cwd: None,
        env: BTreeMap::new(),
        timeout: Duration::from_secs(10),
        page_cache: PageCacheMode::Warm,
        pinned_cores: vec![0],
        sample_interval: Duration::from_millis(20),
    };
    let sut_run = backend
        .run_workload(&heavy_sut_spec)
        .expect("run heavy own SUT");
    assert_eq!(
        sut_run.termination,
        RunTermination::Exited { code: Some(0) }
    );
    assert_eq!(sut_run.surviving_children, 0);
    std::thread::sleep(Duration::from_millis(350));

    let after_sut = backend
        .probe_mid_block(&[])
        .expect("probe_mid_block after heavy own SUT");
    let sut_mid_cpu = after_sut
        .cpu_psi_some_avg10
        .expect("live CPU PSI after heavy own SUT");
    assert!(sut_mid_cpu.is_finite() && sut_mid_cpu >= 0.0);
    if baseline_external
        .cpu_psi_some_avg10
        .is_some_and(|v| v <= 1.0)
        && after_sut.active_conflicting_processes.is_empty()
    {
        assert!(
            sut_mid_cpu <= 2.0,
            "heavy own SUT load on a quiet host must not false-trigger mid-block PSI (<= 2.0%), got {sut_mid_cpu:.2}%"
        );
    }
}

#[test]
fn linux_live_rootless_podman_sut_container_is_recognized_as_own_sut() {
    use std::process::{Command, Stdio};
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    use goodfetch_bench::platform::linux::scan_proc_conflicts_and_cgroups_in_root;

    let _live_guard = LivePsiTestGuard::acquire();
    let backend = LinuxHostBackend::new();
    if !matches!(
        backend.capabilities().optional.cgroup_v2,
        OptionalCapabilityState::Available { .. }
    ) {
        return;
    }
    let image = "docker.io/library/debian:trixie-slim";
    let image_ready = Command::new("podman")
        .args(["image", "exists", image])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !image_ready {
        return;
    }

    let self_pid = std::process::id();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let unit = format!("goodfetch-bench-{self_pid}-podman-it-{stamp}.scope");
    // Deliberately omit any `goodfetch-` token from `--name` to prove live CCX53
    // `conmon` (`PPID=1` inside `own_scope`) exclusion works on arbitrary container names.
    let container_name = format!("sut-podman-live-{self_pid}-{stamp}");
    let mut child = Command::new("systemd-run")
        .args([
            "--user",
            "--scope",
            "--quiet",
            &format!("--unit={unit}"),
            "--",
            "podman",
            "run",
            "--rm",
            "--name",
            &container_name,
            image,
            "sleep",
            "5",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rootless podman inside own goodfetch-bench scope");

    let deadline = Instant::now() + Duration::from_secs(4);
    let mut matched = false;
    while Instant::now() < deadline {
        let scan = scan_proc_conflicts_and_cgroups_in_root(std::path::Path::new("/proc"), self_pid);
        if let Some(cid) = scan.own_container_ids.iter().next() {
            let has_own_container_cg = scan
                .own_sut_cgroups
                .iter()
                .any(|cg| cg.contains(cid.as_str()));
            let leaked_to_external = scan
                .external_userland_cgroups
                .iter()
                .any(|cg| cg.contains(cid.as_str()));
            if has_own_container_cg {
                assert!(
                    !leaked_to_external,
                    "own rootless Podman container `{cid}` must NOT appear in external_userland_cgroups: {:?}",
                    scan.external_userland_cgroups
                );
                matched = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let _ = Command::new("podman")
        .args(["rm", "-f", "-v", &container_name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.wait();

    assert!(
        matched,
        "live rootless Podman container launched inside `{unit}` with arbitrary name `{container_name}` must be recognized via `own_container_ids` + `own_sut_cgroups`"
    );
}

#[expect(
    clippy::disallowed_types,
    reason = "goodfetch-bench integration test counter without loom sync wrapper (STYLE.md)"
)]
struct CountingPsiLinuxBackend {
    inner: LinuxHostBackend,
    refresh_calls: std::sync::atomic::AtomicUsize,
    completed_cgroup_calls: std::sync::atomic::AtomicUsize,
}

impl HostBackend for CountingPsiLinuxBackend {
    fn capabilities(&self) -> HostCapabilities {
        self.inner.capabilities()
    }

    fn probe(&self) -> Result<HostProbe, HostError> {
        self.inner.probe()
    }

    fn refresh_mid_block_baseline(&self) {
        self.refresh_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.refresh_mid_block_baseline();
    }

    fn record_completed_sut_cgroup(
        &self,
        cgroup_dir: &std::path::Path,
        cpu_total_usec: u64,
        io_total_usec: u64,
    ) {
        self.completed_cgroup_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner
            .record_completed_sut_cgroup(cgroup_dir, cpu_total_usec, io_total_usec);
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

#[expect(
    clippy::disallowed_types,
    reason = "goodfetch-bench integration test counter without loom sync wrapper (STYLE.md)"
)]
#[test]
fn linux_warm_trial_refreshes_mid_block_baseline_and_records_force_killed_scope_psi() {
    use std::sync::atomic::Ordering;

    let backend = CountingPsiLinuxBackend {
        inner: LinuxHostBackend::new(),
        refresh_calls: std::sync::atomic::AtomicUsize::new(0),
        completed_cgroup_calls: std::sync::atomic::AtomicUsize::new(0),
    };
    if !matches!(
        backend.capabilities().optional.cgroup_v2,
        OptionalCapabilityState::Available { .. }
    ) {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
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
    .expect("start warm session");

    // A warm trial lasting >= 2.7s MUST call `backend.refresh_mid_block_baseline()`
    // at least once during its polling loop, and timing out at 2.8s MUST record the
    // force-killed warm scope's final PSI via `record_completed_sut_cgroup`.
    let mut extra = BTreeMap::new();
    extra.insert("child_alloc_mib".to_owned(), serde_json::json!(4));
    extra.insert("child_cpu_ms".to_owned(), serde_json::json!(20));
    extra.insert("child_hold_ms".to_owned(), serde_json::json!(6_000));
    let mut spec = warm_fixture_spec(extra);
    spec.timeout_ms = 2_800;

    let exec = session
        .run_trial(&backend, "warm-refresh-timeout-1", &spec)
        .expect("run timed-out warm trial");
    assert_eq!(exec.termination, RunTermination::TimedOut);
    assert!(
        backend.refresh_calls.load(Ordering::Relaxed) >= 1,
        "WarmAdapterSession::run_trial must call refresh_mid_block_baseline on >=2.5s trials"
    );
    assert!(
        backend.completed_cgroup_calls.load(Ordering::Relaxed) >= 1,
        "force-killed warm trial must record its scope PSI via record_completed_sut_cgroup"
    );
    assert_eq!(session.close().expect("close after timeout"), 0);
}

#[test]
fn linux_live_block_start_probe_anchors_baseline_against_settled_pre_block_burst() {
    let _live_guard = LivePsiTestGuard::acquire();
    let backend = LinuxHostBackend::new();
    if !matches!(
        backend.capabilities().optional.cgroup_v2,
        OptionalCapabilityState::Available { .. }
    ) || !std::path::Path::new("/proc/pressure/cpu").is_file()
    {
        return;
    }

    // 1. Capture pre-block snapshot at t0 (simulating `build_identity()` / earlier poll).
    let _pre_block = backend.probe().expect("pre-block probe at t0");

    // 2. Run a short 700ms external burst and wait until >=2.6s has elapsed since t0 so a
    //    broken 2-slot fallback would retain t0 as `older_snapshot`.
    run_external_cpu_burner_scope("goodfetch-it-preblock", 700);
    std::thread::sleep(Duration::from_millis(3_000));

    // 3. Capture block-start `probe()` once the pre-block burst has settled, then run a quiet
    //    cold `/bin/true` and call `probe_mid_block` within 400ms (< 2.5s).
    let block_start_probe = backend.probe().expect("block-start probe at t1");
    run_cold_true(&backend);
    std::thread::sleep(Duration::from_millis(300));

    let mid_probe = backend
        .probe_mid_block(&[])
        .expect("mid-block probe <2.5s after block start");
    let mid_cpu = mid_probe
        .cpu_psi_some_avg10
        .expect("live CPU PSI must be readable");
    if block_start_probe
        .cpu_psi_some_avg10
        .is_some_and(|v| v <= 2.0)
        && mid_probe.active_conflicting_processes.is_empty()
    {
        assert!(
            mid_cpu <= 2.0,
            "settled pre-block burst must NOT leak across block-start probe into quiet mid-block (got {mid_cpu:.2}%)"
        );
    }
}
