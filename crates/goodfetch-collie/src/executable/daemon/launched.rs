//! The Daemon's process (ADRs 0024, 0031 and 0098): started by a Client
//! or `daemon start` from the pick's versioned copy, detached from the
//! starter's process group, or by the major's service, which gives its
//! place to the pick when it is not the pick and hands the socket its
//! service manager listens on to the Daemon. It waits for the serving
//! lock, listens or takes that socket, publishes its runtime file and
//! prints it, serves until it stops, and starts the pick when it hands
//! over, except under a service, whose next connection starts the pick.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead as _, BufReader};
use std::net::SocketAddr;
use std::path::Path;
use std::process::ExitCode;
#[cfg(not(windows))]
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::accounts::{self, AccountsStore};
use goodfetch_engine::browser_cache;
#[cfg(not(windows))]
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
#[expect(
    clippy::disallowed_methods,
    reason = "creates Goodfetch home synchronously on the CLI thread before launching the Daemon (ADR 0060)"
)]
pub(super) fn launch(
    executable: &Path,
    build: &str,
    keep_alive: bool,
    environment: &BTreeMap<OsString, OsString>,
    home: &Home,
) -> Result<DaemonRuntimeFile, Failure> {
    std::fs::create_dir_all(home.root()).map_err(unavailable("Goodfetch home cannot be made"))?;
    let arguments = LaunchedCommand::started(build, keep_alive).arguments();
    let mut ready = String::new();
    let read = launch_reading_ready(executable, &arguments, environment, home.root(), &mut ready)?;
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

/// Spawns the detached Daemon process and reads its readiness line from its
/// piped stdout without leaking any other inherited descriptor or handle.
#[cfg(not(windows))]
#[expect(
    clippy::disallowed_methods,
    reason = "spawns the detached Daemon process synchronously on the CLI thread outside any async worker (ADR 0060)"
)]
fn launch_reading_ready(
    executable: &Path,
    arguments: &[String],
    environment: &BTreeMap<OsString, OsString>,
    working_dir: &Path,
    ready: &mut String,
) -> Result<std::io::Result<usize>, Failure> {
    let mut command = std::process::Command::new(executable);
    command
        .args(arguments)
        .env_clear()
        .envs(environment)
        .current_dir(working_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    detach(&mut command);
    give_huge_pages_as_started(&mut command);
    let mut child = command
        .spawn()
        .map_err(unavailable("the Daemon's process cannot start"))?;
    let stdout = child
        .stdout
        .take()
        .expect("invariant: the Daemon's stdout is piped");
    let read = BufReader::new(stdout).read_line(ready);
    // The Daemon outlives this process: it is never waited for here.
    drop(child);
    Ok(read)
}

#[cfg(windows)]
fn launch_reading_ready(
    executable: &Path,
    arguments: &[String],
    environment: &BTreeMap<OsString, OsString>,
    working_dir: &Path,
    ready: &mut String,
) -> Result<std::io::Result<usize>, Failure> {
    let stdout = windows_spawn::spawn_detached(executable, arguments, environment, working_dir)
        .map_err(unavailable("the Daemon's process cannot start"))?;
    Ok(BufReader::new(stdout).read_line(ready))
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
    reason = "fcntl(F_GETFD/F_SETFD) is an async-signal-safe C call needed to mark inherited FDs close-on-exec before exec on non-Linux Unix and older kernels (STYLE.md, `unsafe`)"
)]
fn mark_fds_cloexec(max_fd: libc::c_int) {
    #[cfg(target_os = "linux")]
    if goodfetch_confinement::linux::close_beyond_stdio().is_ok() {
        return;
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

#[cfg(not(any(unix, windows)))]
fn detach(_command: &mut std::process::Command) {}

/// Detached Daemon spawn on Windows using `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`
/// so the background Daemon inherits strictly `NUL` for stdin/stderr and its
/// own readiness pipe for stdout—never any inheritable handle (such as a test
/// runner's or caller's stdout/stderr pipes) that this starter process itself
/// inherited.
#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "Windows only restricts handle inheritance to an explicit allowlist via CreateProcessW and PROC_THREAD_ATTRIBUTE_HANDLE_LIST (STYLE.md, `unsafe`)"
)]
mod windows_spawn {
    use std::collections::BTreeMap;
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io;
    use std::marker::PhantomData;
    use std::mem::{size_of, size_of_val};
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use std::path::Path;
    use std::ptr;

    use windows_sys::Win32::Foundation::{
        CloseHandle, FALSE, GENERIC_READ, GENERIC_WRITE, HANDLE, HANDLE_FLAG_INHERIT,
        INVALID_HANDLE_VALUE, SetHandleInformation, TRUE,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
        STARTUPINFOEXW, STARTUPINFOW, UpdateProcThreadAttribute,
    };

    struct HandleListAttr<'a> {
        buf: Vec<u64>,
        _handles: PhantomData<&'a [HANDLE]>,
    }

    impl<'a> HandleListAttr<'a> {
        fn new(handles: &'a [HANDLE]) -> io::Result<Self> {
            if handles.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "handle allowlist must not be empty",
                ));
            }
            let mut byte_len = 0_usize;
            // SAFETY: queries required byte length for 1 attribute into `byte_len`.
            unsafe {
                InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &raw mut byte_len);
            }
            if byte_len == 0 {
                return Err(io::Error::last_os_error());
            }
            let words = byte_len.div_ceil(size_of::<u64>());
            let mut buf = vec![0_u64; words];
            let list: LPPROC_THREAD_ATTRIBUTE_LIST = buf.as_mut_ptr().cast();
            // SAFETY: `buf` is 8-byte aligned, holds at least `byte_len`
            // writable bytes, and is never reallocated while `Self` lives.
            if unsafe { InitializeProcThreadAttributeList(list, 1, 0, &raw mut byte_len) } == FALSE
            {
                return Err(io::Error::last_os_error());
            }
            let mut attr = Self {
                buf,
                _handles: PhantomData,
            };
            // SAFETY: `attr` is initialized by `InitializeProcThreadAttributeList`,
            // `handles` is non-empty, and `'a` ties `attr`'s lifetime to `handles`
            // so the slice stays borrowed until `DeleteProcThreadAttributeList`
            // runs in `Drop`.
            if unsafe {
                UpdateProcThreadAttribute(
                    attr.as_mut_ptr(),
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    handles.as_ptr().cast(),
                    size_of_val(handles),
                    ptr::null_mut(),
                    ptr::null(),
                )
            } == FALSE
            {
                return Err(io::Error::last_os_error());
            }
            Ok(attr)
        }

        fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
            self.buf.as_mut_ptr().cast()
        }
    }

    impl Drop for HandleListAttr<'_> {
        fn drop(&mut self) {
            // SAFETY: paired with `InitializeProcThreadAttributeList`; `self.buf`
            // stays allocated until after `Drop::drop` returns.
            unsafe {
                DeleteProcThreadAttributeList(self.as_mut_ptr());
            }
        }
    }

    fn inheritable_sa() -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>())
                .expect("invariant: SECURITY_ATTRIBUTES size fits in u32"),
            lpSecurityDescriptor: ptr::null_mut(),
            bInheritHandle: TRUE,
        }
    }

    fn open_inheritable_nul() -> io::Result<OwnedHandle> {
        let sa = inheritable_sa();
        let name: [u16; 4] = [u16::from(b'N'), u16::from(b'U'), u16::from(b'L'), 0];
        // SAFETY: `name` is NUL-terminated UTF-16 and `sa` is valid.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                &raw const sa,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `CreateFileW` returned a fresh owned handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle.cast()) })
    }

    fn create_stdout_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
        let sa = inheritable_sa();
        let mut read_raw: HANDLE = ptr::null_mut();
        let mut write_raw: HANDLE = ptr::null_mut();
        // SAFETY: output pointers and `sa` are valid.
        if unsafe { CreatePipe(&raw mut read_raw, &raw mut write_raw, &raw const sa, 0) } == FALSE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `CreatePipe` returned a fresh owned read handle.
        let read = unsafe { OwnedHandle::from_raw_handle(read_raw.cast()) };
        // SAFETY: `CreatePipe` returned a fresh owned write handle.
        let write = unsafe { OwnedHandle::from_raw_handle(write_raw.cast()) };
        // Keep the parent's read end non-inheritable.
        // SAFETY: `read` is a valid open pipe handle.
        if unsafe { SetHandleInformation(read.as_raw_handle().cast(), HANDLE_FLAG_INHERIT, 0) }
            == FALSE
        {
            return Err(io::Error::last_os_error());
        }
        Ok((read, write))
    }

    fn check_no_nul(os: &OsStr, label: &str) -> io::Result<()> {
        if os.encode_wide().any(|unit| unit == 0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Windows {label} contains an interior NUL"),
            ));
        }
        Ok(())
    }

    fn wide_nul(os: &OsStr) -> io::Result<Vec<u16>> {
        check_no_nul(os, "path")?;
        Ok(os.encode_wide().chain(std::iter::once(0)).collect())
    }

    /// Appends `arg` to a UTF-16 Windows command line using Microsoft C runtime
    /// `CommandLineToArgvW` quoting rules without losing unpaired surrogates.
    fn push_wide_arg(out: &mut Vec<u16>, arg: &OsStr) -> io::Result<()> {
        let quote = u16::from(b'"');
        let backslash = u16::from(b'\\');
        let space = u16::from(b' ');
        let tab = u16::from(b'\t');
        let units: Vec<u16> = arg.encode_wide().collect();
        if units.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows command-line argument contains an interior NUL",
            ));
        }
        if !units.is_empty() && !units.iter().any(|&u| u == space || u == tab || u == quote) {
            out.extend_from_slice(&units);
            return Ok(());
        }
        out.push(quote);
        let mut backslashes = 0_usize;
        for u in units {
            if u == backslash {
                backslashes += 1;
            } else if u == quote {
                out.resize(out.len() + backslashes * 2 + 1, backslash);
                out.push(quote);
                backslashes = 0;
            } else {
                out.resize(out.len() + backslashes, backslash);
                backslashes = 0;
                out.push(u);
            }
        }
        out.resize(out.len() + backslashes * 2, backslash);
        out.push(quote);
        Ok(())
    }

    fn build_command_line(program: &Path, args: &[String]) -> io::Result<Vec<u16>> {
        let mut cmd = Vec::new();
        push_wide_arg(&mut cmd, program.as_os_str())?;
        for arg in args {
            cmd.push(u16::from(b' '));
            push_wide_arg(&mut cmd, OsStr::new(arg))?;
        }
        cmd.push(0);
        Ok(cmd)
    }

    /// Uppercase UTF-16 key for case-insensitive Windows environment
    /// deduplication and sorting, preserving unpaired surrogates.
    fn fold_env_key(key: &OsStr) -> Vec<u16> {
        let mut folded = Vec::new();
        let mut utf16 = [0_u16; 2];
        for item in char::decode_utf16(key.encode_wide()) {
            match item {
                Ok(ch) => {
                    for upper in ch.to_uppercase() {
                        folded.extend_from_slice(upper.encode_utf16(&mut utf16));
                    }
                }
                Err(unpaired) => folded.push(unpaired.unpaired_surrogate()),
            }
        }
        folded
    }

    fn build_env_block(environment: &BTreeMap<OsString, OsString>) -> io::Result<Vec<u16>> {
        let mut deduped: BTreeMap<Vec<u16>, (&OsStr, &OsStr)> = BTreeMap::new();
        for (k, v) in environment {
            check_no_nul(k.as_os_str(), "environment key")?;
            check_no_nul(v.as_os_str(), "environment value")?;
            deduped.insert(fold_env_key(k.as_os_str()), (k.as_os_str(), v.as_os_str()));
        }
        let mut block = Vec::new();
        for (k, v) in deduped.into_values() {
            block.extend(k.encode_wide());
            block.push(u16::from(b'='));
            block.extend(v.encode_wide());
            block.push(0);
        }
        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        Ok(block)
    }

    pub(super) fn spawn_detached(
        executable: &Path,
        arguments: &[String],
        environment: &BTreeMap<OsString, OsString>,
        working_dir: &Path,
    ) -> io::Result<File> {
        // Single-spawner assumption: from `open_inheritable_nul` until
        // `drop(write_pipe)` below, `nul` and the pipe's write end are
        // inheritable process-wide. `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`
        // requires every handle it lists to be inheritable, and it only
        // limits this `CreateProcessW` call. Another thread that spawned a
        // child with `bInheritHandles = TRUE` and no handle list (such as
        // `std::process::Command::spawn`) in that window would inherit the
        // write end and delay EOF on `read_pipe` until that child exits.
        // `launch` runs only from `Machine::start_pick`, on the executable's
        // synchronous Client path, where nothing else spawns meanwhile.
        let nul = open_inheritable_nul()?;
        let (read_pipe, write_pipe) = create_stdout_pipe()?;

        let nul_raw: HANDLE = nul.as_raw_handle().cast();
        let write_raw: HANDLE = write_pipe.as_raw_handle().cast();
        let handle_list = [nul_raw, write_raw];
        let mut attr = HandleListAttr::new(&handle_list)?;

        let startup = STARTUPINFOEXW {
            StartupInfo: STARTUPINFOW {
                cb: u32::try_from(size_of::<STARTUPINFOEXW>())
                    .expect("invariant: STARTUPINFOEXW size fits in u32"),
                dwFlags: STARTF_USESTDHANDLES,
                hStdInput: nul_raw,
                hStdOutput: write_raw,
                hStdError: nul_raw,
                ..STARTUPINFOW::default()
            },
            lpAttributeList: attr.as_mut_ptr(),
        };

        let app_wide = wide_nul(executable.as_os_str())?;
        let mut cmd_wide = build_command_line(executable, arguments)?;
        let dir_wide = wide_nul(working_dir.as_os_str())?;
        let env_block = build_env_block(environment)?;

        let mut proc_info = PROCESS_INFORMATION::default();
        // `DETACHED_PROCESS` detaches the Daemon from any caller console
        // (including a ConPTY); `CREATE_NO_WINDOW` is ignored beside it per
        // Win32 `CreateProcessW` rules.
        let flags = DETACHED_PROCESS
            | CREATE_NEW_PROCESS_GROUP
            | CREATE_UNICODE_ENVIRONMENT
            | EXTENDED_STARTUPINFO_PRESENT;

        // SAFETY: all wide buffers, `handle_list`, `attr`, and `startup` live
        // through `CreateProcessW`; passing `(&raw const startup).cast()` keeps
        // provenance over the full `STARTUPINFOEXW` (including `lpAttributeList`)
        // as required by `EXTENDED_STARTUPINFO_PRESENT`.
        let created = unsafe {
            CreateProcessW(
                app_wide.as_ptr(),
                cmd_wide.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                TRUE,
                flags,
                env_block.as_ptr().cast(),
                dir_wide.as_ptr(),
                (&raw const startup).cast(),
                &raw mut proc_info,
            )
        };
        if created == FALSE {
            return Err(io::Error::last_os_error());
        }

        // The Daemon outlives this starter process: close both OS handles at once.
        // SAFETY: `CreateProcessW` succeeded and returned valid thread/process handles.
        unsafe {
            let _ = CloseHandle(proc_info.hThread);
            let _ = CloseHandle(proc_info.hProcess);
        }
        // Drop `attr`, `nul`, and `write_pipe` before returning `read_pipe` so
        // EOF on `read_pipe` signals Daemon exit without waiting on the parent.
        drop(attr);
        drop(nul);
        drop(write_pipe);
        Ok(File::from(read_pipe))
    }
}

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
        let live_view = live_view_at(settings).await;
        let options = DaemonOptions {
            token,
            endpoint: endpoint.clone(),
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
        let ended = engine
            .run_daemon_announcing(listener, dependencies, options, || {
                files
                    .publish(&published)
                    .map_err(unavailable("the Daemon's runtime file cannot be written"))?;
                output::json(&published);
                tracing::info!(%endpoint, pid, "the Daemon serves");
                Ok(())
            })
            .await?;
        Ok::<_, Failure>((ended, activated))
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
    let service_socket = if service {
        files
            .service()
            .ok()
            .flatten()
            .and_then(|installed| installed.socket)
    } else {
        None
    };
    let handed = if service {
        Network::Os
            .activated(machine.environment, service_socket.as_deref())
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
#[expect(
    clippy::disallowed_methods,
    reason = "execs the major's pick in place synchronously before any async runtime starts (ADR 0060)"
)]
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

/// The Windows logon task's body under the start lock: starts the pick only
/// while the service is still recorded and no Daemon is already running, so a
/// task racing with `daemon uninstall` never resurrects a Daemon after
/// `service.json` is removed.
#[cfg(any(not(unix), test))]
pub(super) fn start_pick_for_logon_task(machine: &Machine<'_>) -> ExitCode {
    let files = machine.files();
    let start = match files.start_lock() {
        Ok(start) => start,
        Err(error) => {
            return unavailable("the Daemon's start lock cannot be taken")(error).report();
        }
    };
    let exit = match super::read_with_transient_retry(|| files.service())
        .map_err(unavailable("the installed service's record cannot be read"))
    {
        Ok(None) => ExitCode::SUCCESS,
        Ok(Some(_)) => match machine.running() {
            Ok(Some(_)) => ExitCode::SUCCESS,
            Ok(None) => match machine.start_pick(true) {
                Ok(_) => ExitCode::SUCCESS,
                Err(failure) => failure.report(),
            },
            Err(failure) => failure.report(),
        },
        Err(failure) => failure.report(),
    };
    drop(start);
    exit
}

#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "on Unix the pick serves in place, here the logon task always ends: one signature serves both"
)]
fn give_place_to_the_pick(machine: &Machine<'_>) -> Option<ExitCode> {
    Some(start_pick_for_logon_task(machine))
}
