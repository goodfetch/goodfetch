//! Starting a process Plugin confined (ADR 0033): the engine, which runs
//! many threads, never confines itself, so it starts a launcher, the
//! Product executable's hidden `plugin-shim` mode, with a [`Launch`] in its
//! environment and nothing else. The launcher's one thread confines itself
//! to the launch's policy, then replaces itself with the Plugin, which
//! keeps the confinement: an empty environment holding only the policy's
//! variables and [`COOKIE_VARIABLE`], its private temporary folder as its
//! working folder, no handle beyond stdio, and its manifest's resource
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
    /// Present on Linux when the engine created a dedicated child cgroup v2
    /// for this Plugin instance (ADR 0033, issue 3960): the launcher opens
    /// `<linux_cgroup>/cgroup.procs` before confinement, joins it after
    /// confinement, closes the descriptor before `exec`, and applies only
    /// `RLIMIT_CPU` and `RLIMIT_NOFILE`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linux_cgroup: Option<PathBuf>,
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
    #[error("cannot start the Plugin: {0}")]
    Start(io::Error),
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
            Self::Start(_) => 252,
            Self::Limits(_) => 253,
            Self::DisallowedProgram(_) => 254,
        }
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
    use std::os::unix::process::CommandExt as _;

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
    let control_fd = match launch.proxy_relay.as_ref() {
        Some(relay) => match claim_relay_control_fd(relay.control_fd) {
            Ok(fd) => Some(fd),
            Err(reason) => return LaunchError::Confine(reason),
        },
        None => None,
    };
    let cgroup_join = match launch.linux_cgroup.as_deref() {
        Some(dir) => match crate::linux::cgroup::open_for_join(dir) {
            Ok(join) => Some(join),
            Err(error) => return LaunchError::Limits(error),
        },
        None => None,
    };
    let extra_close_fds: Vec<std::os::fd::RawFd> = cgroup_join
        .as_ref()
        .map(crate::linux::cgroup::CgroupJoin::as_raw_fd)
        .into_iter()
        .collect();
    let relay_port =
        match apply_linux_confinement(launch, sandbox_helper, control_fd, &extra_close_fds) {
            Ok(port) => port,
            Err(error) => return error,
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
    if let Some(join) = cgroup_join {
        if let Err(error) = join.join_self() {
            return LaunchError::Limits(error);
        }
        if let Err(error) = crate::linux::limits::limit_self_in_cgroup(&launch.policy.limits) {
            return LaunchError::Limits(error);
        }
    } else if let Err(error) = crate::linux::limits::limit_self(&launch.policy.limits) {
        return LaunchError::Limits(error);
    }
    let mut env: Vec<(String, String)> = launch
        .env()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    if let (Some(relay), Some(port)) = (&launch.proxy_relay, relay_port) {
        push_proxy_env(&mut env, &relay.username, &relay.password, port);
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "the launcher's one thread replaces itself with the Plugin: no runtime runs here (ADR 0033)"
    )]
    let error = std::process::Command::new(&launch.program)
        .args(&launch.args)
        .env_clear()
        .envs(env)
        .exec();
    LaunchError::Start(error)
}

#[cfg(target_os = "linux")]
fn apply_linux_confinement(
    launch: &Launch,
    sandbox_helper: bool,
    control_fd: Option<std::os::fd::OwnedFd>,
    extra_close_fds: &[std::os::fd::RawFd],
) -> Result<Option<u16>, LaunchError> {
    use crate::linux::{
        ConfineError, MechanismKind, confine_for_sandbox, confine_self_reduced,
        confine_self_with_relay,
    };

    if sandbox_helper {
        // The helper never runs reduced confinement: its security boundary is
        // that it always confines with capabilities dropped, `no_new_privs`,
        // its baseline seccomp filter, and the caller's policy filter.
        match confine_for_sandbox(
            &launch.policy,
            MechanismKind::of_kernel(),
            control_fd,
            extra_close_fds,
        ) {
            Ok((_, port)) => Ok(port),
            Err(ConfineError::Unavailable(reason)) => {
                Err(LaunchError::Unavailable(reason.to_owned()))
            }
            Err(error) => Err(LaunchError::Confine(error.to_string())),
        }
    } else if launch.reduced_confinement {
        confine_self_reduced(&launch.policy, control_fd, extra_close_fds)
            .map_err(|error| LaunchError::Confine(error.to_string()))
    } else {
        match confine_self_with_relay(
            &launch.policy,
            MechanismKind::of_kernel(),
            control_fd,
            extra_close_fds,
        ) {
            Ok((_, port)) => Ok(port),
            Err(ConfineError::Unavailable(reason)) => {
                Err(LaunchError::Unavailable(reason.to_owned()))
            }
            Err(error) => Err(LaunchError::Confine(error.to_string())),
        }
    }
}

/// Validates that an inherited `proxy_relay.control_fd` is an open `AF_UNIX`
/// socket (`>= 3`) and claims exclusive [`std::os::fd::OwnedFd`] ownership
/// *before* opening any other descriptor (such as `cgroup.procs`), preventing
/// FD-number collisions and double-close aborts (ADR 0033, issue 3960).
#[cfg(target_os = "linux")]
#[expect(
    unsafe_code,
    reason = "verifying an inherited AF_UNIX control socket descriptor uses fcntl and getsockopt"
)]
fn claim_relay_control_fd(fd: libc::c_int) -> Result<std::os::fd::OwnedFd, String> {
    if fd < 3 {
        return Err(format!("invalid proxy relay control_fd {fd}: must be >= 3"));
    }
    // SAFETY: `fcntl(F_GETFD)` checks whether `fd` is open without mutating it.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
        return Err(format!(
            "proxy relay control_fd {fd} is not open: {}",
            io::Error::last_os_error()
        ));
    }
    let mut domain: libc::c_int = 0;
    let mut len = libc::socklen_t::try_from(size_of::<libc::c_int>())
        .expect("invariant: size_of::<c_int>() fits socklen_t");
    // SAFETY: `domain` and `len` are valid out-pointers for `SO_DOMAIN`.
    if unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_DOMAIN,
            (&raw mut domain).cast(),
            &raw mut len,
        )
    } == -1
    {
        return Err(format!(
            "proxy relay control_fd {fd} is not a socket: {}",
            io::Error::last_os_error()
        ));
    }
    if domain != libc::AF_UNIX {
        return Err(format!(
            "proxy relay control_fd {fd} has socket domain {domain}, expected AF_UNIX"
        ));
    }
    // SAFETY: `fd` is verified open and exclusively inherited by `plugin-shim`.
    Ok(unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) })
}

#[cfg(target_os = "macos")]
fn start(launch: &Launch) -> LaunchError {
    use std::os::unix::process::CommandExt as _;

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
        Ok(_) => {}
        Err(ConfineError::Unavailable(reason)) if !launch.reduced_confinement => {
            return LaunchError::Unavailable(reason);
        }
        Err(ConfineError::Unavailable(_)) => {}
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
    if let Err(error) = macos::limits::limit_self(&launch.policy.limits) {
        return LaunchError::Limits(error);
    }
    let mut env: Vec<(String, String)> = launch
        .env()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    if let Some(proxy) = &launch.proxy_loopback {
        push_proxy_env(&mut env, &proxy.username, &proxy.password, proxy.port);
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "the launcher's one thread replaces itself with the Plugin: no runtime runs here (ADR 0033)"
    )]
    let error = std::process::Command::new(&launch.program)
        .args(&launch.args)
        .env_clear()
        .envs(env)
        .exec();
    LaunchError::Start(error)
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
            ConfineError::Start(error) => Self::Start(error),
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
