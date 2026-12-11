//! End-to-end Linux `HostBackend` integration tests exercising the real
//! parent-and-child fixture executable (#4153).
#![expect(
    unsafe_code,
    reason = "verifies zero surviving child PIDs via libc::kill(pid, 0)"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use goodfetch_bench::{
    CommandSpec, ExecutionClass, HostBackend as _, HostLockManager, IdentityContext,
    LinuxHostBackend, NetworkShaperMode, OptimizationFlag, PageCacheMode, PgoDisclosure,
    RunTermination,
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
