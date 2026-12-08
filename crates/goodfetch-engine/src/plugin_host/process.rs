//! A process Plugin's instance as the OS runs it (ADR 0033). The engine,
//! which runs many threads, never confines itself: it starts the launcher,
//! the Product executable's hidden `plugin-shim` mode, through
//! [`Children`], in a process group of its own, with the [`Launch`] as its
//! one variable and nothing inherited. The launcher confines its one
//! thread and becomes the Plugin, whose stdin and stdout are the plugin
//! protocol's pipes. Stopping the instance kills its group, waits for it
//! and deletes its private temporary folder.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};

use goodfetch_confinement::launch::{
    BLOCKED_BY_SMART_APP_CONTROL_STATUS, LAUNCH_VARIABLE, Launch, SHIM_COMMAND,
    UNAVAILABLE_STATUSES, limit_exceeded_of_status,
};
use goodfetch_protocol::plugin::PluginResourceLimit;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

use crate::children::Children;
use crate::tasks::{BlockingThreads, TaskOwner};

/// A started instance's process, killed when dropped.
#[derive(Debug)]
pub struct PluginProcess {
    child: Child,
    group: Children,
    folder: PathBuf,
    program: PathBuf,
    #[cfg(target_os = "linux")]
    cgroup: Option<goodfetch_confinement::linux::cgroup::InstanceCgroup>,
}

/// The plugin protocol's pipes to a started instance: what the engine
/// writes to it and reads from it.
#[derive(Debug)]
pub struct Pipes {
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
}

/// Pipes to a started external process that also captures stderr (used by the
/// Bridge Sink launcher behind `plugin_host`'s start interface; ADRs 0026,
/// 0033 and 0127).
#[derive(Debug)]
pub struct PipedProcess {
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: ChildStderr,
}

impl PluginProcess {
    /// Starts the Plugin `launch` describes through `launcher`, the
    /// Product executable. The instance's private temporary folder,
    /// `launch.folder`, must exist, since the policy grants it: [`stop`]
    /// deletes it.
    ///
    /// Call it from an async task's thread, which lives as long as the
    /// engine: on Linux, the kernel kills the instance when the thread that
    /// started it ends ([`Children::spawn`]).
    ///
    /// # Errors
    ///
    /// When the OS refuses to start the launcher.
    ///
    /// [`stop`]: Self::stop
    pub fn start(launcher: &Path, launch: &Launch) -> io::Result<(Self, Pipes)> {
        Self::start_with_env(launcher, launch, &[])
    }

    /// Starts the Plugin `launch` describes through `launcher`, passing
    /// `launcher_env` alongside [`LAUNCH_VARIABLE`] (for example
    /// `GOODFETCH_HOME` for `goodfetch-sandbox`'s allowed-root check; the
    /// launcher clears its environment before `exec`ing the Plugin).
    ///
    /// # Errors
    ///
    /// When the OS refuses to start the launcher.
    pub fn start_with_env(
        launcher: &Path,
        launch: &Launch,
        launcher_env: &[(String, String)],
    ) -> io::Result<(Self, Pipes)> {
        let command = shim_command(launcher, launch, launcher_env)?;
        let mut group = Children::new()?;
        let child = group.spawn(command)?;
        Self::from_spawned_pipes(child, group, launch)
    }

    fn from_spawned_pipes(
        mut child: Child,
        group: Children,
        launch: &Launch,
    ) -> io::Result<(Self, Pipes)> {
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(io::Error::other("the instance's pipes were not opened"));
        };
        let process = Self {
            child,
            group,
            folder: launch.folder.clone(),
            program: launch.program.clone(),
            #[cfg(target_os = "linux")]
            cgroup: None,
        };
        Ok((process, Pipes { stdin, stdout }))
    }

    /// Starts an external command (such as a rootless container runtime CLI
    /// for a Bridge Sink) inside a tracked [`Children`] process group, keeping
    /// `folder` for cleanup on [`Self::stop`] and returning piped stdin, stdout
    /// and stderr.
    ///
    /// # Errors
    ///
    /// When the OS refuses to start the command.
    pub fn start_command(
        mut command: Command,
        folder: PathBuf,
        program: PathBuf,
    ) -> io::Result<(Self, PipedProcess)> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut group = Children::new()?;
        let mut child = group.spawn(command)?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(io::Error::other("the instance's pipes were not opened"));
        };
        let process = Self {
            child,
            group,
            folder,
            program,
            #[cfg(target_os = "linux")]
            cgroup: None,
        };
        Ok((
            process,
            PipedProcess {
                stdin,
                stdout,
                stderr,
            },
        ))
    }

    /// Runs a short-lived external command (such as a container runtime info
    /// probe) inside a tracked [`Children`] process group and collects its
    /// stdout, stderr and exit status.
    ///
    /// # Errors
    ///
    /// When the OS refuses to start or wait for the command.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future terminates the child's process group (`Children`)
    /// and discards any buffered output.
    pub async fn run_command(mut command: Command) -> io::Result<std::process::Output> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut group = Children::new()?;
        let child = group.spawn(command)?;
        child.wait_with_output().await
    }

    /// Starts the Plugin on Linux as [`Self::start`] does, passing
    /// `control_fd` inherited at `target_fd` for `plugin-shim`'s `proxy_tcp`
    /// loopback relay (ADR 0033, issue 833).
    ///
    /// # Errors
    ///
    /// When the OS refuses to start the launcher.
    #[cfg(target_os = "linux")]
    pub fn start_with_fd(
        launcher: &Path,
        launch: &Launch,
        control_fd: std::os::unix::io::OwnedFd,
        target_fd: libc::c_int,
    ) -> io::Result<(Self, Pipes)> {
        Self::start_with_fd_and_env(launcher, launch, &[], control_fd, target_fd)
    }

    /// Starts the Plugin on Linux as [`Self::start_with_env`] does, passing
    /// `control_fd` inherited at `target_fd` for the `proxy_tcp` loopback
    /// relay.
    ///
    /// # Errors
    ///
    /// When the OS refuses to start the launcher.
    #[cfg(target_os = "linux")]
    pub fn start_with_fd_and_env(
        launcher: &Path,
        launch: &Launch,
        launcher_env: &[(String, String)],
        control_fd: std::os::unix::io::OwnedFd,
        target_fd: libc::c_int,
    ) -> io::Result<(Self, Pipes)> {
        let command = shim_command(launcher, launch, launcher_env)?;
        let mut group = Children::new()?;
        let child = group.spawn_with_fd(command, control_fd, target_fd)?;
        Self::from_spawned_pipes(child, group, launch)
    }

    /// Attaches the Linux instance cgroup v2 directory created for this process
    /// so OOM kills are classified as `plugin_limit_exceeded` (`memory`) and
    /// the cgroup is removed when the process stops (ADR 0033, issue 3960).
    #[cfg(target_os = "linux")]
    pub(crate) fn attach_cgroup(
        &mut self,
        cgroup: goodfetch_confinement::linux::cgroup::InstanceCgroup,
    ) {
        self.cgroup = Some(cgroup);
    }

    /// The OS process ID of the started child while it is still alive.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// The Plugin executable or cached interpreter path started by this
    /// instance's launcher (used to name the blocked file when Smart App
    /// Control refuses it, ADR 0039).
    #[must_use]
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Waits for an external command (without an attached Linux cgroup) to end
    /// by itself.
    ///
    /// # Errors
    ///
    /// When the OS cannot tell how it ended.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping the future leaves the instance running.
    pub async fn ended(&mut self) -> io::Result<Ended> {
        let status = self.child.wait().await?;
        Ok(Ended::of_with_oom(status, false))
    }

    /// Waits for the instance to end by itself, checking `memory.events` on
    /// `blocking` when Linux `SIGKILL` ends a cgroup-confined process.
    ///
    /// # Errors
    ///
    /// When the OS cannot tell how it ended.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping the future leaves the instance running.
    pub(crate) async fn ended_with(&mut self, blocking: &BlockingThreads) -> io::Result<Ended> {
        let status = self.child.wait().await?;
        #[cfg(target_os = "linux")]
        let oom_killed = {
            use std::os::unix::process::ExitStatusExt as _;
            if status.signal() == Some(libc::SIGKILL)
                && let Some(cgroup) = &self.cgroup
            {
                let handle = cgroup.handle();
                blocking.run(move || handle.oom_killed()).await
            } else {
                false
            }
        };
        #[cfg(not(target_os = "linux"))]
        let oom_killed = {
            let _ = blocking;
            false
        };
        Ok(Ended::of_with_oom(status, oom_killed))
    }

    /// Kills the instance with every process of its group, waits for it, and
    /// removes its dedicated Linux cgroup v2 (when attached) on `blocking`,
    /// leaving its private temporary folder intact for a restart.
    pub async fn kill_group(mut self, blocking: &BlockingThreads) {
        #[cfg(target_os = "linux")]
        if let Some(cgroup) = &self.cgroup {
            let handle = cgroup.handle();
            blocking.run(move || handle.kill_all()).await;
        }
        self.group.kill_all();
        let _ = self.child.wait().await;
        #[cfg(target_os = "linux")]
        if let Some(cgroup) = self.cgroup.take() {
            let _ = blocking.run(move || cgroup.remove()).await;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = blocking;
    }

    /// Kills the instance with every process of its group, waits for it,
    /// removes its dedicated Linux cgroup v2 (when attached), then deletes its
    /// private temporary folder on `owner`'s blocking policy.
    ///
    /// # Errors
    ///
    /// When the folder cannot be deleted.
    pub async fn stop(mut self, owner: &TaskOwner) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(cgroup) = &self.cgroup {
            let handle = cgroup.handle();
            owner.blocking(move || handle.kill_all()).await;
        }
        self.group.kill_all();
        // Already ended or killed: the status no longer matters.
        let _ = self.child.wait().await;
        #[cfg(target_os = "linux")]
        let cgroup = self.cgroup.take();
        let folder = self.folder;
        owner
            .blocking(move || {
                #[cfg(target_os = "linux")]
                if let Some(cgroup) = cgroup {
                    let _ = cgroup.remove();
                }
                #[expect(
                    clippy::disallowed_methods,
                    reason = "it runs on the tasks module's blocking policy"
                )]
                match std::fs::remove_dir_all(&folder) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                    _ => Ok(()),
                }
            })
            .await
    }
}

/// How an instance ended by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// Its launcher found that this host cannot confine it, so it never
    /// started: `confinement_unavailable`.
    ConfinementUnavailable,
    /// Windows' Smart App Control or another App Control policy blocked its
    /// executable or cached interpreter from starting:
    /// `executable_blocked_by_smart_app_control` (ADR 0039, issue 873).
    BlockedBySmartAppControl,
    /// The OS killed it for exceeding a declared resource limit (such as
    /// `SIGXCPU` for `RLIMIT_CPU`, `SIGABRT` on `RLIMIT_DATA` exhaustion, or a
    /// Windows Job Object limit).
    LimitExceeded(PluginResourceLimit),
    /// It exited with this status, its launcher's when it never started.
    Exited(Option<i32>),
}

impl Ended {
    fn of_with_oom(status: ExitStatus, cgroup_oom_killed: bool) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt as _;
            match status.signal() {
                Some(libc::SIGXCPU) => return Self::LimitExceeded(PluginResourceLimit::CpuTime),
                Some(libc::SIGABRT) => return Self::LimitExceeded(PluginResourceLimit::Memory),
                Some(libc::SIGKILL) if cgroup_oom_killed => {
                    return Self::LimitExceeded(PluginResourceLimit::Memory);
                }
                _ => {}
            }
        }
        #[cfg(not(unix))]
        let _ = cgroup_oom_killed;
        match status.code() {
            Some(code)
                if u8::try_from(code).is_ok_and(|code| UNAVAILABLE_STATUSES.contains(&code)) =>
            {
                Self::ConfinementUnavailable
            }
            Some(code)
                if u8::try_from(code)
                    .is_ok_and(|code| code == BLOCKED_BY_SMART_APP_CONTROL_STATUS) =>
            {
                Self::BlockedBySmartAppControl
            }
            Some(code) => {
                if let Some(limit) = u8::try_from(code).ok().and_then(limit_exceeded_of_status) {
                    Self::LimitExceeded(limit)
                } else {
                    Self::Exited(Some(code))
                }
            }
            None => Self::Exited(None),
        }
    }
}

fn shim_command(
    launcher: &Path,
    launch: &Launch,
    launcher_env: &[(String, String)],
) -> io::Result<Command> {
    let request = serde_json::to_string(launch).map_err(io::Error::other)?;
    let mut command = Command::new(launcher);
    command
        .arg(SHIM_COMMAND)
        .env_clear()
        .env(LAUNCH_VARIABLE, request)
        .envs(launcher_env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    Ok(command)
}

#[cfg(all(test, unix))]
mod tests;
