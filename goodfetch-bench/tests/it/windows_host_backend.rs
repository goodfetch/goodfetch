//! End-to-end Windows `HostBackend` integration tests exercising the real
//! parent-and-child fixture executable inside a Win32 Job Object (#4155).
#![expect(
    unsafe_code,
    reason = "verifies zero surviving child PIDs via Win32 OpenProcess"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use goodfetch_bench::{
    CommandSpec, CoreIsolationMode, ExecutionClass, HostBackend as _, HostFailureStatus,
    HostLockManager, IdentityContext, NetworkShaperMode, OptimizationFlag, PageCacheMode,
    PgoDisclosure, RunTermination, WindowsHostBackend,
};
use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

const STILL_ACTIVE: u32 = 259;

fn fixture_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_bench_tree_fixture"))
}

fn is_pid_alive(pid: u32) -> bool {
    // SAFETY: read-only process query handle.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
    if handle.is_null() {
        return false;
    }
    let mut exit_code = 0u32;
    // SAFETY: `handle` is valid and `exit_code` is writable.
    let ok = unsafe { GetExitCodeProcess(handle, &raw mut exit_code) };
    // SAFETY: closing handle opened above.
    unsafe {
        CloseHandle(handle);
    }
    ok != FALSE && exit_code == STILL_ACTIVE
}

#[test]
fn windows_backend_measures_whole_job_applies_affinity_and_refuses_cold_cache() {
    let backend = WindowsHostBackend::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("win-child.pid");
    let lock_path = HostLockManager::lock_path_in(dir.path());
    let _lock = HostLockManager::acquire(&lock_path, "windows-it").expect("acquire lock");

    let cold_err = backend
        .prepare_page_cache(&fixture_exe(), PageCacheMode::Cold)
        .expect_err("--page-cache cold must fail closed without elevation");
    assert_eq!(
        cold_err.failure_status(),
        Some(HostFailureStatus::UnsupportedOnOs)
    );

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
        sample_interval: Duration::from_millis(20),
    };

    let run = backend
        .run_workload(&spec)
        .expect("run workload on Windows");
    assert_eq!(run.termination, RunTermination::Exited { code: Some(0) });
    assert_eq!(run.surviving_children, 0);
    assert!(
        run.usage
            .cpu
            .copied_value()
            .is_some_and(|c| c.total_seconds() > 0.01)
    );
    assert!(run.usage.peak_memory_bytes.copied_value().unwrap_or(0) >= 6 * 1024 * 1024);
    assert!(
        run.usage
            .ram_gb_seconds
            .copied_value()
            .is_some_and(|v| v > 0.0)
    );

    let child_pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("child pid written")
        .trim()
        .parse()
        .expect("valid pid");
    assert!(!is_pid_alive(child_pid));

    let identity = backend
        .build_identity(&IdentityContext {
            allocator: "mimalloc".to_owned(),
            build_profile: "release".to_owned(),
            pgo: PgoDisclosure::Disabled,
            symbol_ordering: OptimizationFlag::Disabled,
            pinned_versions: BTreeMap::new(),
            execution_class: ExecutionClass::StrictExclusive,
            core_assignment: None,
            page_cache_mode: PageCacheMode::Warm,
            network_shaper_mode: NetworkShaperMode::ProvingGroundUserSpace,
            reproduction_command: "goodfetch-bench run --page-cache warm".to_owned(),
        })
        .expect("build Windows identity");
    assert_eq!(identity.capabilities.os, "windows");
    assert_eq!(
        identity.capabilities.core_isolation,
        CoreIsolationMode::WindowsHardAffinity
    );
}

#[test]
fn windows_backend_timeout_terminates_job_object_leaving_zero_orphans() {
    let backend = WindowsHostBackend::new();
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("win-orphan.pid");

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
        page_cache: PageCacheMode::Warm,
        pinned_cores: Vec::new(),
        sample_interval: Duration::from_millis(20),
    };

    let run = backend.run_workload(&spec).expect("timeout run");
    assert_eq!(run.termination, RunTermination::TimedOut);
    assert_eq!(run.surviving_children, 0);

    let child_pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("child pid written")
        .trim()
        .parse()
        .expect("valid pid");
    assert!(!is_pid_alive(child_pid));
}
