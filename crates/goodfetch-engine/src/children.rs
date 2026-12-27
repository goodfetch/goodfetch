//! The child processes an engine starts, such as its browsers (ADR 0024):
//! each in a process group of its own on macOS and Linux, with `SIGKILL`
//! as its parent-death signal, the huge-page state the engine itself was
//! started with, and a cleared `coredump_filter` on Linux (while
//! [`give_huge_pages_as_started`] gives only the huge-page state to a
//! Daemon its executable starts), and in a kill-on-close Job Object
//! whose only handle the engine holds on Windows, where a child may also
//! inherit handles, such as a browser's ends of its debugging pipe. Stopping the engine's
//! [`Children`] kills every group it started, or its Job Object; the
//! engine's own death kills them on Linux and Windows through the kernel,
//! and on macOS an Attached engine whose Client died stops first, through
//! its parent watch, and kills them on its way out. Every child the engine
//! starts goes through here: Clippy refuses `tokio::process::Command::spawn`
//! elsewhere. System calls that Miri cannot run: the tests on each real OS
//! cover them (STYLE.md, `unsafe`).
#![cfg_attr(
    any(target_os = "linux", windows),
    expect(
        unsafe_code,
        reason = "a child's parent-death signal, its huge-page flag, its coredump filter, its Job Object and the handles it inherits are only set through the OS's C calls, and the huge-page flag is read from a constructor's link section (ADR 0024)"
    )
)]

use std::io;

#[cfg(windows)]
pub(crate) use windows::Job;

/// Whether the process was started with transparent huge pages turned
/// off for it, read before the executable's allocator turns them off for
/// the engine itself (`governor.huge_pages`, ADR 0138), so that the
/// engine's children keep the host's state.
#[cfg(target_os = "linux")]
mod huge_pages {
    use std::ffi::c_ulong;

    use crate::sync::{Ordering, StaticAtomicBool};

    /// What `PR_GET_THP_DISABLE` answered before `main`.
    static OFF_AT_START: StaticAtomicBool = StaticAtomicBool::new(false);

    /// Reads the flag. The entry's section name gives it priority 100, so
    /// the loader runs it before mimalloc's constructor, of priority 101,
    /// which is what sets the flag for the engine.
    #[used]
    #[unsafe(link_section = ".init_array.00100")]
    static READ_AT_START: extern "C" fn() = {
        extern "C" fn read_at_start() {
            // SAFETY: `prctl(PR_GET_THP_DISABLE, 0, 0, 0, 0)` takes no
            // pointer and changes nothing; a kernel without the flag
            // answers -1, read as not off.
            let off = unsafe { libc::prctl(libc::PR_GET_THP_DISABLE, 0, 0, 0, 0) } == 1;
            OFF_AT_START.store(off, Ordering::Relaxed);
        }
        read_at_start
    };

    /// The value `PR_SET_THP_DISABLE` takes to give a child that state.
    pub(super) fn started_with() -> c_ulong {
        c_ulong::from(OFF_AT_START.load(Ordering::Relaxed))
    }
}

/// Gives the process `command` starts, before `exec`, the huge-page state
/// this process was started with, for a process of the engine's executable
/// that another one starts outside [`Children`], such as a Daemon: the
/// executable's allocator turned them off for the starting process
/// (`governor.huge_pages`, ADR 0138), and the started one hands its own
/// start state on to its children. Linux only; elsewhere nothing changes.
pub fn give_huge_pages_as_started(command: &mut std::process::Command) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt as _;
        let started_with = huge_pages::started_with();
        // SAFETY: the closure runs in the child between fork and exec, or
        // in this process right before an `exec` in place, and makes one
        // async-signal-safe system call, which takes no pointer.
        unsafe {
            command.pre_exec(move || {
                // A kernel without the flag refuses the call, which leaves
                // nothing to set.
                libc::prctl(libc::PR_SET_THP_DISABLE, started_with, 0, 0, 0);
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = command;
}

/// Applies the Linux post-fork, pre-exec child setup shared by
/// [`Children::spawn`] and [`Children::spawn_with_fd`]: restores the
/// host's transparent-huge-page state, best-effort clears
/// `/proc/self/coredump_filter`, and arms `PR_SET_PDEATHSIG`.
///
/// # Safety
///
/// Must only be called in a forked child between `fork` and `exec` (inside
/// `CommandExt::pre_exec`): every operation it performs (`prctl`, `open`,
/// `write`, `close`) is POSIX async-signal-safe and does not allocate.
#[cfg(target_os = "linux")]
unsafe fn configure_linux_child_pre_exec(started_with: std::ffi::c_ulong) -> io::Result<()> {
    // The engine's executable may have turned transparent huge pages off
    // for itself (`governor.huge_pages`), a flag a child inherits through
    // `exec`: the child gets the state the engine was started with
    // instead. A kernel without the flag refuses the call, which leaves
    // nothing to set.
    // SAFETY: `prctl(PR_SET_THP_DISABLE, ...)` takes no pointer and is
    // async-signal-safe.
    unsafe {
        libc::prctl(libc::PR_SET_THP_DISABLE, started_with, 0, 0, 0);
    }

    // On Linux hosts whose `core_pattern` pipes to a user-space handler
    // (such as `apport` or `systemd-coredump`), `RLIMIT_CORE=0` does not
    // prevent kernel `do_coredump()`. When a sandboxed Chromium renderer
    // crashes, Crashpad writes its `.dmp` minidump and re-raises the
    // fatal signal; if the kernel then dumps memory to the piped core
    // handler before closing the renderer's Mojo IPC descriptors,
    // `Inspector.targetCrashed` can stall past the navigation deadline.
    // Clearing `/proc/self/coredump_filter` in the child leaves the parent
    // engine untouched, keeps the Chromium sandbox and Crashpad minidumps
    // intact, and is inherited across `exec` and `clone`. Ignore errors so
    // minimal containers without writable `/proc` never fail `spawn`.
    // SAFETY: `c"/proc/self/coredump_filter"` is a static NUL-terminated C
    // string, `b"0"` is a valid 1-byte buffer, and `open`/`write`/`close`
    // are POSIX async-signal-safe syscalls.
    unsafe {
        let fd = libc::open(
            c"/proc/self/coredump_filter".as_ptr(),
            libc::O_WRONLY | libc::O_CLOEXEC,
        );
        if fd >= 0 {
            let _ = libc::write(fd, b"0".as_ptr().cast(), 1);
            let _ = libc::close(fd);
        }
    }

    // SAFETY: `prctl(PR_SET_PDEATHSIG, SIGKILL)` takes no pointer and is
    // async-signal-safe.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The children an engine started; dropping it kills each still alive.
#[derive(Debug)]
pub struct Children {
    #[cfg(unix)]
    groups: Vec<i32>,
    #[cfg(windows)]
    job: windows::Job,
}

impl Children {
    /// None yet; on Windows, the Job Object that will hold them.
    ///
    /// # Errors
    ///
    /// When Windows refuses the Job Object.
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            groups: Vec::new(),
            #[cfg(windows)]
            job: windows::Job::new()?,
        })
    }

    /// Starts `command` as one of them.
    ///
    /// On Linux, call it from a thread that lives as long as the engine,
    /// such as an async task's: the kernel sends the parent-death signal
    /// when the thread that started the child ends.
    ///
    /// # Errors
    ///
    /// When the OS refuses to start it, or to put it in its Job Object.
    pub fn spawn(
        &mut self,
        mut command: tokio::process::Command,
    ) -> io::Result<tokio::process::Child> {
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(target_os = "linux")]
        {
            let started_with = huge_pages::started_with();
            // SAFETY: the closure runs in the child between fork and exec,
            // and `configure_linux_child_pre_exec` only makes
            // async-signal-safe system calls.
            unsafe {
                command.pre_exec(move || configure_linux_child_pre_exec(started_with));
            }
        }
        #[cfg(unix)]
        #[expect(
            clippy::disallowed_methods,
            reason = "Children::spawn is the canonical child-process spawner (ADR 0024)"
        )]
        let child = command.kill_on_drop(true).spawn()?;
        #[cfg(windows)]
        let child = self.start_in_job(&mut command, Vec::new())?;
        #[cfg(unix)]
        if let Some(id) = child.id().and_then(|id| i32::try_from(id).ok()) {
            self.groups.push(id);
        }
        Ok(child)
    }

    /// Starts `command` on Linux as [`Self::spawn`] does, duplicating `fd`
    /// onto `target_fd` (without `O_CLOEXEC`) in the child before `exec` so
    /// the child inherits that one extra descriptor (such as `plugin-shim`'s
    /// `proxy_tcp` relay control socket, ADR 0033).
    ///
    /// # Errors
    ///
    /// When the OS refuses to start the child or duplicate `fd`.
    #[cfg(target_os = "linux")]
    pub fn spawn_with_fd(
        &mut self,
        mut command: tokio::process::Command,
        fd: std::os::unix::io::OwnedFd,
        target_fd: libc::c_int,
    ) -> io::Result<tokio::process::Child> {
        use std::os::fd::AsRawFd as _;
        let raw_fd = fd.as_raw_fd();
        command.process_group(0);
        let started_with = huge_pages::started_with();
        // SAFETY: the closure runs in the child between fork and exec, and
        // makes only async-signal-safe system calls (`prctl`, `open`,
        // `write`, `close`, `dup2`/`fcntl`).
        unsafe {
            command.pre_exec(move || {
                configure_linux_child_pre_exec(started_with)?;
                if raw_fd == target_fd {
                    if libc::fcntl(target_fd, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                } else if libc::dup2(raw_fd, target_fd) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "Children::spawn_with_fd is a canonical child-process spawner (ADR 0024)"
        )]
        let child = command.kill_on_drop(true).spawn()?;
        drop(fd);
        if let Some(id) = child.id().and_then(|id| i32::try_from(id).ok()) {
            self.groups.push(id);
        }
        Ok(child)
    }

    /// Starts `command` as one of them, as [`Self::spawn`] does, the child
    /// inheriting `handles`, which close here once it started, such as a
    /// browser's ends of its debugging pipe. No other child the engine
    /// starts through here meanwhile inherits them: each start waits for
    /// the one before. A process the engine starts elsewhere still could,
    /// as Windows hands every inheritable handle to every child started to
    /// inherit some.
    ///
    /// # Errors
    ///
    /// When a handle cannot be made inheritable, or as [`Self::spawn`].
    #[cfg(windows)]
    pub fn spawn_inheriting(
        &mut self,
        mut command: tokio::process::Command,
        handles: Vec<std::os::windows::io::OwnedHandle>,
    ) -> io::Result<tokio::process::Child> {
        self.start_in_job(&mut command, handles)
    }

    /// Starts `command` in the Job Object, the child inheriting `handles`.
    #[cfg(windows)]
    fn start_in_job(
        &mut self,
        command: &mut tokio::process::Command,
        handles: Vec<std::os::windows::io::OwnedHandle>,
    ) -> io::Result<tokio::process::Child> {
        let child = windows::start(command.kill_on_drop(true), handles)?;
        self.job.assign(&child)?;
        Ok(child)
    }

    /// Kills every child it started, with every process in their groups or
    /// its Job Object.
    pub fn kill_all(&mut self) {
        #[cfg(unix)]
        for group in self.groups.drain(..) {
            // SAFETY: `killpg` takes a group ID and a signal, no pointer; a
            // group already gone answers `ESRCH`, which leaves nothing to do.
            #[expect(unsafe_code, reason = "killpg is a C call (ADR 0024)")]
            unsafe {
                libc::killpg(group, libc::SIGKILL);
            }
        }
        #[cfg(windows)]
        self.job.terminate();
    }
}

impl Drop for Children {
    fn drop(&mut self) {
        self.kill_all();
    }
}

#[cfg(windows)]
mod windows {
    use std::io;

    use std::os::windows::io::{AsRawHandle as _, OwnedHandle};

    use crate::sync::StaticMutex;

    use windows_sys::Win32::Foundation::{
        CloseHandle, FALSE, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    /// Held for each start, so the handles one child inherits are
    /// inheritable while it starts only.
    static STARTING: StaticMutex<()> = StaticMutex::new(());

    /// Starts `command`, the child inheriting `handles`, which close once it
    /// started or failed to.
    pub(super) fn start(
        command: &mut tokio::process::Command,
        handles: Vec<OwnedHandle>,
    ) -> io::Result<tokio::process::Child> {
        let _starting = STARTING.lock();
        for handle in &handles {
            // SAFETY: the handle is live while borrowed, and the call only
            // sets its inheritance flag.
            let set = unsafe {
                SetHandleInformation(
                    handle.as_raw_handle(),
                    HANDLE_FLAG_INHERIT,
                    HANDLE_FLAG_INHERIT,
                )
            };
            if set == FALSE {
                return Err(io::Error::last_os_error());
            }
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "Children::start_in_job is the canonical Windows child-process spawner (ADR 0024)"
        )]
        let child = command.spawn();
        drop(handles);
        child
    }

    /// A kill-on-close Job Object, whose handle this value holds and closes
    /// on drop: the engine's children's, of which it is the only handle,
    /// and the one an Attached engine joins, whose handle the parent watch
    /// duplicates into its parent before dropping this one, so the
    /// parent's is the last (`attached::parent`).
    #[derive(Debug)]
    pub(crate) struct Job(HANDLE);

    // SAFETY: a Job Object's handle may be used from any thread.
    unsafe impl Send for Job {}
    // SAFETY: as above; each call on it is a single system call.
    unsafe impl Sync for Job {}

    impl Job {
        pub(crate) fn new() -> io::Result<Self> {
            // SAFETY: no security attributes and no name: an anonymous job.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self(handle);
            // SAFETY: a zeroed limit information is valid; only its flags
            // are set below.
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: the handle is live, and the pointer and size describe
            // the local above.
            let set = unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                        .expect("invariant: the structure is small"),
                )
            };
            if set == FALSE {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }

        /// Its handle, live while this value lives, which closes it once
        /// dropped: a caller that hands the job on duplicates it first.
        pub(crate) const fn handle(&self) -> HANDLE {
            self.0
        }

        pub(super) fn assign(&self, child: &tokio::process::Child) -> io::Result<()> {
            let Some(process) = child.raw_handle() else {
                return Ok(());
            };
            // SAFETY: both handles are live: the child's until it is waited
            // for, and the job's while this value lives.
            if unsafe { AssignProcessToJobObject(self.0, process) } == FALSE {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub(super) fn terminate(&self) {
            // SAFETY: the handle is live; a job whose processes all ended
            // terminates nothing.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle was opened by `new` and is closed once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}
