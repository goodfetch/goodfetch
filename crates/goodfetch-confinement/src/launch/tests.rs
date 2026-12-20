use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::PathBuf;

use goodfetch_protocol::plugin::{COOKIE, COOKIE_VARIABLE, Limits, NetworkLevel};
use rstest::rstest;

use super::{Launch, LaunchError, format_start_error_line, shim};
use crate::policy::Policy;

fn launch(env: &[(&str, &str)]) -> Launch {
    Launch {
        policy: Policy {
            network_level: NetworkLevel::None,
            reads: Vec::new(),
            writes: Vec::new(),
            executables: Vec::new(),
            env: env
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            limits: Limits::default(),
        },
        program: PathBuf::from("/plugin/run"),
        args: Vec::new(),
        folder: PathBuf::from("/instance/tmp"),
        proxy_relay: None,
        proxy_loopback: None,
        windows_broker: None,
        reduced_confinement: false,
    }
}

#[test]
fn a_plugins_environment_is_the_policy_variables_and_the_cookie_alone() {
    let launch = launch(&[("API_URL", "https://api.example"), ("REGION", "eu")]);

    let env: BTreeMap<&str, &str> = launch.env().collect();

    assert_eq!(
        env,
        BTreeMap::from([
            ("API_URL", "https://api.example"),
            ("REGION", "eu"),
            (COOKIE_VARIABLE, COOKIE),
        ])
    );
}

#[rstest]
#[case::no_variable(None)]
#[case::no_launch(Some("{}"))]
#[case::not_json(Some("plugin"))]
fn a_launcher_without_a_readable_launch_starts_nothing(#[case] launch: Option<&str>) {
    let error = shim(launch.map(OsStr::new));

    assert!(matches!(error, LaunchError::Request), "{error}");
    assert_eq!(error.status(), 246);
}

#[cfg(target_os = "linux")]
#[test]
fn no_launcher_status_is_one_the_probe_reports() {
    use crate::linux::probe::Report;

    let errors = [
        LaunchError::LimitExceeded(goodfetch_protocol::plugin::PluginResourceLimit::Memory),
        LaunchError::LimitExceeded(goodfetch_protocol::plugin::PluginResourceLimit::CpuTime),
        LaunchError::LimitExceeded(goodfetch_protocol::plugin::PluginResourceLimit::Processes),
        LaunchError::LimitExceeded(goodfetch_protocol::plugin::PluginResourceLimit::OpenFiles),
        LaunchError::BlockedBySmartAppControl(PathBuf::from("plugin.exe")),
        LaunchError::Request,
        LaunchError::Unsupported,
        LaunchError::Unavailable(String::new()),
        LaunchError::Confine(String::new()),
        LaunchError::Folder(std::io::Error::other("")),
        LaunchError::Handles(std::io::Error::other("")),
        LaunchError::Start {
            step: "execve",
            source: std::io::Error::other(""),
        },
        LaunchError::Limits(std::io::Error::other("")),
        LaunchError::DisallowedProgram(PathBuf::from("/tmp/other")),
    ];

    let reported: Vec<_> = errors
        .iter()
        .filter_map(|error| Report::of_status(error.status()))
        .collect();

    assert_eq!(reported, Vec::new());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn prepared_exec_preallocates_null_terminated_argv_and_deduped_envp() {
    use std::ffi::CString;
    use std::path::Path;

    use super::PreparedExec;

    let args = vec!["--flag".to_owned(), "value".to_owned()];
    let env = vec![
        ("API_URL".to_owned(), "https://old.example".to_owned()),
        ("REGION".to_owned(), "eu".to_owned()),
        ("API_URL".to_owned(), "https://new.example".to_owned()),
    ];
    let prepared = PreparedExec::prepare(Path::new("/plugin/run"), &args, &env).unwrap();

    assert_eq!(
        prepared.argv_storage,
        vec![
            CString::new("/plugin/run").unwrap(),
            CString::new("--flag").unwrap(),
            CString::new("value").unwrap(),
        ]
    );
    assert_eq!(prepared.argv_ptrs.len(), 4);
    assert!(prepared.argv_ptrs.last().unwrap().is_null());

    assert_eq!(
        prepared.envp_storage,
        vec![
            CString::new("API_URL=https://new.example").unwrap(),
            CString::new("REGION=eu").unwrap(),
        ]
    );
    assert_eq!(prepared.envp_ptrs.len(), 3);
    assert!(prepared.envp_ptrs.last().unwrap().is_null());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[rstest]
#[case::relative_program("relative/probe", &[], &[])]
#[case::bare_program("probe", &[], &[])]
#[case::nul_in_program("/plugin/\0run", &[], &[])]
#[case::nul_in_arg("/plugin/run", &["bad\0arg"], &[])]
#[case::empty_env_key("/plugin/run", &[], &[("", "v")])]
#[case::equals_in_env_key("/plugin/run", &[], &[("A=B", "v")])]
#[case::nul_in_env_value("/plugin/run", &[], &[("A", "bad\0val")])]
fn prepared_exec_rejects_invalid_strings_before_limits(
    #[case] program: &str,
    #[case] args: &[&str],
    #[case] env: &[(&str, &str)],
) {
    use std::io::ErrorKind;
    use std::path::Path;

    use super::PreparedExec;

    let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let env: Vec<(String, String)> = env
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let err = PreparedExec::prepare(Path::new(program), &args, &env)
        .err()
        .expect("invalid execve input must fail before limits");
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn prepared_exec_returns_enoent_without_replacing_process_when_program_missing() {
    use std::io::ErrorKind;
    use std::path::Path;

    use super::PreparedExec;

    let prepared = PreparedExec::prepare(
        Path::new("/nonexistent/goodfetch-confinement-exec-missing"),
        &["arg1".to_owned()],
        &[("KEY".to_owned(), "VAL".to_owned())],
    )
    .unwrap();
    let err = prepared.exec();
    assert_eq!(err.kind(), ErrorKind::NotFound);
}

/// A signal the launcher blocks stays blocked across a raw `execve` unless
/// the launcher clears its mask, as `std::process::Command` does. The forked
/// launcher blocks `SIGUSR1`, then `exec`s `cat /proc/self/status` into a pipe.
#[cfg(target_os = "linux")]
#[test]
#[expect(
    unsafe_code,
    reason = "the test forks a launcher process and blocks a signal in it with raw libc calls"
)]
fn a_launched_program_starts_with_no_signal_blocked() {
    use std::io::Read as _;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::path::Path;

    use super::PreparedExec;

    let prepared = PreparedExec::prepare(
        Path::new("/bin/cat"),
        &["/proc/self/status".to_owned()],
        &[],
    )
    .unwrap();
    let mut fds = [0; 2];
    // SAFETY: `fds` is a writable array of two `c_int`, as `pipe` requires.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: `pipe` succeeded, so both descriptors are open and owned here.
    let (reader, writer) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    // SAFETY: the child calls only async-signal-safe functions (`sigemptyset`,
    // `sigaddset`, `sigprocmask`, `dup2`, `signal`, `execve`, `_exit`) and
    // allocates nothing: `prepared` was built before the fork.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
    if pid == 0 {
        // SAFETY: as above; `set` is a valid `sigset_t` on the child's stack,
        // and `writer` stays open until `execve` or `_exit`.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&raw mut set);
            libc::sigaddset(&raw mut set, libc::SIGUSR1);
            libc::sigprocmask(libc::SIG_BLOCK, &raw const set, std::ptr::null_mut());
            libc::dup2(writer.as_raw_fd(), libc::STDOUT_FILENO);
            let _ = prepared.exec();
            libc::_exit(127);
        }
    }
    drop(writer);
    let mut status_text = String::new();
    std::fs::File::from(reader)
        .read_to_string(&mut status_text)
        .unwrap();
    let mut wait_status = 0;
    // SAFETY: `pid` is this process's own child, and `wait_status` is writable.
    assert_eq!(unsafe { libc::waitpid(pid, &raw mut wait_status, 0) }, pid);
    assert!(
        libc::WIFEXITED(wait_status) && libc::WEXITSTATUS(wait_status) == 0,
        "the launched program failed: {wait_status:#x}"
    );

    let blocked = status_text
        .lines()
        .find_map(|line| line.strip_prefix("SigBlk:"))
        .map(str::trim);
    assert_eq!(blocked, Some("0000000000000000"), "{status_text}");
}

#[test]
fn format_start_error_line_includes_step_os_code_and_trailing_newline() {
    let os_err = std::io::Error::from_raw_os_error(5);
    let line = format_start_error_line("CreateProcessW", &os_err);
    assert!(line.ends_with('\n'), "expected trailing newline: {line:?}");
    assert_eq!(line.lines().count(), 1, "expected single line: {line:?}");
    assert!(line.contains("CreateProcessW"), "missing step: {line:?}");
    assert!(
        line.contains("os_error=5"),
        "missing decimal code: {line:?}"
    );
    assert!(line.contains("0x00000005"), "missing hex code: {line:?}");

    let custom_err = std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "environment entry contains NUL",
    );
    let custom_line = format_start_error_line("build_windows_env_block", &custom_err);
    assert!(
        custom_line.ends_with('\n'),
        "expected trailing newline: {custom_line:?}"
    );
    assert_eq!(custom_line.lines().count(), 1);
    assert!(custom_line.contains("build_windows_env_block"));
    assert!(custom_line.contains("environment entry contains NUL"));
}
