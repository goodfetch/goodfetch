use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;

use goodfetch_confinement::launch::{LAUNCH_VARIABLE, Launch, LaunchError};
use goodfetch_confinement::policy::Policy;
use goodfetch_protocol::plugin::{Limits, NetworkLevel, PluginResourceLimit};
use rstest::rstest;

use super::{Ended, shim_command_with};

/// The wait status of a process that exited with `code`.
fn exited(code: i32) -> ExitStatus {
    ExitStatus::from_raw(code << 8)
}

/// Covers: `story:7-105`, `error:plugin_limit_exceeded`, `error:executable_blocked_by_smart_app_control`
#[rstest]
#[case::the_host_cannot_confine_it(
    exited(i32::from(LaunchError::Unavailable(String::new()).status())),
    Ended::ConfinementUnavailable
)]
#[case::the_os_has_no_confinement(
    exited(i32::from(LaunchError::Unsupported.status())),
    Ended::ConfinementUnavailable
)]
#[case::smart_app_control_blocked_it(
    exited(i32::from(LaunchError::BlockedBySmartAppControl(PathBuf::from("plugin.exe")).status())),
    Ended::BlockedBySmartAppControl
)]
#[case::job_memory_limit_exceeded(
    exited(i32::from(LaunchError::LimitExceeded(PluginResourceLimit::Memory).status())),
    Ended::LimitExceeded(PluginResourceLimit::Memory)
)]
#[case::job_cpu_limit_exceeded(
    exited(i32::from(LaunchError::LimitExceeded(PluginResourceLimit::CpuTime).status())),
    Ended::LimitExceeded(PluginResourceLimit::CpuTime)
)]
#[case::job_processes_limit_exceeded(
    exited(i32::from(LaunchError::LimitExceeded(PluginResourceLimit::Processes).status())),
    Ended::LimitExceeded(PluginResourceLimit::Processes)
)]
#[case::job_open_files_limit_exceeded(
    exited(i32::from(LaunchError::LimitExceeded(PluginResourceLimit::OpenFiles).status())),
    Ended::LimitExceeded(PluginResourceLimit::OpenFiles)
)]
#[case::its_launcher_failed_otherwise(
    exited(i32::from(LaunchError::Request.status())),
    Ended::Exited(Some(246))
)]
#[case::it_exited(exited(0), Ended::Exited(Some(0)))]
#[case::a_signal_killed_it(ExitStatus::from_raw(9), Ended::Exited(None))]
fn an_instance_that_ended_says_why(#[case] status: ExitStatus, #[case] expected: Ended) {
    assert_eq!(Ended::of(status), expected);
}

fn sample_launch() -> Launch {
    Launch {
        policy: Policy {
            network_level: NetworkLevel::None,
            reads: Vec::new(),
            writes: Vec::new(),
            executables: Vec::new(),
            env: BTreeMap::new(),
            limits: Limits::default(),
        },
        program: PathBuf::from("/usr/bin/true"),
        args: Vec::new(),
        folder: PathBuf::from("/tmp/goodfetch-plugin-test"),
        proxy_relay: None,
        proxy_loopback: None,
        windows_broker: None,
        reduced_confinement: false,
    }
}

#[test]
fn shim_command_preserves_asan_options_across_env_clear() {
    let launch = sample_launch();
    let command = shim_command_with(
        Path::new("/usr/bin/goodfetch"),
        &launch,
        &[("GOODFETCH_TEST".to_owned(), "1".to_owned())],
        Some(OsStr::new("detect_leaks=0:halt_on_error=0")),
    )
    .unwrap();
    let envs: BTreeMap<_, _> = command
        .as_std()
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_os_string(), v?.to_os_string())))
        .collect();
    assert_eq!(
        envs.get(OsStr::new("ASAN_OPTIONS"))
            .map(std::ffi::OsString::as_os_str),
        Some(OsStr::new("detect_leaks=0:halt_on_error=0"))
    );
    assert_eq!(
        envs.get(OsStr::new("GOODFETCH_TEST"))
            .map(std::ffi::OsString::as_os_str),
        Some(OsStr::new("1"))
    );
    assert!(envs.contains_key(OsStr::new(LAUNCH_VARIABLE)));

    let without_asan =
        shim_command_with(Path::new("/usr/bin/goodfetch"), &launch, &[], None).unwrap();
    let envs_without: BTreeMap<_, _> = without_asan
        .as_std()
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_os_string(), v?.to_os_string())))
        .collect();
    assert!(!envs_without.contains_key(OsStr::new("ASAN_OPTIONS")));
}
