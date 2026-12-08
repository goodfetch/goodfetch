#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "unit tests build temporary stand-in /proc and cgroupfs trees synchronously"
)]
#![expect(
    unsafe_code,
    reason = "tests set real user.delegate extended attributes with libc::setxattr"
)]

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use goodfetch_protocol::plugin::Limits;
use tempfile::TempDir;

use super::{CgroupError, detect_in, prepare, prepare_in, sweep_stale_in};

/// Builds a stand-in `/proc` and cgroup2 mount tree under a temporary folder.
struct FakeCgroupEnv {
    _root: TempDir,
    proc: PathBuf,
    mount: PathBuf,
}

impl FakeCgroupEnv {
    fn new(self_cgroup_path: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let proc = root.path().join("proc");
        let mount = root.path().join("cgroup");
        fs::create_dir_all(proc.join("self")).unwrap();
        fs::create_dir_all(&mount).unwrap();
        let mount_str = mount.to_str().unwrap();
        fs::write(
            proc.join("self/mountinfo"),
            format!(
                "29 24 0:26 / {mount_str} rw,nosuid,nodev,noexec,relatime - cgroup2 cgroup2 rw\n"
            ),
        )
        .unwrap();
        fs::write(proc.join("self/cgroup"), format!("0::{self_cgroup_path}\n")).unwrap();
        let self_dir = mount.join(self_cgroup_path.trim_start_matches('/'));
        fs::create_dir_all(&self_dir).unwrap();
        Self {
            _root: root,
            proc,
            mount,
        }
    }

    fn dir(&self, hierarchy_path: &str) -> PathBuf {
        let dir = self.mount.join(hierarchy_path.trim_start_matches('/'));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}

/// Sets `user.delegate` on `path` using real `libc::setxattr`.
fn set_user_delegate(path: &Path, value: &[u8]) {
    let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let name = b"user.delegate\0";
    // SAFETY: `c_path` and `name` are NUL-terminated, and `value` lives across the call.
    let rc = unsafe {
        libc::setxattr(
            c_path.as_ptr(),
            name.as_ptr().cast(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    assert_eq!(
        rc,
        0,
        "setxattr(user.delegate) on {} failed: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}

/// Finds a PID that does not exist on the host (`kill(pid, 0)` returns `ESRCH`).
fn dead_pid() -> u32 {
    for candidate in [4_000_000_u32, 3_500_000, 2_500_000, 999_999] {
        // SAFETY: signal 0 only checks process existence.
        let rc = unsafe { libc::kill(candidate.cast_signed(), 0) };
        if rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return candidate;
        }
    }
    panic!("could not find an unused PID for stale-cgroup cleanup test");
}

/// Covers: story:7-21, setting:plugin.delegated_cgroup
#[test]
fn explicit_setting_takes_precedence_over_xattr_and_accepts_mount_or_hierarchy_path() {
    let env = FakeCgroupEnv::new("/app.slice/auto.service");
    let auto_dir = env.dir("/app.slice/auto.service");
    set_user_delegate(&auto_dir, b"1");
    let explicit_dir = env.dir("/app.slice/explicit.scope");

    assert_eq!(
        detect_in(&env.proc, Some(&explicit_dir)).unwrap(),
        Some(explicit_dir.clone())
    );
    assert_eq!(
        detect_in(&env.proc, Some(Path::new("/app.slice/explicit.scope"))).unwrap(),
        Some(explicit_dir)
    );
}

/// Covers: story:7-21, setting:plugin.delegated_cgroup
#[test]
fn invalid_explicit_setting_fails_without_falling_back_to_xattr() {
    let env = FakeCgroupEnv::new("/app.slice/auto.service");
    let auto_dir = env.dir("/app.slice/auto.service");
    set_user_delegate(&auto_dir, b"1");

    for bad in [
        Path::new("relative/cgroup"),
        Path::new("/app.slice/../escape"),
        Path::new("/app.slice/missing.scope"),
    ] {
        let error = detect_in(&env.proc, Some(bad)).unwrap_err();
        assert!(
            matches!(error, CgroupError::InvalidPath(_)),
            "expected InvalidPath for `{}`: {error}",
            bad.display()
        );
    }

    // Against real `/proc`, an existing directory outside cgroup2 is refused.
    let not_cgroup = tempfile::tempdir().unwrap();
    let error = prepare(Some(not_cgroup.path())).unwrap_err();
    assert!(
        matches!(error, CgroupError::NotCgroup2(_)),
        "expected NotCgroup2 for non-cgroup2 directory: {error}"
    );
}

/// Covers: story:7-21
#[test]
fn auto_xattr_detection_matches_self_and_subgroup_but_refuses_systemd_units() {
    // 1. Direct `user.delegate=1` on self cgroup.
    let env = FakeCgroupEnv::new("/app.slice/goodfetch.service");
    let self_dir = env.dir("/app.slice/goodfetch.service");
    assert_eq!(detect_in(&env.proc, None).unwrap(), None);
    set_user_delegate(&self_dir, b"0");
    assert_eq!(detect_in(&env.proc, None).unwrap(), None);
    set_user_delegate(&self_dir, b"1");
    assert_eq!(detect_in(&env.proc, None).unwrap(), Some(self_dir));

    // 2. DelegateSubgroup / engine leaf under a delegated service parent.
    let subgroup_env = FakeCgroupEnv::new("/app.slice/goodfetch.service/engine");
    let parent = subgroup_env.dir("/app.slice/goodfetch.service");
    set_user_delegate(&parent, b"1");
    assert_eq!(detect_in(&subgroup_env.proc, None).unwrap(), Some(parent));

    // 3. A systemd unit child under a delegated parent is NOT delegated itself.
    let unit_child_env = FakeCgroupEnv::new("/app.slice/parent.service/child.scope");
    let parent_unit = unit_child_env.dir("/app.slice/parent.service");
    set_user_delegate(&parent_unit, b"1");
    assert_eq!(detect_in(&unit_child_env.proc, None).unwrap(), None);

    // 4. `user@1000.service` carries `user.delegate=1` for systemd itself,
    // never for arbitrary children beneath it.
    let user_mgr_env = FakeCgroupEnv::new("/user.slice/user-1000.slice/user@1000.service/leaf");
    let user_mgr = user_mgr_env.dir("/user.slice/user-1000.slice/user@1000.service");
    set_user_delegate(&user_mgr, b"1");
    assert_eq!(detect_in(&user_mgr_env.proc, None).unwrap(), None);
}

/// Covers: story:7-21
#[test]
fn prepare_migrates_sole_engine_pid_and_enables_memory_and_pids_controllers() {
    let env = FakeCgroupEnv::new("/app.slice/goodfetch.scope");
    let root = env.dir("/app.slice/goodfetch.scope");
    set_user_delegate(&root, b"1");
    fs::write(
        root.join("cgroup.controllers"),
        "cpuset cpu io memory pids\n",
    )
    .unwrap();
    fs::write(root.join("cgroup.subtree_control"), "").unwrap();
    fs::write(
        root.join("cgroup.procs"),
        format!("{}\n", std::process::id()),
    )
    .unwrap();

    let delegated = prepare_in(&env.proc, None).unwrap().unwrap();
    assert_eq!(delegated.root(), root.as_path());
    assert!(root.join("engine").is_dir());
    assert_eq!(
        fs::read_to_string(root.join("engine/cgroup.procs"))
            .unwrap()
            .trim(),
        "0"
    );
    let subtree = fs::read_to_string(root.join("cgroup.subtree_control")).unwrap();
    assert!(
        subtree.contains("+memory"),
        "subtree_control was: {subtree:?}"
    );
    assert!(
        subtree.contains("+pids"),
        "subtree_control was: {subtree:?}"
    );
}

/// Covers: story:7-21
#[test]
fn prepare_refuses_foreign_pids_or_missing_controllers_and_accepts_already_enabled_root() {
    // 1. Foreign PID in root prevents silently migrating another process.
    let busy_env = FakeCgroupEnv::new("/app.slice/busy.scope");
    let busy_root = busy_env.dir("/app.slice/busy.scope");
    set_user_delegate(&busy_root, b"1");
    fs::write(busy_root.join("cgroup.controllers"), "memory pids\n").unwrap();
    fs::write(busy_root.join("cgroup.subtree_control"), "").unwrap();
    fs::write(
        busy_root.join("cgroup.procs"),
        format!("{}\n999999\n", std::process::id()),
    )
    .unwrap();
    let error = prepare_in(&busy_env.proc, None).unwrap_err();
    assert!(matches!(error, CgroupError::Busy { .. }), "got {error}");
    assert!(!busy_root.join("engine").exists());

    // 2. Missing required controller fails cleanly.
    let missing_env = FakeCgroupEnv::new("/app.slice/nopids.scope");
    let missing_root = missing_env.dir("/app.slice/nopids.scope");
    set_user_delegate(&missing_root, b"1");
    fs::write(missing_root.join("cgroup.controllers"), "cpu memory\n").unwrap();
    fs::write(missing_root.join("cgroup.subtree_control"), "").unwrap();
    let error = prepare_in(&missing_env.proc, None).unwrap_err();
    assert!(
        matches!(error, CgroupError::MissingControllers { .. }),
        "got {error}"
    );

    // 3. Already-enabled root succeeds without moving processes.
    let ready_env = FakeCgroupEnv::new("/app.slice/ready.scope/engine");
    let ready_root = ready_env.dir("/app.slice/ready.scope");
    set_user_delegate(&ready_root, b"1");
    fs::write(ready_root.join("cgroup.controllers"), "memory pids\n").unwrap();
    fs::write(ready_root.join("cgroup.subtree_control"), "memory pids\n").unwrap();
    let delegated = prepare_in(&ready_env.proc, None).unwrap().unwrap();
    assert_eq!(delegated.root(), ready_root.as_path());
}

/// Covers: story:7-21
#[test]
fn instance_cgroup_writes_limits_detects_oom_and_removes_on_stop_or_drop() {
    let env = FakeCgroupEnv::new("/app.slice/ready.scope/engine");
    let root = env.dir("/app.slice/ready.scope");
    set_user_delegate(&root, b"1");
    fs::write(root.join("cgroup.controllers"), "memory pids\n").unwrap();
    fs::write(root.join("cgroup.subtree_control"), "memory pids\n").unwrap();
    let delegated = prepare_in(&env.proc, None).unwrap().unwrap();

    let limits = Limits {
        memory: 32 * 1024 * 1024,
        processes: 4,
        ..Limits::default()
    };
    let inst = delegated.create_instance(&limits).unwrap();
    let inst_path = inst.path().to_path_buf();
    assert!(inst_path.is_dir());
    assert_eq!(
        fs::read_to_string(inst_path.join("memory.max"))
            .unwrap()
            .trim(),
        limits.memory.to_string()
    );
    assert_eq!(
        fs::read_to_string(inst_path.join("memory.swap.max"))
            .unwrap()
            .trim(),
        "0"
    );
    assert_eq!(
        fs::read_to_string(inst_path.join("memory.oom.group"))
            .unwrap()
            .trim(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(inst_path.join("pids.max"))
            .unwrap()
            .trim(),
        "4"
    );

    fs::write(
        inst_path.join("memory.events"),
        "low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\noom_group_kill 0\n",
    )
    .unwrap();
    assert!(!inst.oom_killed());
    fs::write(
        inst_path.join("memory.events"),
        "low 0\nhigh 0\nmax 1\noom 1\noom_kill 2\noom_group_kill 1\n",
    )
    .unwrap();
    assert!(inst.oom_killed());
    fs::write(inst_path.join("pids.events"), "max 3\n").unwrap();
    assert_eq!(inst.pids_max_events(), 3);

    inst.remove().unwrap();
    assert!(!inst_path.exists());

    // Dropping an instance cgroup also removes its directory.
    let dropped = delegated.create_instance(&limits).unwrap();
    let dropped_path = dropped.path().to_path_buf();
    assert!(dropped_path.is_dir());
    drop(dropped);
    assert!(!dropped_path.exists());
}

/// Covers: story:7-21
#[test]
fn sweep_stale_removes_only_dead_pid_plugin_directories() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_pid();
    let stale_dir = root.path().join(format!("goodfetch-plugin-{dead}-1"));
    let live_dir = root
        .path()
        .join(format!("goodfetch-plugin-{}-99", std::process::id()));
    let engine_dir = root.path().join("engine");
    fs::create_dir(&stale_dir).unwrap();
    fs::create_dir(&live_dir).unwrap();
    fs::create_dir(&engine_dir).unwrap();

    sweep_stale_in(root.path());

    assert!(
        !stale_dir.exists(),
        "stale dead-PID cgroup should be removed"
    );
    assert!(live_dir.exists(), "live-PID cgroup must be preserved");
    assert!(
        engine_dir.exists(),
        "non-plugin directory must be preserved"
    );
}
