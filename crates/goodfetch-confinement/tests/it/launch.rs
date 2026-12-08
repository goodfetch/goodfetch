//! A Plugin started through its launcher (ADR 0033): the probe executable
//! run as `plugin-shim` confines itself to the policy, then replaces
//! itself with a copy of the probe in the Plugin's bundle, which makes its
//! probe confined, from its private temporary folder.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "these tests start processes and make files outside any async worker"
)]
#![expect(
    clippy::unwrap_used,
    reason = "test code, where STYLE.md allows unwrap; Clippy's test exemption does not reach integration-test helpers"
)]

use std::ffi::CString;
use std::fs;
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::symlink;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use goodfetch_confinement::launch::{
    LAUNCH_VARIABLE, Launch, LaunchError, ProxyRelay, SHIM_COMMAND,
};
use goodfetch_confinement::linux::MechanismKind;
use goodfetch_confinement::linux::cgroup;
use goodfetch_confinement::linux::limits::Resource;
use goodfetch_confinement::linux::probe::{Probe, Report, Request};
use goodfetch_confinement::policy::{Instance, Policy};
use goodfetch_confinement::probes::{Access, Errno, Layout, Outcome};
use goodfetch_protocol::plugin::PluginManifest;
use rstest::rstest;
use serde_json::json;
use tempfile::TempDir;

const PROBE: &str = env!("CARGO_BIN_EXE_goodfetch-confinement-probe");

/// The resource-limit mechanism a runner declares must apply to Linux Plugin
/// instances (ADR 0067, issue 3960): `cgroup_v2` or `rlimits`. A silent
/// fallback to `rlimits` on a `cgroup_v2` runner fails.
const DECLARED_LIMITS: &str = "GOODFETCH_TEST_PLUGIN_LIMITS";

/// Environment variables forwarded so `systemd-run --user --scope` reaches the
/// user's systemd session manager (matching `goodfetch-collie`'s `governor`
/// tests).
const USER_SESSION: [&str; 3] = ["PATH", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"];

/// A Plugin whose entrypoint is a copy of the probe executable, with its
/// bundle, runtime and private temporary folder under a fresh root.
struct Plugin {
    root: TempDir,
    layout: Layout,
    policy: Policy,
}

impl Plugin {
    fn new() -> Self {
        Self::limited(&json!({}))
    }

    /// A Plugin whose manifest sets `limits`.
    fn limited(limits: &serde_json::Value) -> Self {
        Self::limited_with_network(limits, "none")
    }

    /// A Plugin whose manifest sets `limits` and `network_level`.
    fn limited_with_network(limits: &serde_json::Value, network_level: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let layout = Layout::under(&fs::canonicalize(root.path()).unwrap());
        for folder in [&layout.bundle, &layout.runtime, &layout.instance] {
            fs::create_dir_all(folder).unwrap();
        }
        fs::copy(PROBE, layout.bundle.join("probe")).unwrap();
        fs::write(layout.bundle.join("index.js"), "probe").unwrap();
        fs::write(root.path().join("elsewhere"), "probe").unwrap();
        let manifest = json!({
            "manifest_version": "0.1",
            "name": "probe",
            "version": "1.0.0",
            "kinds": ["proxy"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "probe",
            "network_level": network_level,
            "limits": limits,
        });
        let manifest = PluginManifest::read(manifest.to_string().as_bytes()).unwrap();
        let instance = Instance {
            bundle: layout.bundle.clone(),
            runtime: None,
            folders: vec![layout.instance.clone()],
            ..Instance::default()
        };
        let policy = Policy::of(&manifest, &instance, &layout.places).unwrap();
        Self {
            root,
            layout,
            policy,
        }
    }

    /// What exit status the launcher+probe exits with when started confined to
    /// the policy, optionally inside `linux_cgroup`.
    fn launched_status(&self, probe: Probe, linux_cgroup: Option<&Path>) -> ExitStatus {
        let request = Request {
            probe,
            policy: None,
            mechanism: None,
            sandbox_baseline: false,
        };
        let launch = Launch {
            policy: self.policy.clone(),
            program: self.layout.bundle.join("probe"),
            args: vec![serde_json::to_string(&request).unwrap()],
            folder: self.layout.instance.clone(),
            proxy_relay: None,
            proxy_loopback: None,
            windows_broker: None,
            linux_cgroup: linux_cgroup.map(Path::to_path_buf),
            reduced_confinement: false,
        };
        Command::new(PROBE)
            .arg(SHIM_COMMAND)
            .env_clear()
            .env(LAUNCH_VARIABLE, serde_json::to_string(&launch).unwrap())
            .stdin(Stdio::null())
            .status()
            .unwrap()
    }

    /// What the probe reports when its launcher starts it confined to the
    /// policy to make `probe`.
    fn launched(&self, probe: Probe) -> Report {
        self.launched_in(probe, None)
    }

    /// What the probe reports when its launcher starts it confined to the
    /// policy, optionally inside `linux_cgroup`.
    fn launched_in(&self, probe: Probe, linux_cgroup: Option<&Path>) -> Report {
        let status = self.launched_status(probe, linux_cgroup);
        let code = u8::try_from(
            status
                .code()
                .unwrap_or_else(|| panic!("probe ended by signal: {status}")),
        )
        .unwrap();
        Report::of_status(code)
            .unwrap_or_else(|| panic!("the launcher started no probe: status {code}"))
    }

    /// What the probe reports when it makes `probe` unconfined, with no
    /// launcher: the positive control.
    fn unconfined(probe: Probe) -> Report {
        let request = Request {
            probe,
            policy: None,
            mechanism: None,
            sandbox_baseline: false,
        };
        let status = Command::new(PROBE)
            .arg(serde_json::to_string(&request).unwrap())
            .stdin(Stdio::null())
            .status()
            .unwrap();
        Report::of_status(u8::try_from(status.code().unwrap()).unwrap()).unwrap()
    }

    /// A file beside the Plugin's folders, which its policy grants nothing
    /// of.
    fn elsewhere(&self) -> PathBuf {
        fs::canonicalize(self.root.path())
            .unwrap()
            .join("elsewhere")
    }
}

/// The probe reads a file `path` names, relative to its working folder or
/// not.
fn read(path: impl AsRef<Path>) -> Probe {
    Probe::Path {
        access: Access::Read,
        path: path.as_ref().to_path_buf(),
    }
}

/// Covers: story:7-30
#[rstest]
#[case::its_bundle(|plugin: &Plugin| read(plugin.layout.bundle.join("index.js")), Outcome::Ok)]
#[case::its_temporary_folder_as_its_working_folder(|_: &Plugin| Probe::Path { access: Access::Write, path: PathBuf::from("written") }, Outcome::Ok)]
#[case::a_file_outside_its_policy(|plugin: &Plugin| read(plugin.elsewhere()), Outcome::Errno(Errno::Eacces))]
fn a_launched_plugin_runs_confined_from_its_temporary_folder(
    #[case] probe: fn(&Plugin) -> Probe,
    #[case] expected: Outcome,
) {
    let plugin = Plugin::new();
    // Without Landlock, a path outside the mount namespace's root is absent.
    let expected = match (expected, MechanismKind::of_kernel()) {
        (Outcome::Errno(Errno::Eacces), MechanismKind::MountNamespace) => {
            Outcome::Errno(Errno::Enoent)
        }
        (expected, _) => expected,
    };

    let report = plugin.launched(probe(&plugin));

    assert_eq!(report, Report::Outcome(expected));
}

/// Each limit its manifest sets holds a launched Plugin: it may set the
/// limit to its hard value, and not one past it, which the probe
/// unconfined may.
#[rstest]
#[case::memory(Resource::Memory, 64 * 1024 * 1024)]
// One second past its `cpu_time`, so that `SIGXCPU` comes first.
#[case::cpu_time(Resource::CpuTime, 61)]
#[case::open_files(Resource::OpenFiles, 32)]
fn a_launched_plugin_runs_under_each_limit_its_manifest_sets(
    #[case] resource: Resource,
    #[case] hard: u64,
) {
    let plugin = Plugin::limited(&json!({
        "memory": 64 * 1024 * 1024,
        "cpu_time": 60,
        "open_files": 32,
    }));
    let raise = |to| Probe::Raise { resource, to };

    let unconfined = Plugin::unconfined(raise(hard + 1));
    let up_to = plugin.launched(raise(hard));
    let past = plugin.launched(raise(hard + 1));

    let ok = Report::Outcome(Outcome::Ok);
    assert_eq!(
        (unconfined, up_to, past),
        (ok, ok, Report::Outcome(Outcome::Errno(Errno::Eperm)))
    );
}

fn check_declared_limits(active: &str, declared: Option<&str>) -> Result<(), String> {
    if let Some(expected) = declared
        && expected != active
    {
        return Err(format!(
            "this runner declares {DECLARED_LIMITS}={expected}, but `{active}` applied"
        ));
    }
    Ok(())
}

/// Without a delegated cgroup, a memory probe past `limits.memory` is refused
/// `ENOMEM` by `RLIMIT_DATA` (with a passing unconfined positive control), and
/// declaring `GOODFETCH_TEST_PLUGIN_LIMITS=cgroup_v2` rejects a fallback to
/// `rlimits` (ADRs 0033 and 0067, issue 3960).
///
/// Covers: story:7-21
#[test]
fn without_a_delegated_cgroup_rlimits_refuse_memory_with_enomem_and_silent_fallback_fails() {
    const MIB: usize = 1024 * 1024;
    let err = check_declared_limits("rlimits", Some("cgroup_v2")).unwrap_err();
    assert!(
        err.contains(DECLARED_LIMITS) && err.contains("cgroup_v2") && err.contains("rlimits"),
        "{err}"
    );
    assert!(check_declared_limits("cgroup_v2", Some("cgroup_v2")).is_ok());
    assert!(check_declared_limits("rlimits", Some("rlimits")).is_ok());

    let plugin = Plugin::limited(&json!({
        "memory": 16 * MIB,
        "cpu_time": 60,
        "open_files": 32,
    }));
    let allocate = Probe::AllocateMemory { bytes: 24 * MIB };
    assert_eq!(
        Plugin::unconfined(allocate.clone()),
        Report::Outcome(Outcome::Ok)
    );
    assert_eq!(
        plugin.launched(allocate),
        Report::Outcome(Outcome::Errno(Errno::Enomem))
    );
}

#[expect(
    unsafe_code,
    reason = "test sets user.delegate extended attribute on its delegated scope cgroup"
)]
fn set_user_delegate_xattr(path: &Path) {
    let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let attr = b"user.delegate\0";
    let value = b"1";
    // SAFETY: `c_path` and `attr` are NUL-terminated; `value` outlives the call.
    let rc = unsafe {
        libc::setxattr(
            c_path.as_ptr(),
            attr.as_ptr().cast(),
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

fn current_cgroup_v2_dir() -> PathBuf {
    let cgroups = fs::read_to_string("/proc/self/cgroup").unwrap();
    let hierarchy = cgroups
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .expect("process must have a cgroup v2 entry in /proc/self/cgroup");
    let relative = hierarchy.trim_start_matches('/');
    if relative.is_empty() {
        PathBuf::from("/sys/fs/cgroup")
    } else {
        PathBuf::from("/sys/fs/cgroup").join(relative)
    }
}

/// On a host where the engine runs in a delegated cgroup v2 (here a transient
/// `systemd-run --user --scope -p Delegate=yes` declaring
/// `GOODFETCH_TEST_PLUGIN_LIMITS=cgroup_v2`), an instance runs in a cgroup of
/// its own with `memory.max`, `memory.swap.max = 0`, and `pids.max` matching
/// its manifest, a memory probe past the limit is killed by the cgroup rather
/// than refused `ENOMEM`, a thread probe past `pids.max` returns `EAGAIN`,
/// `RLIMIT_CPU` and `RLIMIT_NOFILE` still hold while `RLIMIT_DATA` is omitted,
/// and the instance cgroup is removed once it stops (ADRs 0033 and 0067,
/// issue 3960).
///
/// Covers: story:7-21, setting:plugin.delegated_cgroup
#[test]
fn in_a_delegated_cgroup_v2_memory_and_processes_limits_are_enforced_and_cleaned_up() {
    let probe = {
        let mut cmd = Command::new("systemd-run");
        for name in USER_SESSION {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        cmd.args(["--user", "--scope", "--quiet", "-p", "Delegate=yes", "true"])
            .stdin(Stdio::null())
            .output()
    };
    match probe {
        Ok(out) if out.status.success() => {
            let exe = std::env::current_exe().unwrap();
            let unit = format!("goodfetch-test-cgroup-launch-{}", std::process::id());
            let mut cmd = Command::new("systemd-run");
            for name in USER_SESSION {
                if let Some(value) = std::env::var_os(name) {
                    cmd.env(name, value);
                }
            }
            let output = cmd
                .args([
                    "--user",
                    "--scope",
                    "--quiet",
                    "--unit",
                    &unit,
                    "-p",
                    "Delegate=yes",
                    "--",
                ])
                .arg(exe)
                .args([
                    "--exact",
                    "--ignored",
                    "launch::in_a_delegated_cgroup_v2_child",
                    "--nocapture",
                ])
                .env(DECLARED_LIMITS, "cgroup_v2")
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "delegated cgroup v2 child failed ({}):\nstdout:\n{}\nstderr:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
        other => {
            if let Some(detected_root) = cgroup::detect(None).ok().flatten() {
                run_delegated_cgroup_v2_probes(Some("cgroup_v2"), Some(&detected_root));
            } else {
                panic!(
                    "delegated cgroup v2 test requires `systemd-run --user --scope -p Delegate=yes` \
                     or an already-delegated cgroup v2: {other:?}"
                );
            }
        }
    }
}

#[test]
#[ignore = "run as a child by launch::in_a_delegated_cgroup_v2_memory_and_processes_limits_are_enforced_and_cleaned_up"]
fn in_a_delegated_cgroup_v2_child() {
    let declared = std::env::var(DECLARED_LIMITS).ok();
    run_delegated_cgroup_v2_probes(declared.as_deref(), None);
}

fn run_delegated_cgroup_v2_probes(declared: Option<&str>, explicit_root: Option<&Path>) {
    const MIB: usize = 1024 * 1024;
    let scope_dir = explicit_root.map_or_else(current_cgroup_v2_dir, Path::to_path_buf);

    // 1. Explicit `plugin.delegated_cgroup` path prepares the delegated scope
    // even when systemd omits `user.delegate` on a transient user scope.
    let delegated = cgroup::prepare(Some(&scope_dir))
        .expect("explicit delegated cgroup preparation must succeed");
    let active = if delegated.is_some() {
        "cgroup_v2"
    } else {
        "rlimits"
    };
    check_declared_limits(active, declared).unwrap();
    let delegated = delegated.expect("delegated cgroup must be active");
    assert_eq!(delegated.root(), scope_dir.as_path());

    // 2. Setting `user.delegate=1` on the scope root makes automatic xattr
    // detection find the same root from the migrated `<scope>/engine` leaf.
    set_user_delegate_xattr(&scope_dir);
    let auto_delegated = cgroup::prepare(None)
        .expect("auto xattr detection from engine leaf must succeed")
        .expect("auto xattr detection must find delegated scope");
    assert_eq!(auto_delegated.root(), scope_dir.as_path());

    let memory_limit = 16 * MIB;
    let processes_limit = 3_u32;
    let plugin = Plugin::limited(&json!({
        "memory": memory_limit,
        "cpu_time": 60,
        "open_files": 32,
        "processes": processes_limit,
    }));

    // 3. Instance cgroup exposes exact `memory.max`, `memory.swap.max = 0`,
    // and `pids.max` matching the manifest, and OOM-kills past `memory.max`.
    assert_cgroup_memory_probe(&delegated, &plugin, memory_limit, processes_limit, 24 * MIB);

    // 4. Processes probe (`pids.max = 3`) enforces task cap with `EAGAIN`.
    assert_cgroup_pids_probe(&delegated, &plugin);

    // 5. Inside a cgroup, `RLIMIT_CPU` and `RLIMIT_NOFILE` still hold while
    // `RLIMIT_DATA` is NOT capped (so memory is governed by `memory.max`).
    assert_cgroup_rlimits_split(&delegated, &plugin, 64 * MIB as u64);

    // 6. Symlink `cgroup.procs` in a non-cgroup2 dir is refused by `plugin-shim`.
    assert_symlink_cgroup_procs_rejected(&delegated, &plugin, 24 * MIB);

    // 7. `proxy_tcp` + `linux_cgroup`: relay child closes `cgroup.procs`, and
    // an unopened colliding `control_fd` fails cleanly with exit 249 (no abort).
    assert_proxy_tcp_relay_does_not_leak_cgroup_fd_or_abort_on_collision(
        &delegated,
        memory_limit,
        processes_limit,
    );

    // 8. `sweep_stale_in` kills a live task inside a stale dead-PID cgroup and
    // retries `rmdir` on `EBUSY` until the stale directory is removed.
    assert_sweep_stale_reaps_live_process(&delegated);
}

fn assert_cgroup_memory_probe(
    delegated: &cgroup::DelegatedCgroup,
    plugin: &Plugin,
    memory_limit: usize,
    processes_limit: u32,
    over_limit_bytes: usize,
) {
    let mem_inst = delegated.create_instance(&plugin.policy.limits).unwrap();
    let mem_inst_path = mem_inst.path().to_path_buf();
    assert_eq!(
        fs::read_to_string(mem_inst_path.join("memory.max"))
            .unwrap()
            .trim(),
        memory_limit.to_string()
    );
    if mem_inst_path.join("memory.swap.max").exists() {
        assert_eq!(
            fs::read_to_string(mem_inst_path.join("memory.swap.max"))
                .unwrap()
                .trim(),
            "0"
        );
    }
    assert_eq!(
        fs::read_to_string(mem_inst_path.join("pids.max"))
            .unwrap()
            .trim(),
        processes_limit.to_string()
    );

    let allocate = Probe::AllocateMemory {
        bytes: over_limit_bytes,
    };
    assert_eq!(
        Plugin::unconfined(allocate.clone()),
        Report::Outcome(Outcome::Ok)
    );
    let status = plugin.launched_status(allocate, Some(mem_inst.path()));
    assert_eq!(
        status.signal(),
        Some(libc::SIGKILL),
        "memory probe past cgroup limit must be OOM-killed with SIGKILL, not exit {:?}",
        status.code()
    );
    assert!(
        mem_inst.oom_killed(),
        "memory.events must record oom_kill / oom_group_kill"
    );
    mem_inst.remove().unwrap();
    assert!(
        !mem_inst_path.exists(),
        "instance cgroup directory must be removed once stopped"
    );
}

fn assert_cgroup_pids_probe(delegated: &cgroup::DelegatedCgroup, plugin: &Plugin) {
    assert_eq!(
        Plugin::unconfined(Probe::SpawnThreads { count: 4 }),
        Report::Outcome(Outcome::Ok)
    );
    let pids_inst = delegated.create_instance(&plugin.policy.limits).unwrap();
    let pids_inst_path = pids_inst.path().to_path_buf();
    assert_eq!(
        plugin.launched_in(Probe::SpawnThreads { count: 2 }, Some(pids_inst.path())),
        Report::Outcome(Outcome::Ok)
    );
    assert_eq!(
        plugin.launched_in(Probe::SpawnThreads { count: 4 }, Some(pids_inst.path())),
        Report::Outcome(Outcome::Errno(Errno::Eagain))
    );
    assert!(
        pids_inst.pids_max_events() >= 1,
        "pids.events must record max rejections"
    );
    pids_inst.remove().unwrap();
    assert!(
        !pids_inst_path.exists(),
        "pids instance cgroup directory must be removed once stopped"
    );
}

fn assert_cgroup_rlimits_split(
    delegated: &cgroup::DelegatedCgroup,
    plugin: &Plugin,
    higher_memory: u64,
) {
    let rlimit_inst = delegated.create_instance(&plugin.policy.limits).unwrap();
    let rlimit_inst_path = rlimit_inst.path().to_path_buf();
    assert_eq!(
        plugin.launched_in(
            Probe::Raise {
                resource: Resource::CpuTime,
                to: 62
            },
            Some(rlimit_inst.path())
        ),
        Report::Outcome(Outcome::Errno(Errno::Eperm))
    );
    assert_eq!(
        plugin.launched_in(
            Probe::Raise {
                resource: Resource::OpenFiles,
                to: 33
            },
            Some(rlimit_inst.path())
        ),
        Report::Outcome(Outcome::Errno(Errno::Eperm))
    );
    assert_eq!(
        plugin.launched_in(
            Probe::Raise {
                resource: Resource::Memory,
                to: higher_memory,
            },
            Some(rlimit_inst.path())
        ),
        Report::Outcome(Outcome::Ok)
    );
    rlimit_inst.remove().unwrap();
    assert!(
        !rlimit_inst_path.exists(),
        "rlimit-check instance cgroup directory must be removed once stopped"
    );
}

fn assert_symlink_cgroup_procs_rejected(
    delegated: &cgroup::DelegatedCgroup,
    plugin: &Plugin,
    over_limit_bytes: usize,
) {
    let inst = delegated.create_instance(&plugin.policy.limits).unwrap();
    let fake_dir = tempfile::tempdir().unwrap();
    symlink(
        inst.path().join("cgroup.procs"),
        fake_dir.path().join("cgroup.procs"),
    )
    .unwrap();
    let status = plugin.launched_status(
        Probe::AllocateMemory {
            bytes: over_limit_bytes,
        },
        Some(fake_dir.path()),
    );
    assert_eq!(
        status.code(),
        Some(i32::from(
            LaunchError::Limits(std::io::Error::other("")).status()
        )),
        "plugin-shim must refuse symlinked cgroup.procs with Limits status (253), got {status:?}"
    );
    inst.remove().unwrap();
}

fn assert_proxy_tcp_relay_does_not_leak_cgroup_fd_or_abort_on_collision(
    delegated: &cgroup::DelegatedCgroup,
    memory_limit: usize,
    processes_limit: u32,
) {
    let proxy_plugin = Plugin::limited_with_network(
        &json!({
            "memory": memory_limit,
            "cpu_time": 60,
            "open_files": 32,
            "processes": processes_limit,
        }),
        "proxy_tcp",
    );
    let inst = delegated
        .create_instance(&proxy_plugin.policy.limits)
        .unwrap();

    assert_proxy_tcp_collision_control_fd_fails_cleanly(&proxy_plugin, inst.path());
    assert_proxy_tcp_live_relay_does_not_leak_cgroup_fd(&proxy_plugin, inst.path());
    inst.remove().unwrap();
}

/// Unopened colliding `control_fd` (FD 3 not inherited) must fail cleanly
/// with `LaunchError::Confine` (249), never abort via IO-safety double-close.
fn assert_proxy_tcp_collision_control_fd_fails_cleanly(proxy_plugin: &Plugin, inst_path: &Path) {
    let collision_request = Request {
        probe: Probe::HoldUntilEof,
        policy: None,
        mechanism: None,
        sandbox_baseline: false,
    };
    let collision_launch = Launch {
        policy: proxy_plugin.policy.clone(),
        program: proxy_plugin.layout.bundle.join("probe"),
        args: vec![serde_json::to_string(&collision_request).unwrap()],
        folder: proxy_plugin.layout.instance.clone(),
        proxy_relay: Some(ProxyRelay {
            control_fd: 3,
            username: "u".to_owned(),
            password: "p".to_owned(),
        }),
        proxy_loopback: None,
        windows_broker: None,
        linux_cgroup: Some(inst_path.to_path_buf()),
        reduced_confinement: false,
    };
    let collision_status = Command::new(PROBE)
        .arg(SHIM_COMMAND)
        .env_clear()
        .env(
            LAUNCH_VARIABLE,
            serde_json::to_string(&collision_launch).unwrap(),
        )
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(
        collision_status.signal(),
        None,
        "colliding control_fd must not abort with a signal: {collision_status:?}"
    );
    assert_eq!(
        collision_status.code(),
        Some(i32::from(LaunchError::Confine(String::new()).status())),
        "unopened colliding control_fd must exit with Confine (249): {collision_status:?}"
    );
}

/// Real inherited `AF_UNIX` control socket on FD 3 + `linux_cgroup`:
/// verify the forked `proxy_tcp` relay child holds NO `cgroup.procs` FD open.
/// On hosts where AppArmor restricts unprivileged user namespaces, use
/// `reduced_confinement: true` so `plugin-shim` still forks the exact same
/// `relay::spawn_in_netns` / `run_relay_child` helper.
#[expect(
    unsafe_code,
    reason = "pre_exec duplicates the AF_UNIX relay control socket onto FD 3 for proxy_tcp"
)]
#[expect(
    clippy::disallowed_types,
    reason = "integration test opens a local AF_UNIX socketpair to pass as proxy_relay.control_fd"
)]
fn assert_proxy_tcp_live_relay_does_not_leak_cgroup_fd(proxy_plugin: &Plugin, inst_path: &Path) {
    let userns_available = Plugin::unconfined(Probe::UserNamespace) == Report::Outcome(Outcome::Ok);
    let (_engine_end, child_end) = std::os::unix::net::UnixStream::pair().unwrap();
    let child_fd = child_end.as_raw_fd();
    let hold_request = Request {
        probe: Probe::HoldUntilEof,
        policy: None,
        mechanism: None,
        sandbox_baseline: false,
    };
    let live_launch = Launch {
        policy: proxy_plugin.policy.clone(),
        program: proxy_plugin.layout.bundle.join("probe"),
        args: vec![serde_json::to_string(&hold_request).unwrap()],
        folder: proxy_plugin.layout.instance.clone(),
        proxy_relay: Some(ProxyRelay {
            control_fd: 3,
            username: "u".to_owned(),
            password: "p".to_owned(),
        }),
        proxy_loopback: None,
        windows_broker: None,
        linux_cgroup: Some(inst_path.to_path_buf()),
        reduced_confinement: !userns_available,
    };
    let mut cmd = Command::new(PROBE);
    cmd.arg(SHIM_COMMAND)
        .env_clear()
        .env(
            LAUNCH_VARIABLE,
            serde_json::to_string(&live_launch).unwrap(),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `dup2` + `fcntl(F_SETFD, 0)` are async-signal-safe and run in the
    // forked child before `exec` to expose `child_fd` at FD 3.
    unsafe {
        cmd.pre_exec(move || {
            if child_fd != 3 && libc::dup2(child_fd, 3) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(3, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().unwrap();
    drop(child_end);

    let inst_name = inst_path.file_name().unwrap().to_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut descendants = Vec::new();
    while Instant::now() < deadline {
        if let Some(early) = child.try_wait().unwrap() {
            panic!("proxy_tcp + linux_cgroup child exited unexpectedly: {early:?}");
        }
        let joined = fs::read_to_string(inst_path.join("cgroup.procs"))
            .unwrap_or_default()
            .lines()
            .any(|line| !line.trim().is_empty());
        if joined {
            descendants = descendant_pids(child.id());
            if !descendants.is_empty() {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !descendants.is_empty(),
        "expected forked proxy_tcp relay child beneath shim PID {} (cgroup `{inst_name}`)",
        child.id()
    );
    for pid in std::iter::once(child.id()).chain(descendants.iter().copied()) {
        if let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) {
            for entry in entries.flatten() {
                if let Ok(target) = fs::read_link(entry.path()) {
                    let target_str = target.to_string_lossy();
                    assert!(
                        !target_str.contains("cgroup.procs")
                            && !target_str.starts_with("/sys/fs/cgroup"),
                        "process {pid} leaked cgroup FD `{}` -> `{target_str}`",
                        entry.file_name().to_string_lossy()
                    );
                }
            }
        }
    }

    drop(child.stdin.take());
    let exit = child.wait().unwrap();
    assert_eq!(
        exit.code(),
        Some(0),
        "proxy_tcp + linux_cgroup probe must exit 0 cleanly, got {exit:?}"
    );
}

fn descendant_pids(root_pid: u32) -> Vec<u32> {
    let mut seen = Vec::new();
    let mut queue = vec![root_pid];
    while let Some(pid) = queue.pop() {
        let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for task in tasks.flatten() {
            let Ok(text) = fs::read_to_string(task.path().join("children")) else {
                continue;
            };
            for tok in text.split_whitespace() {
                if let Ok(child_pid) = tok.parse::<u32>()
                    && !seen.contains(&child_pid)
                {
                    seen.push(child_pid);
                    queue.push(child_pid);
                }
            }
        }
    }
    seen
}

#[expect(
    unsafe_code,
    reason = "finding an unused PID for the stale-cgroup sweep test uses kill(pid, 0)"
)]
fn unused_dead_pid() -> u32 {
    for candidate in [4_000_000_u32, 3_500_000, 2_500_000, 999_999] {
        // SAFETY: signal 0 checks process existence without delivering a signal.
        let rc = unsafe { libc::kill(candidate.cast_signed(), 0) };
        if rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return candidate;
        }
    }
    panic!("could not find an unused PID for stale-cgroup test");
}

fn assert_sweep_stale_reaps_live_process(delegated: &cgroup::DelegatedCgroup) {
    let dead = unused_dead_pid();
    let stale_dir = delegated
        .root()
        .join(format!("goodfetch-plugin-{dead}-999999"));
    fs::create_dir(&stale_dir).unwrap();
    let hold_request = Request {
        probe: Probe::HoldUntilEof,
        policy: None,
        mechanism: None,
        sandbox_baseline: false,
    };
    let mut child = Command::new(PROBE)
        .arg(serde_json::to_string(&hold_request).unwrap())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Place the live child into the stale cgroup so `sweep_stale_in` must
    // trigger `cgroup.kill` and retry `rmdir` past `EBUSY`.
    fs::write(stale_dir.join("cgroup.procs"), format!("{}\n", child.id())).unwrap();

    cgroup::sweep_stale_in(delegated.root());
    let _ = child.wait();
    assert!(
        !stale_dir.exists(),
        "sweep_stale_in must kill live processes and retry rmdir past EBUSY: {}",
        stale_dir.display()
    );
}
