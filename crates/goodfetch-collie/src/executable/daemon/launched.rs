//! The Daemon's process (ADRs 0024, 0031 and 0098): started by a Client
//! or `daemon start` from the pick's versioned copy, detached from the
//! starter's process group, or by the major's service, which gives its
//! place to the pick when it is not the pick and hands the socket its
//! service manager listens on to the Daemon. It waits for the serving
//! lock, listens or takes that socket, publishes its runtime file and
//! prints it, serves until it stops, and starts the pick when it hands
//! over, except under a service, whose next connection starts the pick.
#![expect(
    clippy::disallowed_methods,
    reason = "the Daemon's process reads the machine's files and starts processes before and outside any async worker (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead as _, BufReader};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{ExitCode, Stdio};
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::accounts::{self, AccountsStore};
use goodfetch_engine::browser_cache;
use goodfetch_engine::children::give_huge_pages_as_started;
use goodfetch_engine::daemon::files::{DaemonFiles, FileLock};
use goodfetch_engine::daemon::service::LaunchedCommand;
use goodfetch_engine::daemon::{DaemonEnd, DaemonOptions, Drain, Holds, LiveViewAt, Succession};
use goodfetch_engine::endpoint::new_token;
use goodfetch_engine::home::Home;
use goodfetch_engine::ops::Ops;
use goodfetch_engine::run_state::install::InstallDatabase;
use goodfetch_engine::settings::{Resolved, get_or_default};
use goodfetch_engine::transport::{DaemonListener, Network};
use goodfetch_engine::{Dependencies, Engine};
use goodfetch_protocol::browser_cache::{ArtifactId, ArtifactKind};
use goodfetch_protocol::daemon::{
    ADDRESS, DRAIN_GRACE, DaemonEndpoint, DaemonRuntimeFile, DaemonToken, IDLE_TIMEOUT,
};
use goodfetch_protocol::live_view::ENABLED as LIVE_VIEW_ENABLED;

use super::{Failure, Machine, MajorsPick, per_install, unavailable};
use crate::executable::output;
use crate::runtime;

/// Starts the Daemon's process from `executable`, the versioned copy of
/// build `build`, and waits for the runtime file it prints once ready.
pub(super) fn launch(
    executable: &Path,
    build: &str,
    keep_alive: bool,
    environment: &BTreeMap<OsString, OsString>,
    home: &Home,
) -> Result<DaemonRuntimeFile, Failure> {
    std::fs::create_dir_all(home.root()).map_err(unavailable("Goodfetch home cannot be made"))?;
    let mut command = std::process::Command::new(executable);
    command
        .args(LaunchedCommand::started(build, keep_alive).arguments())
        .env_clear()
        .envs(environment)
        .current_dir(home.root())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    detach(&mut command);
    give_huge_pages_as_started(&mut command);
    keep_own_standard_handles();
    let mut child = command
        .spawn()
        .map_err(unavailable("the Daemon's process cannot start"))?;
    let stdout = child
        .stdout
        .take()
        .expect("invariant: the Daemon's stdout is piped");
    let mut ready = String::new();
    let read = BufReader::new(stdout).read_line(&mut ready);
    // The Daemon outlives this process: it is never waited for here.
    drop(child);
    match read {
        Ok(read) if read > 0 => serde_json::from_str(&ready).map_err(|error| {
            Failure::Unavailable(format!(
                "the Daemon printed no runtime file once ready: {error}"
            ))
        }),
        _ => Err(Failure::Unavailable(format!(
            "the Daemon exited before it was ready; its log is in {}",
            home.logs().display()
        ))),
    }
}

/// Upper bound for the per-descriptor `fcntl(FD_CLOEXEC)` fallback when
/// `close_range(CLOSE_RANGE_CLOEXEC)` is unavailable.
#[cfg(unix)]
const MAX_FD_SCAN: libc::c_int = 65_536;

/// Queries the process's open-descriptor soft limit before `fork` so the
/// async-signal-safe `pre_exec` fallback never calls `getrlimit` post-fork.
#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "getrlimit is a POSIX C call that reads the process's open-descriptor ceiling before fork (STYLE.md, `unsafe`)"
)]
fn open_fd_limit() -> libc::c_int {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid writable `libc::rlimit` value.
    let ok = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } == 0;
    if !ok || limit.rlim_cur == libc::RLIM_INFINITY {
        return MAX_FD_SCAN;
    }
    libc::c_int::try_from(limit.rlim_cur)
        .unwrap_or(MAX_FD_SCAN)
        .clamp(3, MAX_FD_SCAN)
}

/// Marks every open file descriptor `>= 3` close-on-exec in the forked child
/// before `exec`, preserving `std`'s internal exec-error pipe until `exec`
/// succeeds.
#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "syscall(SYS_close_range) and fcntl(F_GETFD/F_SETFD) are async-signal-safe C calls needed to mark inherited FDs close-on-exec before exec (STYLE.md, `unsafe`)"
)]
fn mark_fds_cloexec(max_fd: libc::c_int) {
    #[cfg(target_os = "linux")]
    {
        // Linux `CLOSE_RANGE_CLOEXEC` (`1 << 2`, since Linux 5.11): defined
        // explicitly so both glibc and musl builds compile cleanly.
        const FIRST_FD: libc::c_uint = 3;
        const CLOSE_RANGE_CLOEXEC: libc::c_uint = 4;
        // SAFETY: `SYS_close_range` takes integer descriptor bounds and a flag,
        // reads no memory, and is async-signal-safe.
        let result = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                FIRST_FD,
                libc::c_uint::MAX,
                CLOSE_RANGE_CLOEXEC,
            )
        };
        if result == 0 {
            return;
        }
    }
    for fd in 3..max_fd {
        // SAFETY: `fcntl(fd, F_GETFD)` is async-signal-safe and returns `-1`
        // (`EBADF`) for closed descriptors.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags >= 0 && (flags & libc::FD_CLOEXEC) == 0 {
            // SAFETY: `fcntl(fd, F_SETFD, ...)` is async-signal-safe and only
            // sets `FD_CLOEXEC` on an already-open descriptor.
            let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
        }
    }
}

/// Starts the Daemon's process outside this process's group, so a signal
/// to this command's terminal never reaches it, and marks every inherited
/// file descriptor beyond stdio close-on-exec so a long-lived Daemon never
/// pins a caller's lock or pipe descriptor open.
#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "CommandExt::pre_exec runs async-signal-safe close-on-exec setup between fork and exec (STYLE.md, `unsafe`)"
)]
fn detach(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt as _;
    command.process_group(0);
    let max_fd = open_fd_limit();
    // SAFETY: the closure runs between `fork` and `exec` in the child process
    // and calls only async-signal-safe `close_range` / `fcntl` syscalls with
    // no heap allocation, locks, or Rust I/O.
    unsafe {
        command.pre_exec(move || {
            mark_fds_cloexec(max_fd);
            Ok(())
        });
    }
}

#[cfg(windows)]
fn detach(command: &mut std::process::Command) {
    use std::os::windows::process::CommandExt as _;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
}

#[cfg(not(any(unix, windows)))]
fn detach(_command: &mut std::process::Command) {}

/// Keeps this process's own standard handles from the Daemon. Windows
/// gives a started process every inheritable handle of its starter, not
/// only the standard handles it is given, and this process's own were
/// inheritable from its start; a Daemon holding them kept its caller's
/// pipes open, so a caller reading `daemon start`'s output to its end
/// waited until the Daemon ended. A child this process starts later with
/// an inherited standard handle still gets it: the standard library hands
/// it an inheritable copy. A handle this process has not is left as it
/// is, and one the call refuses is logged and left as it is.
#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "GetStdHandle and SetHandleInformation are Windows C calls (STYLE.md, `unsafe`)"
)]
fn keep_own_standard_handles() {
    use windows_sys::Win32::Foundation::{
        HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: GetStdHandle only reads the process's standard handle.
        let handle = unsafe { GetStdHandle(which) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            continue;
        }
        // SAFETY: the standard handles live as long as the process, and the
        // call only clears a handle's inheritance flag.
        let cleared = unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
        if cleared == 0 {
            let error = std::io::Error::last_os_error();
            tracing::debug!(%error, "a standard handle stays inheritable by the Daemon");
        }
    }
}

/// On Unix, a started process's standard descriptors are those it is given,
/// the standard library opens its own descriptors close-on-exec, and
/// [`detach`] marks any descriptor inherited beyond stdio close-on-exec.
#[cfg(not(windows))]
fn keep_own_standard_handles() {}

/// The Daemon's process, started by [`launch`] from the copy of build
/// `copy`, or by the major's service under `service`: waits for the serving
/// lock, listens, or takes the socket its service manager hands over,
/// publishes its runtime file and prints it, serves until it stops, and
/// starts the pick when it hands over. A service's process that is not the
/// pick gives its place to the pick first.
pub(in crate::executable) fn launched(
    engine: &Engine,
    dependencies: Dependencies,
    machine: &Machine<'_>,
    copy: Option<&str>,
    keep_alive: bool,
    service: bool,
) -> ExitCode {
    // A Daemon starts only on machine settings it can read: a failure is
    // its log's, with their Error code's exit.
    let settings = match machine.settings() {
        Ok(settings) => settings,
        Err(failure) => return failure.report(),
    };
    if service && let Some(exit) = give_place_to_the_pick(machine) {
        return exit;
    }
    let files = machine.files();
    let identity = engine.identity();
    let _copy = copy.and_then(|build| {
        let id = ArtifactId {
            kind: ArtifactKind::ExecutableCopy,
            name: identity.product.executable_name().to_owned(),
            build: build.to_owned(),
        };
        browser_cache::hold_copy(&machine.cache(), &id)
            .ok()
            .flatten()
    });
    let serving = match files.serving_lock() {
        Ok(serving) => serving,
        Err(error) => {
            return unavailable("the Daemon's serving lock cannot be taken")(error).report();
        }
    };
    let idle_timeout: Duration = get_or_default(Some(settings), &IDLE_TIMEOUT);
    let drain_grace: Duration = get_or_default(Some(settings), &DRAIN_GRACE);
    let Stores { install, accounts } =
        match Stores::open(machine, &dependencies, Some(settings), false) {
            Ok(stores) => stores,
            Err(failure) => return failure.report(),
        };
    let (socket, _socket_folder) = match files.socket_place() {
        Ok(place) => place,
        Err(error) => return unavailable("the Daemon's socket has no folder")(error).report(),
    };
    // An installed service keeps its major's Daemon running (ADR 0024).
    let installed = files.service().ok().flatten().is_some();
    let pid = std::process::id();
    let runtime = runtime::multi_thread(runtime::Threads::of(Some(settings)));
    let ended = runtime.block_on(async {
        let (listener, endpoint, token, activated) =
            take_listener(machine, &files, &socket, service)?;
        let http_listener = super::http_listener::open(machine, settings, &files, None).await?;
        let published = DaemonRuntimeFile {
            endpoint: endpoint.clone(),
            token: DaemonToken::new(token.clone()),
            version: identity.product_version.clone(),
            pid,
        };
        files
            .publish(&published)
            .map_err(unavailable("the Daemon's runtime file cannot be written"))?;
        output::json(&published);
        tracing::info!(%endpoint, pid, "the Daemon serves");
        let live_view = live_view_at(settings).await;
        let options = DaemonOptions {
            token,
            endpoint,
            pid,
            idle_timeout,
            keep_alive: keep_alive || activated || installed,
            holds: Holds::new(),
            succession: Arc::new(OnTheMachine {
                files: files.clone(),
                pick: machine.majors_pick(),
                pid,
                keeps_socket: activated,
            }),
            drain: Drain {
                asked: None,
                grace: drain_grace,
            },
            install,
            ops: Ops::default(),
            websocket: None,
            live_view,
            accounts,
            http_listener,
        };
        Ok::<_, Failure>((
            engine.run_daemon(listener, dependencies, options).await,
            activated,
        ))
    });
    runtime.shutdown_background();
    match ended {
        Ok((ended, activated)) => finish(machine, &files, pid, serving, ended, activated),
        Err(failure) => failure.report(),
    }
}

/// The listener at `daemon.address` that a machine's Daemon opens at
/// loopback, beside its socket, for Live view channels alone while
/// `live_view.enabled` is on (the owner's decision of 2026-11-01): none,
/// with a warning, when the address is no loopback `host:port` or cannot
/// be bound, and the Daemon serves its Clients all the same.
async fn live_view_at(settings: &Resolved) -> Option<LiveViewAt> {
    if !settings.get::<bool>(&LIVE_VIEW_ENABLED) {
        return None;
    }
    let address = settings.get::<&str>(&ADDRESS);
    let Some(parsed) = address
        .parse::<SocketAddr>()
        .ok()
        .filter(|parsed| parsed.ip().is_loopback())
    else {
        tracing::warn!(
            address,
            "`daemon.address` is no loopback `host:port`: the Daemon opens no Live view listener"
        );
        return None;
    };
    match Network::Os.listen_at(parsed).await {
        Ok((listener, DaemonEndpoint::Tcp(bound))) => {
            tracing::info!(%bound, "the Daemon serves Live view channels");
            Some(LiveViewAt::Address(listener, bound))
        }
        // A listener at a `host:port` is never a socket's.
        Ok((_, DaemonEndpoint::Unix(_))) => None,
        Err(error) => {
            tracing::warn!(
                address,
                %error,
                "the Daemon cannot listen at `daemon.address`: it opens no Live view listener"
            );
            None
        }
    }
}

/// The stores a Daemon opens before it serves, which it alone writes.
pub(super) struct Stores {
    /// Its install database, if any.
    pub(super) install: Option<InstallDatabase>,
    /// Its Accounts store, if it has accounts.
    pub(super) accounts: Option<AccountsStore>,
}

impl Stores {
    /// The stores of a Daemon on the machine's `settings`, `exposed` as
    /// `daemon run` is.
    pub(super) fn open(
        machine: &Machine<'_>,
        dependencies: &Dependencies,
        settings: Option<&Resolved>,
        exposed: bool,
    ) -> Result<Self, Failure> {
        Ok(Self {
            install: install_database(machine, dependencies, settings)?,
            accounts: accounts_store(machine, settings, exposed)?,
        })
    }
}

/// The install database, which the Daemon alone writes, in the
/// per-install layout that the machine's `settings` choose (ADR 0002);
/// none in the per-run layout.
fn install_database(
    machine: &Machine<'_>,
    dependencies: &Dependencies,
    settings: Option<&Resolved>,
) -> Result<Option<InstallDatabase>, Failure> {
    if !per_install(settings) {
        return Ok(None);
    }
    InstallDatabase::of(
        machine.home,
        &machine.identity.product_version,
        &dependencies.run_state_location,
        &dependencies.run_state,
    )
    .map(Some)
    .map_err(|error| {
        Failure::Unavailable(format!(
            "the per-install layout's run state cannot be opened: {error}"
        ))
    })
}

/// The Accounts store of a Daemon that has accounts by `settings`, which
/// it opens once as it starts; none for one whose person is the OS user
/// (ADR 0149). An `exposed` Daemon, as `daemon run`, has them unless
/// `accounts.enabled` is off; a machine's Daemon only when it is on.
fn accounts_store(
    machine: &Machine<'_>,
    settings: Option<&Resolved>,
    exposed: bool,
) -> Result<Option<AccountsStore>, Failure> {
    if !accounts::enabled(settings, exposed) {
        return Ok(None);
    }
    AccountsStore::of(machine.home, &machine.identity.product_version)
        .map(Some)
        .map_err(|error| {
            Failure::Unavailable(format!("the Accounts store cannot be opened: {error}"))
        })
}

/// The Daemon's listener, endpoint and token: the socket the service
/// manager handed over, with the persistent token, when `service` and one
/// did (`true`), otherwise a socket of its own at `socket`, with a token
/// of this launch.
fn take_listener(
    machine: &Machine<'_>,
    files: &DaemonFiles,
    socket: &Path,
    service: bool,
) -> Result<(DaemonListener, DaemonEndpoint, String, bool), Failure> {
    let handed = if service {
        Network::Os
            .activated(machine.environment)
            .map_err(unavailable("the service manager's socket cannot be taken"))?
    } else {
        None
    };
    if let Some((listener, endpoint)) = handed {
        let token = files
            .persistent_token()
            .map_err(unavailable("the Daemon's persistent token cannot be read"))?;
        return Ok((listener, endpoint, token, true));
    }
    let (listener, endpoint) = Network::Os
        .listen(socket)
        .map_err(unavailable("the Daemon cannot listen"))?;
    let token = new_token().map_err(|error| {
        Failure::Unavailable(format!("the OS generator gave no token: {error}"))
    })?;
    Ok((listener, endpoint, token, false))
}

/// What a Daemon does once it stopped: unpublishes itself, releases its
/// serving lock, and starts the pick when it handed over.
fn finish(
    machine: &Machine<'_>,
    files: &DaemonFiles,
    pid: u32,
    serving: FileLock,
    ended: DaemonEnd,
    activated: bool,
) -> ExitCode {
    // The socket a service manager handed over stays its own.
    let unpublished = if activated {
        files.unpublish_activated(pid)
    } else {
        files.unpublish(pid)
    };
    if let Err(error) = unpublished {
        tracing::warn!(%error, "the Daemon's runtime file cannot be removed");
    }
    drop(serving);
    match ended {
        // The next connection to the service's socket starts the pick.
        DaemonEnd::HandedOver(start_lock) if activated => {
            drop(start_lock);
            ExitCode::SUCCESS
        }
        DaemonEnd::HandedOver(start_lock) => {
            let started = machine.start_pick(false);
            drop(start_lock);
            match started {
                Ok(_) => ExitCode::SUCCESS,
                Err(failure) => failure.report(),
            }
        }
        DaemonEnd::ListenerFailed | DaemonEnd::Panicked => ExitCode::FAILURE,
        DaemonEnd::Idle | DaemonEnd::Stopped | DaemonEnd::Drained => ExitCode::SUCCESS,
    }
}

/// The pick and the handover on this machine (ADR 0098).
struct OnTheMachine {
    /// The runtime files of the Daemon `pid`.
    files: DaemonFiles,
    /// The pick, as the Daemon's executable reads it.
    pick: MajorsPick,
    pid: u32,
    /// Whether its socket is the service manager's, which stays.
    keeps_socket: bool,
}

impl Succession for OnTheMachine {
    fn is_pick(&self) -> bool {
        self.pick.is_this_executable()
    }

    fn begin_handover(&self) -> Box<dyn Send> {
        let lock: Option<FileLock> = match self.files.start_lock() {
            Ok(lock) => Some(lock),
            Err(error) => {
                tracing::warn!(%error, "the Daemon hands over without the start lock");
                None
            }
        };
        let unpublished = if self.keeps_socket {
            self.files.unpublish_activated(self.pid)
        } else {
            self.files.unpublish(self.pid)
        };
        if let Err(error) = unpublished {
            tracing::warn!(%error, "the Daemon's runtime file cannot be removed");
        }
        tracing::info!("the Daemon hands over to its major's pick");
        Box::new(lock)
    }
}

/// A service's `daemon launched` that is not its major's pick: on macOS
/// and Linux it runs the pick's versioned copy in its place, the same
/// process, so the socket its service manager handed over and the process
/// it watches become the pick's. A logon task, which hands over no socket,
/// starts the pick unless a Daemon runs. `None` when this executable is
/// the pick, or the logon task has nothing to do but serve.
#[cfg(unix)]
fn give_place_to_the_pick(machine: &Machine<'_>) -> Option<ExitCode> {
    use std::os::unix::process::CommandExt as _;
    let picked = machine.other_pick()?;
    let (executable, build) = match machine.copy_of(&picked) {
        Ok(copy) => copy,
        Err(failure) => return Some(failure.report()),
    };
    tracing::info!(
        product = picked.product.as_str(),
        version = %picked.product_version,
        "the service starts its major's pick in its place"
    );
    let mut command = std::process::Command::new(&executable);
    command
        .args(LaunchedCommand::of_service(&build, Vec::new()).arguments())
        .env_clear()
        .envs(machine.environment)
        .current_dir(machine.home.root());
    give_huge_pages_as_started(&mut command);
    let error = command.exec();
    Some(unavailable("the pick's versioned copy cannot start")(error).report())
}

#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "on Unix the pick serves in place, here the logon task always ends: one signature serves both"
)]
fn give_place_to_the_pick(machine: &Machine<'_>) -> Option<ExitCode> {
    let files = machine.files();
    let start = match files.start_lock() {
        Ok(start) => start,
        Err(error) => {
            return Some(unavailable("the Daemon's start lock cannot be taken")(error).report());
        }
    };
    let exit = match machine.running() {
        Ok(Some(_)) => ExitCode::SUCCESS,
        Ok(None) => match machine.start_pick(true) {
            Ok(_) => ExitCode::SUCCESS,
            Err(failure) => failure.report(),
        },
        Err(failure) => failure.report(),
    };
    drop(start);
    Some(exit)
}
