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
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};

use goodfetch_protocol::plugin::Limits;
use tempfile::TempDir;

use super::{
    CgroupError, detect_in_fake, open_for_join, prepare, prepare_in_fake, sweep_stale_dirfd,
    sweep_stale_in,
};

/// Builds a stand-in `/proc` and cgroup2 mount tree under a temporary folder.
struct FakeCgroupEnv {
    _root: TempDir,
    proc: PathBuf,
    mount: PathBuf,
}

impl FakeCgroupEnv {
    fn new(self_cgroup_path: &str) -> Self {
        Self::with_mount_root("/", self_cgroup_path)
    }

    fn with_mount_root(mount_root: &str, self_cgroup_path: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let proc = root.path().join("proc");
        let mount = root.path().join("cgroup");
        fs::create_dir_all(proc.join("self")).unwrap();
        fs::create_dir_all(&mount).unwrap();
        let mount_str = mount.to_str().unwrap();
        fs::write(
            proc.join("self/mountinfo"),
            format!(
                "29 24 0:26 {mount_root} {mount_str} rw,nosuid,nodev,noexec,relatime - cgroup2 cgroup2 rw\n"
            ),
        )
        .unwrap();
        fs::write(proc.join("self/cgroup"), format!("0::{self_cgroup_path}\n")).unwrap();
        let env = Self {
            _root: root,
            proc,
            mount,
        };
        env.ensure_procs_chain(Path::new(""));
        let rel = if mount_root == "/" {
            self_cgroup_path.trim_start_matches('/')
        } else {
            self_cgroup_path
                .strip_prefix(mount_root)
                .map_or("", |rest| rest.trim_start_matches('/'))
        };
        if !rel.is_empty() {
            env.ensure_procs_chain(Path::new(rel));
        }
        env
    }

    fn ensure_procs_chain(&self, rel: &Path) {
        let mut current = self.mount.clone();
        fs::create_dir_all(&current).unwrap();
        let root_procs = current.join("cgroup.procs");
        if !root_procs.exists() {
            fs::write(&root_procs, "").unwrap();
        }
        for comp in rel.components() {
            current.push(comp);
            fs::create_dir_all(&current).unwrap();
            let procs = current.join("cgroup.procs");
            if !procs.exists() {
                fs::write(&procs, "").unwrap();
            }
        }
    }

    fn dir(&self, hierarchy_path: &str) -> PathBuf {
        let rel = hierarchy_path.trim_start_matches('/');
        self.ensure_procs_chain(Path::new(rel));
        self.mount.join(rel)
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
        detect_in_fake(&env.proc, Some(&explicit_dir)).unwrap(),
        Some(explicit_dir.clone())
    );
    assert_eq!(
        detect_in_fake(&env.proc, Some(Path::new("/app.slice/explicit.scope"))).unwrap(),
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
        let error = detect_in_fake(&env.proc, Some(bad)).unwrap_err();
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

/// Covers: story:7-21, setting:plugin.delegated_cgroup
#[test]
fn symlink_delegated_cgroup_and_symlink_cgroup_procs_are_rejected() {
    let env = FakeCgroupEnv::new("/app.slice/goodfetch.scope");
    let real_dir = env.dir("/app.slice/goodfetch.scope");

    // 1. Symlink inside the mount pointing to a valid cgroup dir is rejected.
    let inside_symlink = env.mount.join("app.slice/sym.scope");
    symlink(&real_dir, &inside_symlink).unwrap();
    let error = detect_in_fake(&env.proc, Some(&inside_symlink)).unwrap_err();
    assert!(
        matches!(error, CgroupError::InvalidPath(_)),
        "expected InvalidPath for symlink under mount: {error}"
    );

    // 2. Symlink outside the mount pointing to a real cgroup2 directory is rejected.
    let outside = tempfile::tempdir().unwrap();
    let outside_symlink = outside.path().join("cg_symlink");
    symlink("/sys/fs/cgroup", &outside_symlink).unwrap();
    let error = prepare(Some(&outside_symlink)).unwrap_err();
    assert!(
        matches!(error, CgroupError::InvalidPath(_)),
        "expected InvalidPath for external symlink to cgroup2: {error}"
    );

    // 3. Intermediate symlink component is rejected.
    let sym_parent = env.mount.join("sym_parent");
    symlink(env.mount.join("app.slice"), &sym_parent).unwrap();
    let through_symlink = sym_parent.join("goodfetch.scope");
    let error = detect_in_fake(&env.proc, Some(&through_symlink)).unwrap_err();
    assert!(
        matches!(error, CgroupError::InvalidPath(_)),
        "expected InvalidPath for intermediate symlink component: {error}"
    );

    // 4. `open_for_join` rejects a non-cgroup2 directory containing a symlink
    // `cgroup.procs -> /sys/fs/cgroup/cgroup.procs` and rejects a symlink dir.
    let fake_dir = outside.path().join("fake_inst");
    fs::create_dir(&fake_dir).unwrap();
    symlink("/sys/fs/cgroup/cgroup.procs", fake_dir.join("cgroup.procs")).unwrap();
    assert!(
        open_for_join(&fake_dir).is_err(),
        "open_for_join must reject non-cgroup2 dir with symlinked cgroup.procs"
    );
    assert!(
        open_for_join(&outside_symlink).is_err(),
        "open_for_join must reject symlinked directory"
    );
}

/// Covers: story:7-21, setting:plugin.delegated_cgroup
#[test]
fn bind_mounted_cgroup2_rejects_unmatched_explicit_path_and_checks_all_mounts() {
    // 1. Single bind-mounted cgroup2 (`mount.root != "/"`): an unmatched
    // explicit path MUST return `InvalidPath`, NEVER silently resolve to `mount.point`.
    let env = FakeCgroupEnv::with_mount_root("/docker/container-1", "/docker/container-1/engine");
    let valid = env.dir("/goodfetch.scope");
    let error = detect_in_fake(&env.proc, Some(Path::new("/does/not/exist"))).unwrap_err();
    assert!(
        matches!(error, CgroupError::InvalidPath(_)),
        "unmatched explicit path under bind-mounted cgroup2 must return InvalidPath: {error}"
    );
    // Matching explicit hierarchy path beneath `mount.root` succeeds.
    assert_eq!(
        detect_in_fake(
            &env.proc,
            Some(Path::new("/docker/container-1/goodfetch.scope"))
        )
        .unwrap(),
        Some(valid.clone())
    );
    // Full mount path beneath `mount.point` also succeeds.
    assert_eq!(
        detect_in_fake(&env.proc, Some(&valid)).unwrap(),
        Some(valid)
    );

    // 2. Multiple `cgroup2` mounts in `mountinfo`: first mount is bind-mounted
    // elsewhere, second mount covers `/` and holds the explicit path.
    let second_mount = env._root.path().join("cgroup-full");
    let second_target = second_mount.join("app.slice/second.scope");
    fs::create_dir_all(&second_target).unwrap();
    fs::write(second_target.join("cgroup.procs"), "").unwrap();
    let mountinfo = format!(
        "29 24 0:26 /docker/container-1 {} rw - cgroup2 cgroup2 rw\n\
         30 24 0:26 / {} rw - cgroup2 cgroup2 rw\n",
        env.mount.display(),
        second_mount.display()
    );
    fs::write(env.proc.join("self/mountinfo"), mountinfo).unwrap();
    assert_eq!(
        detect_in_fake(&env.proc, Some(Path::new("/app.slice/second.scope"))).unwrap(),
        Some(second_target)
    );
}

/// Covers: story:7-21
#[test]
fn auto_xattr_detection_matches_self_and_subgroup_but_refuses_systemd_units_and_false_xattrs() {
    // 1. Direct `user.delegate` on self cgroup: accepts `1`, `yes`, `true`,
    // rejects `0`, `false`, `no`, and handles values longer than 64 bytes (`ERANGE`).
    let env = FakeCgroupEnv::new("/app.slice/goodfetch.service");
    let self_dir = env.dir("/app.slice/goodfetch.service");
    assert_eq!(detect_in_fake(&env.proc, None).unwrap(), None);
    for falsy in [&b"0"[..], b"false", b"no", b"FALSE", b"other", b""] {
        set_user_delegate(&self_dir, falsy);
        assert_eq!(
            detect_in_fake(&env.proc, None).unwrap(),
            None,
            "falsy xattr {:?} must not count as delegated",
            String::from_utf8_lossy(falsy)
        );
    }
    let long_true = format!("{}true\n", " ".repeat(80));
    for truthy in [&b"1"[..], b"yes", b"true", b"YES", long_true.as_bytes()] {
        set_user_delegate(&self_dir, truthy);
        assert_eq!(
            detect_in_fake(&env.proc, None).unwrap(),
            Some(self_dir.clone()),
            "truthy xattr {:?} must count as delegated",
            String::from_utf8_lossy(truthy)
        );
    }

    // 2. DelegateSubgroup / engine leaf under a delegated service parent.
    let subgroup_env = FakeCgroupEnv::new("/app.slice/goodfetch.service/engine");
    let parent = subgroup_env.dir("/app.slice/goodfetch.service");
    set_user_delegate(&parent, b"1");
    assert_eq!(
        detect_in_fake(&subgroup_env.proc, None).unwrap(),
        Some(parent)
    );

    // 3. A systemd unit child under a delegated parent is NOT delegated itself.
    let unit_child_env = FakeCgroupEnv::new("/app.slice/parent.service/child.scope");
    let parent_unit = unit_child_env.dir("/app.slice/parent.service");
    set_user_delegate(&parent_unit, b"1");
    assert_eq!(detect_in_fake(&unit_child_env.proc, None).unwrap(), None);

    // 4. `user@1000.service` carries `user.delegate=1` for systemd itself,
    // never for itself OR arbitrary children beneath it.
    let user_mgr_child_env =
        FakeCgroupEnv::new("/user.slice/user-1000.slice/user@1000.service/leaf");
    let user_mgr = user_mgr_child_env.dir("/user.slice/user-1000.slice/user@1000.service");
    set_user_delegate(&user_mgr, b"1");
    assert_eq!(
        detect_in_fake(&user_mgr_child_env.proc, None).unwrap(),
        None
    );

    let user_mgr_self_env = FakeCgroupEnv::new("/user.slice/user-1000.slice/user@1000.service");
    let user_mgr_self = user_mgr_self_env.dir("/user.slice/user-1000.slice/user@1000.service");
    set_user_delegate(&user_mgr_self, b"1");
    assert_eq!(
        detect_in_fake(&user_mgr_self_env.proc, None).unwrap(),
        None,
        "user@<uid>.service itself must not be auto-detected as delegated"
    );
}

/// Covers: story:7-21, setting:plugin.delegated_cgroup
#[test]
fn prepare_rejects_unwritable_root_and_unwritable_lca_even_when_controllers_enabled() {
    // SAFETY: `geteuid` takes no pointers and always succeeds.
    if unsafe { libc::geteuid() } == 0 {
        // Root bypasses DAC mode bits in Linux kernel `faccessat`.
        return;
    }

    // 1. Live `/sys/fs/cgroup` (root-owned, already has `memory pids`) MUST fail at `prepare()`.
    if Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        let error = prepare(Some(Path::new("/"))).unwrap_err();
        assert!(
            matches!(
                error,
                CgroupError::PermissionDenied { .. } | CgroupError::MissingControllers { .. }
            ),
            "unprivileged prepare(Some(\"/\")) must fail closed at prepare(): {error}"
        );
    }

    // 2. Unwritable root directory with already-enabled controllers fails with PermissionDenied.
    let env = FakeCgroupEnv::new("/app.slice/readonly.scope/engine");
    let root = env.dir("/app.slice/readonly.scope");
    fs::write(root.join("cgroup.controllers"), "memory pids\n").unwrap();
    fs::write(root.join("cgroup.subtree_control"), "memory pids\n").unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
    let error = prepare_in_fake(&env.proc, Some(&root)).unwrap_err();
    // Restore permissions so TempDir cleanup succeeds.
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        matches!(error, CgroupError::PermissionDenied { .. }),
        "expected PermissionDenied for unwritable root: {error}"
    );

    // 3. Disjoint writable root whose LCA `cgroup.procs` is NOT writable fails with PermissionDenied.
    let lca_env = FakeCgroupEnv::new("/user.slice/session-1.scope");
    let target = lca_env.dir("/user.slice/delegated.scope");
    fs::write(target.join("cgroup.controllers"), "memory pids\n").unwrap();
    fs::write(target.join("cgroup.subtree_control"), "memory pids\n").unwrap();
    let lca_procs = lca_env.mount.join("user.slice/cgroup.procs");
    fs::set_permissions(&lca_procs, fs::Permissions::from_mode(0o444)).unwrap();
    let error = prepare_in_fake(&lca_env.proc, Some(&target)).unwrap_err();
    fs::set_permissions(&lca_procs, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        matches!(error, CgroupError::PermissionDenied { .. }),
        "expected PermissionDenied for unwritable LCA cgroup.procs: {error}"
    );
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

    let delegated = prepare_in_fake(&env.proc, None).unwrap().unwrap();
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
    let error = prepare_in_fake(&busy_env.proc, None).unwrap_err();
    assert!(matches!(error, CgroupError::Busy { .. }), "got {error}");
    assert!(!busy_root.join("engine").exists());

    // 2. Missing required controller fails cleanly.
    let missing_env = FakeCgroupEnv::new("/app.slice/nopids.scope");
    let missing_root = missing_env.dir("/app.slice/nopids.scope");
    set_user_delegate(&missing_root, b"1");
    fs::write(missing_root.join("cgroup.controllers"), "cpu memory\n").unwrap();
    fs::write(missing_root.join("cgroup.subtree_control"), "").unwrap();
    let error = prepare_in_fake(&missing_env.proc, None).unwrap_err();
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
    let delegated = prepare_in_fake(&ready_env.proc, None).unwrap().unwrap();
    assert_eq!(delegated.root(), ready_root.as_path());
}

/// Covers: story:7-21
#[test]
fn instance_cgroup_writes_limits_retries_already_exists_detects_oom_and_removes_on_stop_or_drop() {
    let env = FakeCgroupEnv::new("/app.slice/ready.scope/engine");
    let root = env.dir("/app.slice/ready.scope");
    set_user_delegate(&root, b"1");
    fs::write(root.join("cgroup.controllers"), "memory pids\n").unwrap();
    fs::write(root.join("cgroup.subtree_control"), "memory pids\n").unwrap();
    let delegated = prepare_in_fake(&env.proc, None).unwrap().unwrap();

    // Pre-create the next sequence directory to simulate PID reuse collision.
    let next_seq = super::INSTANCE_SEQ.load(std::sync::atomic::Ordering::Relaxed);
    let colliding = root.join(format!(
        "goodfetch-plugin-{}-{next_seq}",
        std::process::id()
    ));
    fs::create_dir(&colliding).unwrap();

    let limits = Limits {
        memory: 32 * 1024 * 1024,
        processes: 4,
        ..Limits::default()
    };
    let inst = delegated.create_instance(&limits).unwrap();
    let inst_path = inst.path().to_path_buf();
    assert_ne!(
        inst_path, colliding,
        "create_instance must advance sequence past existing directory on AlreadyExists"
    );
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
    assert!(inst.handle().oom_killed());
    fs::write(inst_path.join("pids.events"), "max 3\n").unwrap();
    assert_eq!(inst.pids_max_events(), 3);

    inst.remove().unwrap();
    assert!(!inst_path.exists());

    // Dropping an instance cgroup also removes its directory without sleeping.
    let dropped = delegated.create_instance(&limits).unwrap();
    let dropped_path = dropped.path().to_path_buf();
    assert!(dropped_path.is_dir());
    drop(dropped);
    assert!(!dropped_path.exists());
}

/// Covers: story:7-21
#[test]
fn sweep_stale_refuses_non_cgroup2_root_and_dirfd_sweep_removes_only_dead_pid_directories() {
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

    // Public `sweep_stale_in` MUST verify `CGROUP2_SUPER_MAGIC` and refuse non-cgroup2 dirs.
    sweep_stale_in(root.path());
    assert!(
        stale_dir.exists(),
        "sweep_stale_in must refuse to delete directories outside cgroup2fs"
    );

    // Internal dirfd sweep on an already-verified root removes only dead-PID plugin dirs.
    let root_fd = super::open_dir_nofollow_final(root.path()).unwrap();
    sweep_stale_dirfd(&root_fd);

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
