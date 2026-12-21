//! A Plugin started through its launcher (ADR 0033): the probe executable
//! run as `plugin-shim` confines itself to the policy, then replaces
//! itself with a copy of the probe in the Plugin's bundle, which makes its
//! probe confined, from its private temporary folder.
#![expect(
    clippy::disallowed_methods,
    reason = "these tests start processes and make files outside any async worker"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use goodfetch_confinement::launch::{LAUNCH_VARIABLE, Launch, SHIM_COMMAND};
use goodfetch_confinement::linux::MechanismKind;
use goodfetch_confinement::linux::limits::Resource;
use goodfetch_confinement::linux::probe::{Probe, Report, Request};
use goodfetch_confinement::policy::{Instance, Policy};
use goodfetch_confinement::probes::{Access, Errno, Layout, Outcome};
use goodfetch_protocol::plugin::PluginManifest;
use rstest::rstest;
use serde_json::json;
use tempfile::TempDir;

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
        let root = tempfile::tempdir().unwrap();
        let layout = Layout::under(&fs::canonicalize(root.path()).unwrap());
        for folder in [&layout.bundle, &layout.runtime, &layout.instance] {
            fs::create_dir_all(folder).unwrap();
        }
        fs::copy(super::child_probe(), layout.bundle.join("probe")).unwrap();
        fs::write(layout.bundle.join("index.js"), "probe").unwrap();
        fs::write(root.path().join("elsewhere"), "probe").unwrap();
        let manifest = json!({
            "manifest_version": "0.1",
            "name": "probe",
            "version": "1.0.0",
            "kinds": ["proxy"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "probe",
            "network_level": "none",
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

    /// What the probe reports when its launcher starts it confined to the
    /// policy to make `probe`.
    fn launched(&self, probe: Probe) -> Report {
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
            reduced_confinement: false,
        };
        let status = shim_command(&launch).status().unwrap();
        let code = u8::try_from(status.code().unwrap()).unwrap();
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
        let status = Command::new(super::child_probe())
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

/// Starts the `plugin-shim` probe with a cleared environment, forwarding host
/// `ASAN_OPTIONS` when present so ASan-instrumented early exits keep their
/// sanitizer flags without leaking past `execve` (which installs policy env).
fn shim_command(launch: &Launch) -> Command {
    let mut command = Command::new(super::shim_probe());
    command
        .arg(SHIM_COMMAND)
        .env_clear()
        .env(LAUNCH_VARIABLE, serde_json::to_string(launch).unwrap())
        .stdin(Stdio::null());
    if let Some(asan_options) = std::env::var_os("ASAN_OPTIONS") {
        command.env("ASAN_OPTIONS", asan_options);
    }
    command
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
// `cpu_time` (`60`) is offset by `ceil(launcher_cpu)` with `hard = soft + 1`
// so `SIGXCPU` comes first without stealing from the Plugin's budget.
#[case::cpu_time(Resource::CpuTime, 60)]
#[case::open_files(Resource::OpenFiles, 32)]
fn a_launched_plugin_runs_under_each_limit_its_manifest_sets(
    #[case] resource: Resource,
    #[case] manifest_value: u64,
) {
    let plugin = Plugin::limited(&json!({
        "memory": 64 * 1024 * 1024,
        "cpu_time": 60,
        "open_files": 32,
    }));
    let ok = Report::Outcome(Outcome::Ok);
    if resource == Resource::CpuTime {
        // Positive control: unconfined process can raise `RLIMIT_CPU` past the
        // confined range, whereas inside the launched process `soft` stays in
        // `[budget, budget + ceil(consumed_cpu)]`, `hard == soft + 1`, raising
        // to `hard` succeeds, and raising to `hard + 1` returns `EPERM`.
        let unconfined = Plugin::unconfined(Probe::Raise {
            resource,
            to: manifest_value + 2,
        });
        let confined = plugin.launched(Probe::CpuLimit {
            budget: manifest_value,
        });
        assert_eq!(
            (unconfined, confined),
            (ok, Report::Outcome(Outcome::Errno(Errno::Eperm)))
        );
        return;
    }

    let raise = |to| Probe::Raise { resource, to };
    let unconfined = Plugin::unconfined(raise(manifest_value + 1));
    let up_to = plugin.launched(raise(manifest_value));
    let past = plugin.launched(raise(manifest_value + 1));

    assert_eq!(
        (unconfined, up_to, past),
        (ok, ok, Report::Outcome(Outcome::Errno(Errno::Eperm)))
    );
}

/// The test-only `goodfetch-confinement-probe plugin-shim` binary logs
/// `LaunchError::Start` diagnostics (step + decimal and hex OS error) to
/// stderr while leaving stdout empty and returning exit status `252`.
#[test]
fn probe_shim_logs_start_error_diagnostic_to_stderr_when_program_is_missing() {
    let plugin = Plugin::new();
    let launch = Launch {
        policy: plugin.policy.clone(),
        program: plugin.layout.bundle.join("does-not-exist"),
        args: Vec::new(),
        folder: plugin.layout.instance.clone(),
        proxy_relay: None,
        proxy_loopback: None,
        windows_broker: None,
        reduced_confinement: false,
    };

    let output = shim_command(&launch).output().unwrap();

    assert_eq!(output.status.code(), Some(252));
    assert!(
        output.stdout.is_empty(),
        "launcher must never write stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("execve failed"),
        "expected step context in probe stderr: {stderr:?}"
    );
    assert!(
        stderr.contains("os_error=2, 0x00000002"),
        "expected decimal+hex ENOENT in probe stderr: {stderr:?}"
    );
}
