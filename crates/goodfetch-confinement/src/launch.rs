//! Starting a process Plugin confined (ADR 0033): the engine, which runs
//! many threads, never confines itself, so it starts a launcher, the
//! Product executable's hidden `plugin-shim` mode, with a [`Launch`] in its
//! environment and nothing else. The launcher's one thread confines itself
//! to the launch's policy, then replaces itself with the Plugin, which
//! keeps the confinement: an empty environment holding only the policy's
//! variables and [`COOKIE_VARIABLE`] (plus host-derived OS baseline paths on
//! Windows, never inherited from the shell), its private temporary folder as
//! its working folder, no handle beyond stdio, and its manifest's resource
//! limits (`linux::limits`).
//!
//! The launcher writes nothing: its stdio are the Plugin's. Before the
//! Plugin starts, it answers through its exit status alone
//! ([`LaunchError::status`]).

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use goodfetch_protocol::home::PLUGINS;
use goodfetch_protocol::plugin::{COOKIE, COOKIE_VARIABLE, PluginResourceLimit};
use serde::{Deserialize, Serialize};

use crate::policy::Policy;

/// The launcher's one variable, which holds its [`Launch`] as JSON.
pub const LAUNCH_VARIABLE: &str = "GOODFETCH_PLUGIN_LAUNCH";

/// The Product executable's argument that runs it as the launcher.
pub const SHIM_COMMAND: &str = "plugin-shim";

/// Parameters for the `plugin-shim` loopback relay at `proxy_tcp` (ADR 0033,
/// issue 833): carries the inherited control FD and per-instance proxy
/// credentials injected into the Plugin's proxy environment variables.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyRelay {
    /// Inherited `AF_UNIX` control socket file descriptor (on Linux, FD 3).
    pub control_fd: i32,
    /// Per-instance proxy username.
    pub username: String,
    /// Per-instance proxy password.
    pub password: String,
}

impl fmt::Debug for ProxyRelay {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProxyRelay")
            .field("control_fd", &self.control_fd)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

/// Parameters for a direct loopback TCP proxy at `proxy_tcp` on hosts whose
/// confinement restricts outgoing network to one loopback port (macOS Seatbelt,
/// ADR 0033, issue 867).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyLoopback {
    /// Bound `127.0.0.1` port of the engine's per-instance proxy.
    pub port: u16,
    /// Per-instance proxy username.
    pub username: String,
    /// Per-instance proxy password.
    pub password: String,
}

impl fmt::Debug for ProxyLoopback {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProxyLoopback")
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

/// What the launcher starts, and under which policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launch {
    /// The policy it confines itself to before it starts the Plugin.
    pub policy: Policy,
    /// The Plugin's program: its entrypoint, or its runtime's interpreter.
    pub program: PathBuf,
    /// The program's arguments, its own name excluded.
    pub args: Vec<String>,
    /// The instance's private temporary folder, the Plugin's working folder.
    pub folder: PathBuf,
    /// Present for `proxy_tcp` when `plugin-shim` relays loopback TCP inside
    /// an isolated network namespace to the engine's per-instance proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_relay: Option<ProxyRelay>,
    /// Present for `proxy_tcp` on macOS and Windows where confinement allows
    /// outgoing TCP to the engine's loopback proxy port alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_loopback: Option<ProxyLoopback>,
    /// Present for `proxy_tcp` and `direct` on Windows to bind the instance to
    /// its `goodfetch-filter-broker` persistent WFP filters (ADR 0033,
    /// issue 879).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows_broker: Option<crate::windows::FilterBrokerGrant>,
    /// When `true`, apply every confinement layer the host offers instead of
    /// failing with `Unavailable` when a layer is missing: set only for a
    /// first-party Plugin whose Operator policy sets
    /// `plugins.<name>.reduced_confinement = true` (ADR 0033).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reduced_confinement: bool,
}

impl Launch {
    /// The Plugin's whole environment: the policy's variables and the
    /// cookie.
    pub fn env(&self) -> impl Iterator<Item = (&str, &str)> {
        self.policy
            .env
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .chain([(COOKIE_VARIABLE, COOKIE)])
    }
}

/// Why the launcher started no Plugin.
#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    /// Its variable is missing or holds no [`Launch`].
    #[error("the launcher's request cannot be read")]
    Request,
    /// This OS has no applier yet (#867, #873).
    #[error("this OS cannot confine a Plugin yet")]
    Unsupported,
    /// The host lacks what confinement needs.
    #[error("this host cannot confine a Plugin: {0}")]
    Unavailable(String),
    /// Confining failed for another reason.
    #[error("confining the Plugin failed: {0}")]
    Confine(String),
    /// The working folder cannot be entered.
    #[error("cannot enter the instance's folder: {0}")]
    Folder(io::Error),
    /// The handles beyond stdio cannot be closed.
    #[error("cannot close the handles beyond stdio: {0}")]
    Handles(io::Error),
    /// The OS refused to start the program.
    #[error("cannot start the Plugin ({step}): {source}")]
    Start {
        step: &'static str,
        #[source]
        source: io::Error,
    },
    /// The OS refused one of the Plugin's resource limits.
    #[error("cannot set the Plugin's resource limits: {0}")]
    Limits(io::Error),
    /// The helper refused to start a program outside the Plugin store and
    /// runtime cache (ADR 0033, issue 884).
    #[error("`{}` is outside the Plugin store and runtime cache", .0.display())]
    DisallowedProgram(PathBuf),
    /// A confined Plugin exceeded one of its manifest's resource limits (such
    /// as a Windows Job Object limit, ADR 0033, issue 873).
    #[error("the confined Plugin exceeded its `{0:?}` resource limit")]
    LimitExceeded(PluginResourceLimit),
    /// Windows' Smart App Control or another App Control policy blocked the
    /// Plugin executable or cached interpreter from starting (ADR 0039,
    /// issue 873).
    #[error("Smart App Control blocked `{}` from starting", .0.display())]
    BlockedBySmartAppControl(PathBuf),
}

/// The launcher's exit statuses that tell the host cannot confine a Plugin,
/// which the engine refuses with `confinement_unavailable`.
pub const UNAVAILABLE_STATUSES: [u8; 2] = [247, 248];

/// Exit status reported by the launcher when Windows' Smart App Control or
/// another App Control policy refused to start the Plugin executable or
/// interpreter (ADR 0039, issue 873).
pub const BLOCKED_BY_SMART_APP_CONTROL_STATUS: u8 = 236;

/// Maps a launcher exit status in `232..=235` back to the exceeded
/// [`PluginResourceLimit`], for engines reading a confined launcher's exit
/// status (ADR 0033, issue 873).
#[must_use]
pub const fn limit_exceeded_of_status(status: u8) -> Option<PluginResourceLimit> {
    match status {
        232 => Some(PluginResourceLimit::Memory),
        233 => Some(PluginResourceLimit::CpuTime),
        234 => Some(PluginResourceLimit::Processes),
        235 => Some(PluginResourceLimit::OpenFiles),
        _ => None,
    }
}

impl LaunchError {
    /// The launcher's exit status for it, disjoint from every status a
    /// confinement probe reports (`linux::probe`, `macos::probe`,
    /// `windows::probe`), so a runner that starts a probe through its launcher
    /// tells one from the other.
    pub fn status(&self) -> u8 {
        match self {
            Self::LimitExceeded(PluginResourceLimit::Memory) => 232,
            Self::LimitExceeded(PluginResourceLimit::CpuTime) => 233,
            Self::LimitExceeded(PluginResourceLimit::Processes) => 234,
            Self::LimitExceeded(PluginResourceLimit::OpenFiles) => 235,
            Self::BlockedBySmartAppControl(_) => BLOCKED_BY_SMART_APP_CONTROL_STATUS,
            Self::Request => 246,
            Self::Unsupported => 247,
            Self::Unavailable(_) => 248,
            Self::Confine(_) => 249,
            Self::Folder(_) => 250,
            Self::Handles(_) => 251,
            Self::Start { .. } => 252,
            Self::Limits(_) => 253,
            Self::DisallowedProgram(_) => 254,
        }
    }
}

/// Formats one diagnostic line for a [`LaunchError::Start`] failure, including
/// decimal and hexadecimal OS error codes when present, for test-only probe
/// binaries (`goodfetch-confinement-probe`).
#[must_use]
pub fn format_start_error_line(step: &str, error: &io::Error) -> String {
    match error.raw_os_error() {
        Some(code) => format!(
            "goodfetch-confinement: {step} failed (os_error={code}, 0x{:08x}): {error}\n",
            code.cast_unsigned()
        ),
        None => format!("goodfetch-confinement: {step} failed: {error}\n"),
    }
}

/// The folders `goodfetch-sandbox` allows a Plugin's program to live in under
/// Goodfetch `home` (and optional `browsers_path` override): the Plugin store
/// (`<home>/plugins`), the shared Browser/runtime cache (`<home>/browsers` or
/// `browsers_path`), and `<home>/runtimes`.
#[must_use]
pub fn allowed_roots(home: &Path, browsers_path: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = vec![
        home.join(PLUGINS),
        home.join("browsers"),
        home.join("runtimes"),
    ];
    if let Some(browsers) = browsers_path {
        roots.push(browsers.to_path_buf());
    }
    roots
}

/// Validates that `program` canonicalizes to an existing regular file strictly
/// inside one of `roots` (Plugin store or runtime cache), refusing traversal
/// or symlinks that escape those roots (ADR 0033, issue 884).
pub fn validate_program_in_roots(
    program: &Path,
    roots: &[PathBuf],
) -> Result<PathBuf, LaunchError> {
    let Ok(canonical_program) = std::fs::canonicalize(program) else {
        return Err(LaunchError::DisallowedProgram(program.to_path_buf()));
    };
    if !canonical_program.is_file() {
        return Err(LaunchError::DisallowedProgram(program.to_path_buf()));
    }
    for root in roots {
        let Ok(canonical_root) = std::fs::canonicalize(root) else {
            continue;
        };
        if canonical_program.starts_with(&canonical_root) && canonical_program != canonical_root {
            return Ok(canonical_program);
        }
    }
    Err(LaunchError::DisallowedProgram(program.to_path_buf()))
}

/// Runs the `goodfetch-sandbox` helper (ADR 0033, issue 884): parses its
/// [`Launch`], verifies `launch.program` lies inside `allowed_roots` (the
/// Plugin store or runtime cache), creates namespaces, drops every capability,
/// sets `no_new_privs`, installs the helper's baseline seccomp filter, then
/// installs Landlock and the caller's policy filter, and replaces itself with
/// the Plugin. Returns only on error.
pub fn sandbox_shim(launch: Option<&OsStr>, allowed_roots: &[PathBuf]) -> LaunchError {
    let Some(launch) = launch
        .and_then(OsStr::to_str)
        .and_then(|text| serde_json::from_str::<Launch>(text).ok())
    else {
        return LaunchError::Request;
    };
    let program = match validate_program_in_roots(&launch.program, allowed_roots) {
        Ok(program) => program,
        Err(error) => return error,
    };
    let mut verified = launch;
    verified.program = program;
    start_sandbox(&verified)
}

/// Runs the launcher: reads its [`Launch`] from `launch`, the value of its
/// environment's [`LAUNCH_VARIABLE`], confines the process and starts the
/// Plugin in its place. Call it first in the Product executable's `main`,
/// before anything starts a thread. It returns only when no Plugin
/// started.
pub fn shim(launch: Option<&OsStr>) -> LaunchError {
    let Some(launch) = launch
        .and_then(OsStr::to_str)
        .and_then(|text| serde_json::from_str::<Launch>(text).ok())
    else {
        return LaunchError::Request;
    };
    start(&launch)
}

/// Terminates a failed launcher process immediately with `status`.
///
/// On Unix, once [`shim`] or [`sandbox_shim`] has installed seccomp and lowered
/// `RLIMIT_DATA`, returning normally through [`std::process::ExitCode`] runs C
/// `atexit` handlers (such as sanitizer teardown calling `fork` or `mmap`),
/// which fail under the active confinement and replace the launcher's exit
/// status. Calling `libc::_exit` terminates via `exit_group` with zero
/// allocations.
#[cfg_attr(
    unix,
    expect(
        unsafe_code,
        reason = "terminating a confined launcher without running `atexit` handlers requires `libc::_exit` (ADR 0033)"
    )
)]
#[cfg_attr(
    not(unix),
    expect(
        clippy::exit,
        reason = "terminates the plugin-shim launcher process with the confined exit status on non-Unix hosts (ADR 0033)"
    )
)]
pub fn exit_after_shim(status: u8) -> ! {
    #[cfg(unix)]
    {
        // SAFETY: terminates the calling process immediately via `exit_group`
        // without running `atexit` handlers or touching heap memory.
        unsafe {
            libc::_exit(i32::from(status));
        }
    }
    #[cfg(not(unix))]
    {
        std::process::exit(i32::from(status));
    }
}

#[cfg(target_os = "linux")]
fn start(launch: &Launch) -> LaunchError {
    start_linux(launch, false)
}

#[cfg(target_os = "linux")]
fn start_sandbox(launch: &Launch) -> LaunchError {
    start_linux(launch, true)
}

#[cfg(target_os = "linux")]
fn start_linux(launch: &Launch, sandbox_helper: bool) -> LaunchError {
    use crate::linux::{
        ConfineError, MechanismKind, confine_for_sandbox, confine_self_reduced,
        confine_self_with_relay,
    };

    if let Err(error) = crate::linux::close_beyond_stdio() {
        return LaunchError::Handles(error);
    }
    // Entered before the confinement, whose seccomp lists allow no `chdir`;
    // a mount namespace's new root keeps it, as the policy exposes it.
    let folder = match std::fs::canonicalize(&launch.folder)
        .and_then(|folder| std::env::set_current_dir(&folder).map(|()| folder))
    {
        Ok(folder) => folder,
        Err(error) => return LaunchError::Folder(error),
    };
    let control_fd = launch.proxy_relay.as_ref().map(|relay| relay.control_fd);
    let relay_port = if sandbox_helper {
        // The helper never runs reduced confinement: its security boundary is
        // that it always confines with capabilities dropped, `no_new_privs`,
        // its baseline seccomp filter, and the caller's policy filter.
        match confine_for_sandbox(&launch.policy, MechanismKind::of_kernel(), control_fd) {
            Ok((_, port)) => port,
            Err(ConfineError::Unavailable(reason)) => {
                return LaunchError::Unavailable(reason.to_owned());
            }
            Err(error) => return LaunchError::Confine(error.to_string()),
        }
    } else if launch.reduced_confinement {
        match confine_self_reduced(&launch.policy, control_fd) {
            Ok(port) => port,
            Err(error) => return LaunchError::Confine(error.to_string()),
        }
    } else {
        match confine_self_with_relay(&launch.policy, MechanismKind::of_kernel(), control_fd) {
            Ok((_, port)) => port,
            Err(ConfineError::Unavailable(reason)) => {
                return LaunchError::Unavailable(reason.to_owned());
            }
            Err(error) => return LaunchError::Confine(error.to_string()),
        }
    };
    match std::env::current_dir() {
        Ok(working) if working == folder => {}
        Ok(working) => {
            return LaunchError::Folder(std::io::Error::other(format!(
                "the confined launcher works from `{}`",
                working.display()
            )));
        }
        Err(error) => return LaunchError::Folder(error),
    }
    let mut env: Vec<(String, String)> = launch
        .env()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    if let (Some(relay), Some(port)) = (&launch.proxy_relay, relay_port) {
        push_proxy_env(&mut env, &relay.username, &relay.password, port);
    }
    let prepared = match PreparedExec::prepare(&launch.program, &launch.args, &env) {
        Ok(prepared) => prepared,
        Err(source) => {
            return LaunchError::Start {
                step: "PreparedExec::prepare",
                source,
            };
        }
    };
    if let Err(error) = crate::linux::limits::limit_self(&launch.policy.limits) {
        return LaunchError::Limits(error);
    }
    LaunchError::Start {
        step: "execve",
        source: prepared.exec(),
    }
}

#[cfg(target_os = "macos")]
fn start(launch: &Launch) -> LaunchError {
    use crate::macos::{self, ConfineError};

    if let Err(error) = macos::close_beyond_stdio() {
        return LaunchError::Handles(error);
    }
    let folder = match std::fs::canonicalize(&launch.folder)
        .and_then(|folder| std::env::set_current_dir(&folder).map(|()| folder))
    {
        Ok(folder) => folder,
        Err(error) => return LaunchError::Folder(error),
    };
    let proxy_port = launch.proxy_loopback.as_ref().map(|proxy| proxy.port);
    match macos::confine_self(&launch.policy, proxy_port) {
        Err(ConfineError::Unavailable(reason)) if !launch.reduced_confinement => {
            return LaunchError::Unavailable(reason);
        }
        Ok(_) | Err(ConfineError::Unavailable(_)) => {}
        Err(error) => return LaunchError::Confine(error.to_string()),
    }
    match std::env::current_dir() {
        Ok(working) if working == folder => {}
        Ok(working) => {
            return LaunchError::Folder(std::io::Error::other(format!(
                "the confined launcher works from `{}`",
                working.display()
            )));
        }
        Err(error) => return LaunchError::Folder(error),
    }
    let mut env: Vec<(String, String)> = launch
        .env()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    if let Some(proxy) = &launch.proxy_loopback {
        push_proxy_env(&mut env, &proxy.username, &proxy.password, proxy.port);
    }
    let prepared = match PreparedExec::prepare(&launch.program, &launch.args, &env) {
        Ok(prepared) => prepared,
        Err(source) => {
            return LaunchError::Start {
                step: "PreparedExec::prepare",
                source,
            };
        }
    };
    if let Err(error) = macos::limits::limit_self(&launch.policy.limits) {
        return LaunchError::Limits(error);
    }
    LaunchError::Start {
        step: "execve",
        source: prepared.exec(),
    }
}

/// Pre-allocated `execve` payload built before `limit_self` lowers `RLIMIT_DATA`,
/// so zero heap allocations occur between applying resource limits and
/// replacing the process image (ADR 0033).
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct PreparedExec {
    argv_storage: Vec<std::ffi::CString>,
    envp_storage: Vec<std::ffi::CString>,
    argv_ptrs: Vec<*const libc::c_char>,
    envp_ptrs: Vec<*const libc::c_char>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl PreparedExec {
    fn prepare(program: &Path, args: &[String], env: &[(String, String)]) -> io::Result<Self> {
        use std::collections::BTreeMap;
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;

        if !program.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "program path must be absolute",
            ));
        }

        let mut argv_storage = Vec::with_capacity(args.len() + 1);
        argv_storage
            .push(CString::new(program.as_os_str().as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "program contains NUL")
            })?);
        for arg in args {
            argv_storage.push(CString::new(arg.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "argument contains NUL")
            })?);
        }

        // Deduplicate keys with last-writer-wins semantics, matching `Command::envs`.
        let mut dedup_env = BTreeMap::new();
        for (key, value) in env {
            if key.is_empty() || key.contains('=') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "environment variable name is empty or contains `=`",
                ));
            }
            dedup_env.insert(key.as_str(), value.as_str());
        }
        let mut envp_storage = Vec::with_capacity(dedup_env.len());
        for (key, value) in dedup_env {
            let mut entry = Vec::with_capacity(key.len() + 1 + value.len());
            entry.extend_from_slice(key.as_bytes());
            entry.push(b'=');
            entry.extend_from_slice(value.as_bytes());
            envp_storage.push(CString::new(entry).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "environment entry contains NUL",
                )
            })?);
        }

        let argv_ptrs = vec![std::ptr::null(); argv_storage.len() + 1];
        let envp_ptrs = vec![std::ptr::null(); envp_storage.len() + 1];

        Ok(Self {
            argv_storage,
            envp_storage,
            argv_ptrs,
            envp_ptrs,
        })
    }

    /// Replaces the current single-threaded launcher process with the prepared
    /// executable without allocating on the heap; returns only if `execve` fails.
    #[expect(
        unsafe_code,
        reason = "replacing the confined launcher after `limit_self` requires raw `libc::execve` with zero heap allocations (ADR 0033)"
    )]
    fn exec(mut self) -> io::Error {
        for (slot, arg) in self.argv_ptrs.iter_mut().zip(&self.argv_storage) {
            *slot = arg.as_ptr();
        }
        for (slot, entry) in self.envp_ptrs.iter_mut().zip(&self.envp_storage) {
            *slot = entry.as_ptr();
        }
        // SAFETY: `self.argv_storage` and `self.envp_storage` stay owned and
        // unmoved inside `self` for the full duration of `libc::execve`. Every
        // element is a valid NUL-terminated `CString`; `argv_storage` always
        // contains `program` at index 0, so `self.argv_ptrs[0]` is a valid
        // NUL-terminated path; both `argv_ptrs` and `envp_ptrs` have a trailing
        // NULL terminator pre-allocated before `limit_self`. Resetting
        // `SIGPIPE` to `SIG_DFL` matches `std::process::Command::exec` (Rust's
        // runtime sets `SIG_IGN`, which raw `execve` would otherwise preserve
        // into the Plugin), performs zero heap allocations, and uses
        // `rt_sigaction` permitted by seccomp/Seatbelt. Emptying the signal
        // mask also matches `Command::exec`: a signal the launcher blocks would
        // otherwise stay blocked in the Plugin. `empty` and `prev_mask` are
        // valid `sigset_t` values on this stack frame, `sigemptyset` and
        // `sigprocmask` are async-signal-safe and allocate nothing. On
        // `execve` failure we capture `errno` first, then restore the previous
        // mask and `SIGPIPE` handler.
        unsafe {
            let prev_sigpipe = libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            let mut empty: libc::sigset_t = std::mem::zeroed();
            let mut prev_mask: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&raw mut empty);
            let mask_set =
                libc::sigprocmask(libc::SIG_SETMASK, &raw const empty, &raw mut prev_mask) == 0;
            libc::execve(
                self.argv_ptrs[0],
                self.argv_ptrs.as_ptr(),
                self.envp_ptrs.as_ptr(),
            );
            let error = io::Error::last_os_error();
            if mask_set {
                libc::sigprocmask(
                    libc::SIG_SETMASK,
                    &raw const prev_mask,
                    std::ptr::null_mut(),
                );
            }
            if prev_sigpipe != libc::SIG_ERR {
                let _ = libc::signal(libc::SIGPIPE, prev_sigpipe);
            }
            error
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn push_proxy_env(env: &mut Vec<(String, String)>, username: &str, password: &str, port: u16) {
    let http_url = format!("http://{username}:{password}@127.0.0.1:{port}");
    let socks_url = format!("socks5h://{username}:{password}@127.0.0.1:{port}");
    for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
        env.push((key.to_owned(), http_url.clone()));
    }
    for key in ["ALL_PROXY", "all_proxy"] {
        env.push((key.to_owned(), socks_url.clone()));
    }
}

impl From<crate::windows::ConfineError> for LaunchError {
    fn from(error: crate::windows::ConfineError) -> Self {
        use crate::windows::ConfineError;
        match error {
            ConfineError::Unavailable(reason) => Self::Unavailable(reason),
            ConfineError::Confine(reason) => Self::Confine(reason),
            ConfineError::Folder(error) => Self::Folder(error),
            ConfineError::Limits(error) => Self::Limits(error),
            ConfineError::Start { step, source } => Self::Start { step, source },
            ConfineError::LimitExceeded(limit) => Self::LimitExceeded(limit),
            ConfineError::BlockedBySmartAppControl(path) => Self::BlockedBySmartAppControl(path),
        }
    }
}

#[cfg(windows)]
fn start(launch: &Launch) -> LaunchError {
    let mut env_owned: Vec<(String, String)> = launch
        .env()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    if let Some(proxy) = &launch.proxy_loopback {
        push_proxy_env(&mut env_owned, &proxy.username, &proxy.password, proxy.port);
    }
    let env: Vec<(&str, &str)> = env_owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let spec = crate::windows::ProcessSpec {
        policy: &launch.policy,
        program: &launch.program,
        args: &launch.args,
        folder: &launch.folder,
        env: &env,
        broker_grant: launch.windows_broker.as_ref(),
    };
    match crate::windows::run_confined(&spec) {
        #[expect(
            clippy::exit,
            reason = "Windows confinement wrapper exits with the confined child's status (ADR 0033)"
        )]
        Ok(exit_code) => std::process::exit(exit_code),
        Err(error) => error.into(),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn start(_launch: &Launch) -> LaunchError {
    LaunchError::Unsupported
}

#[cfg(not(target_os = "linux"))]
fn start_sandbox(_launch: &Launch) -> LaunchError {
    LaunchError::Unsupported
}

#[cfg(test)]
mod tests;
