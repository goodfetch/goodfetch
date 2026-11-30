//! Symmetric `cold` and `warm` NDJSON competitor adapter runner (spec #4144,
//! ticket #4172).
//!
//! Eliminates legacy bug D by running Goodfetch and every external competitor
//! through the exact same wire contract:
//!
//! - `cold`: spawns `run_cmd --spec <json> --out <json>` inside [`HostBackend::run_workload`]
//!   so every trial gets an isolated OS process-tree scope, whole-tree `CPU·s` /
//!   `memory.peak` / `RAM·GB·s`, and `surviving_children == 0`.
//! - `warm`: spawns `run_cmd --warm` once per block in an OS-isolated process-tree
//!   scope and exchanges stdin/stdout NDJSON (`ready` -> `run` -> `done` -> `quit`)
//!   with bounded deadlines and atomic whole-tree kill fallback on timeout or drop.
//!
//! Size: one concern — the symmetric `cold`/`warm` competitor adapter runner,
//! NDJSON wire protocol, and OS-native process-tree isolation/sampling helpers.
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench spawns adapter processes, manages bounded pipe threads, and reads OS process metrics synchronously (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempfile::TempDir;
use thiserror::Error;

use crate::backend::HostBackend;
use crate::competitor::{
    CompileAxis, GuaranteeAxis, LifecycleKind, LoadedCompetitor, ProfileMapping, TargetOs,
    resolve_executable_on_path,
};
use crate::platform::accumulate_ram_gb_seconds;
use crate::types::{
    CommandSpec, CpuUsage, HostError, MemoryBreakdown, PageCacheMode, ProcessTreeUsage,
    RunTermination,
};

/// Wire protocol version for symmetric `warm` NDJSON sessions.
pub const WARM_PROTOCOL_VERSION: u32 = 1;

/// Trial input specification passed identically to `cold` (`--spec <json>`) and
/// `warm` (`{"type":"run","id":...,"spec":...}`) adapters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AdapterTrialSpec {
    /// Scenario identifier (`raw`, `polite`, `rendered`, `realistic`, `handled`, `auto`, `extraction`, `browser`).
    pub scenario: String,
    /// Starting URL on the local Proving ground.
    pub seed_url: String,
    /// Local Proving ground TCP address (`127.0.0.1:<port>`).
    pub proving_ground_addr: String,
    /// Target number of distinct pages or items expected for `same_work`.
    pub expected_pages: u64,
    /// Requested worker concurrency.
    pub concurrency: u32,
    /// Compile axis (`base` or `peak`).
    pub compile_axis: CompileAxis,
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Profile label (`base-matched`, `peak-default`, `peak-matched`, `base-default`).
    pub profile_name: String,
    /// Whether the adapter must obey `/robots.txt`.
    pub respect_robots: bool,
    /// Whether the adapter must execute JavaScript (headless browser).
    pub render_js: bool,
    /// Whether the adapter must extract title and main article content.
    pub extract_main_content: bool,
    /// Per-trial hard wall-clock timeout in milliseconds.
    pub timeout_ms: u64,
    /// Optional scenario-specific extra parameters.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// One fetched or extracted page reported by an adapter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterItem {
    /// Fetched URL.
    pub url: String,
    /// HTTP status code observed by the adapter.
    pub status: u16,
    /// Extracted page title (optional except for extraction scenarios).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Extracted main text content (optional except for extraction scenarios).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_text: Option<String>,
    /// Response body size in bytes.
    #[serde(default)]
    pub bytes: u64,
}

/// Trial output emitted by an adapter to `--out <json>` (`cold`) or inside
/// `{"type":"done","id":...,"result":...}` (`warm`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AdapterTrialOutput {
    /// Whether the adapter considers the trial completed cleanly.
    pub ok: bool,
    /// Error summary when `ok == false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Number of pages fetched by the adapter.
    #[serde(default)]
    pub pages_fetched: u64,
    /// Detailed per-page records for `same_work` and extraction scoring.
    #[serde(default)]
    pub items: Vec<AdapterItem>,
    /// Self-disclosed indicator of whether a browser process was launched.
    #[serde(default)]
    pub browser_launched: bool,
    /// Adapter-side elapsed milliseconds (informational; harness wall clock is authoritative).
    #[serde(default)]
    pub elapsed_ms: f64,
}

/// Host -> adapter NDJSON message for `warm` lifecycle sessions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WarmMessageIn {
    /// Execute a single trial specification.
    Run {
        /// Attempt identifier echoed back in [`WarmMessageOut::Done`].
        id: String,
        /// Trial specification.
        spec: AdapterTrialSpec,
    },
    /// Gracefully shut down the warm worker process and all children.
    Quit,
}

/// Adapter -> host NDJSON message for `warm` lifecycle sessions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WarmMessageOut {
    /// Initial handshake proving the worker is ready to accept `run` messages.
    Ready {
        /// Protocol version (must equal [`WARM_PROTOCOL_VERSION`]).
        protocol: u32,
        /// Optional worker PID for diagnostics.
        #[serde(default)]
        pid: Option<u32>,
    },
    /// Completion response for one `run` request.
    Done {
        /// Echoed attempt identifier.
        id: String,
        /// Structured trial output.
        result: AdapterTrialOutput,
    },
    /// Protocol or execution error message.
    Error {
        /// Optional attempt identifier.
        #[serde(default)]
        id: Option<String>,
        /// Error detail.
        message: String,
    },
}

/// Combined outcome of one `cold` or `warm` adapter trial execution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AdapterTrialExecution {
    /// Lifecycle used (`cold` or `warm`).
    pub lifecycle: LifecycleKind,
    /// How the process/trial terminated.
    pub termination: RunTermination,
    /// Externally measured process-tree resource usage.
    pub usage: ProcessTreeUsage,
    /// Count of surviving child processes after teardown (`0` required).
    pub surviving_children: u32,
    /// Parsed adapter output (present when the adapter returned valid JSON).
    pub output: Option<AdapterTrialOutput>,
    /// Protocol or host diagnostic when `output` is missing or failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

/// Typed errors for building and executing competitor adapters.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum AdapterError {
    /// Underlying `HostBackend` execution error.
    #[error("host backend failed: {0}")]
    Host(#[from] HostError),
    /// Build step failed with non-zero exit code or timeout.
    #[error("building competitor `{competitor}` failed: {detail}")]
    BuildFailed { competitor: String, detail: String },
    /// Required runtime executable is not installed on this host.
    #[error("executable `{program}` for competitor `{competitor}` was not found on PATH")]
    ExecutableNotFound { competitor: String, program: String },
    /// Warm NDJSON protocol handshake or framing violation.
    #[error("warm protocol error for `{competitor}`: {detail}")]
    Protocol { competitor: String, detail: String },
    /// I/O error preparing spec files or pipes.
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
    /// JSON serialization or deserialization error.
    #[error("{context}: {source}")]
    Json {
        context: String,
        #[source]
        source: serde_json::Error,
    },
}

/// Runs `competitor.manifest.build_cmd` for the active OS if non-empty.
///
/// # Errors
///
/// Returns [`AdapterError`] if the build executable is missing, fails, or times out.
pub fn build_competitor(
    competitor: &LoadedCompetitor,
    profile: &ProfileMapping,
    timeout: Duration,
) -> Result<(), AdapterError> {
    let os = TargetOs::current();
    let mut argv =
        competitor
            .manifest
            .build_cmd
            .resolve_argv(os, &competitor.dir, &competitor.workspace_root);
    if argv.is_empty() {
        return Ok(());
    }
    argv.extend(profile.build_args.iter().cloned());

    let program = resolve_command_program(&argv[0], &competitor.manifest.name)?;
    let cwd =
        competitor
            .manifest
            .build_cmd
            .resolve_cwd(os, &competitor.dir, &competitor.workspace_root);
    let mut env =
        competitor
            .manifest
            .build_cmd
            .resolve_env(os, &competitor.dir, &competitor.workspace_root);
    env.extend(profile.env.iter().map(|(k, v)| (k.clone(), v.clone())));

    let mut cmd = Command::new(&program);
    cmd.args(&argv[1..])
        .current_dir(&cwd)
        .envs(&env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|source| AdapterError::Io {
        context: format!(
            "spawning build command `{}` for `{}`",
            program.display(),
            competitor.manifest.name
        ),
        source,
    })?;

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = child
                    .wait_with_output()
                    .map_err(|source| AdapterError::Io {
                        context: format!(
                            "collecting build output for `{}`",
                            competitor.manifest.name
                        ),
                        source,
                    })?;
                if status.success() {
                    return Ok(());
                }
                let stderr = String::from_utf8_lossy(&output.stderr);
                let stdout = String::from_utf8_lossy(&output.stdout);
                let tail: String = stderr
                    .lines()
                    .chain(stdout.lines())
                    .rev()
                    .take(8)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join(" | ");
                return Err(AdapterError::BuildFailed {
                    competitor: competitor.manifest.name.clone(),
                    detail: format!("exit {status}: {tail}"),
                });
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(AdapterError::BuildFailed {
                        competitor: competitor.manifest.name.clone(),
                        detail: format!("build timed out after {}s", timeout.as_secs()),
                    });
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(source) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(AdapterError::Io {
                    context: format!("waiting for build of `{}`", competitor.manifest.name),
                    source,
                });
            }
        }
    }
}

/// Executes a single `cold` trial inside `backend.run_workload` (`run_cmd --spec <json> --out <json>`).
///
/// # Errors
///
/// Returns [`AdapterError`] if staging files, resolving the executable, or invoking
/// `HostBackend::run_workload` fails.
pub fn run_cold_trial(
    backend: &dyn HostBackend,
    competitor: &LoadedCompetitor,
    profile: &ProfileMapping,
    spec: &AdapterTrialSpec,
    page_cache: PageCacheMode,
    pinned_cores: &[u32],
) -> Result<AdapterTrialExecution, AdapterError> {
    let os = TargetOs::current();
    let mut argv =
        competitor
            .manifest
            .run_cmd
            .resolve_argv(os, &competitor.dir, &competitor.workspace_root);
    if argv.is_empty() {
        return Err(AdapterError::Protocol {
            competitor: competitor.manifest.name.clone(),
            detail: format!("run_cmd is empty for OS `{}`", os.label()),
        });
    }
    let program = resolve_command_program(&argv[0], &competitor.manifest.name)?;

    let temp_dir = TempDir::new().map_err(|source| AdapterError::Io {
        context: "creating temporary cold trial directory".to_owned(),
        source,
    })?;
    let spec_path = temp_dir.path().join("spec.json");
    let out_path = temp_dir.path().join("out.json");
    let spec_bytes = serde_json::to_vec_pretty(spec).map_err(|source| AdapterError::Json {
        context: "serializing AdapterTrialSpec".to_owned(),
        source,
    })?;
    std::fs::write(&spec_path, spec_bytes).map_err(|source| AdapterError::Io {
        context: format!("writing `{}`", spec_path.display()),
        source,
    })?;

    let mut cli_flags: Vec<String> = argv.drain(1..).collect();
    cli_flags.extend(profile.run_args.iter().cloned());
    cli_flags.push("--spec".to_owned());
    cli_flags.push(spec_path.to_string_lossy().into_owned());
    cli_flags.push("--out".to_owned());
    cli_flags.push(out_path.to_string_lossy().into_owned());

    let cwd =
        competitor
            .manifest
            .run_cmd
            .resolve_cwd(os, &competitor.dir, &competitor.workspace_root);
    let mut env =
        competitor
            .manifest
            .run_cmd
            .resolve_env(os, &competitor.dir, &competitor.workspace_root);
    env.extend(profile.env.iter().map(|(k, v)| (k.clone(), v.clone())));

    let cmd_spec = CommandSpec {
        program,
        args: cli_flags,
        cwd: Some(cwd),
        env,
        timeout: Duration::from_millis(spec.timeout_ms.max(1_000)),
        page_cache,
        pinned_cores: pinned_cores.to_vec(),
        sample_interval: Duration::from_millis(25),
    };

    let run = backend.run_workload(&cmd_spec)?;

    let (output, diagnostic) = if out_path.is_file() {
        match std::fs::read_to_string(&out_path) {
            Ok(raw) => match serde_json::from_str::<AdapterTrialOutput>(&raw) {
                Ok(parsed) => (Some(parsed), None),
                Err(err) => (
                    None,
                    Some(format!("invalid JSON in cold adapter output: {err}")),
                ),
            },
            Err(err) => (
                None,
                Some(format!("failed reading cold output file: {err}")),
            ),
        }
    } else {
        (
            None,
            Some(format!(
                "cold adapter did not write `--out` file (termination={:?})",
                run.termination
            )),
        )
    };

    Ok(AdapterTrialExecution {
        lifecycle: LifecycleKind::Cold,
        termination: run.termination,
        usage: run.usage,
        surviving_children: run.surviving_children,
        output,
        diagnostic,
    })
}

/// Persistent symmetric `warm` NDJSON session (`run_cmd --warm`) with OS-native
/// process-group / Job Object isolation and atomic tree-kill fallback.
pub struct WarmAdapterSession {
    competitor_name: String,
    child: Child,
    stdin: Option<ChildStdin>,
    lines_rx: Receiver<Result<String, String>>,
    root_pid: u32,
    #[cfg(windows)]
    job_handle: isize,
    closed: bool,
}

impl WarmAdapterSession {
    /// Starts a `warm` adapter process and waits for the `ready` NDJSON handshake.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError`] if spawning fails, the handshake times out, or
    /// the first line is not a valid `ready` message with protocol version 1.
    pub fn start(
        competitor: &LoadedCompetitor,
        profile: &ProfileMapping,
        startup_timeout: Duration,
    ) -> Result<Self, AdapterError> {
        let mut child = spawn_warm_child(competitor, profile)?;
        let root_pid = child.id();

        #[cfg(windows)]
        let job_handle = attach_windows_kill_on_close_job(&child)?;

        let stdin = child.stdin.take();
        let Some(stdout) = child.stdout.take() else {
            terminate_process_tree(root_pid, &mut child);
            return Err(AdapterError::Protocol {
                competitor: competitor.manifest.name.clone(),
                detail: "warm adapter stdout pipe unavailable".to_owned(),
            });
        };
        let rx = spawn_stdout_reader(&competitor.manifest.name, stdout)?;

        let mut session = Self {
            competitor_name: competitor.manifest.name.clone(),
            child,
            stdin,
            lines_rx: rx,
            root_pid,
            #[cfg(windows)]
            job_handle,
            closed: false,
        };

        match session.recv_message(startup_timeout) {
            Ok(WarmMessageOut::Ready { protocol, .. }) if protocol == WARM_PROTOCOL_VERSION => {
                Ok(session)
            }
            Ok(other) => {
                let _ = session.force_kill();
                Err(AdapterError::Protocol {
                    competitor: competitor.manifest.name.clone(),
                    detail: format!(
                        "expected `ready` handshake (protocol={WARM_PROTOCOL_VERSION}), got {other:?}"
                    ),
                })
            }
            Err(err) => {
                let _ = session.force_kill();
                Err(err)
            }
        }
    }

    /// Sends one `run` trial to the warm session and waits for the matching `done`
    /// message, collecting whole-tree resource deltas and atomically killing the
    /// process tree on timeout.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError`] if writing to stdin fails.
    pub fn run_trial(
        &mut self,
        attempt_id: &str,
        spec: &AdapterTrialSpec,
    ) -> Result<AdapterTrialExecution, AdapterError> {
        let msg = WarmMessageIn::Run {
            id: attempt_id.to_owned(),
            spec: spec.clone(),
        };
        self.send_message(&msg)?;

        let started = Instant::now();
        let deadline = started + Duration::from_millis(spec.timeout_ms.max(1_000));
        let cpu_before = sample_tree_cpu_seconds(self.root_pid);
        let mut peak_bytes = sample_tree_rss_bytes(self.root_pid);
        let mut ram_gb_seconds = 0.0_f64;
        let mut memory_samples = u64::from(peak_bytes > 0);
        let mut last_tick = started;

        loop {
            let now = Instant::now();
            if now >= deadline {
                let survivors = self.force_kill();
                return Ok(warm_timeout_execution(
                    attempt_id,
                    spec.timeout_ms,
                    started.elapsed().as_secs_f64(),
                    peak_bytes,
                    ram_gb_seconds,
                    memory_samples,
                    survivors,
                ));
            }
            let slice = Duration::from_millis(25).min(deadline.saturating_duration_since(now));
            match self.lines_rx.recv_timeout(slice) {
                Ok(Ok(raw_line)) => {
                    let wall_seconds = started.elapsed().as_secs_f64();
                    let dt = Instant::now()
                        .saturating_duration_since(last_tick)
                        .as_secs_f64();
                    let rss_now = sample_tree_rss_bytes(self.root_pid);
                    peak_bytes = peak_bytes.max(rss_now);
                    ram_gb_seconds += accumulate_ram_gb_seconds(rss_now, dt);
                    memory_samples += 1;
                    let cpu_after = sample_tree_cpu_seconds(self.root_pid);
                    let usage = build_warm_usage(
                        cpu_before,
                        cpu_after,
                        peak_bytes,
                        ram_gb_seconds,
                        memory_samples,
                        wall_seconds,
                    );
                    return Ok(decode_warm_done_line(attempt_id, &raw_line, usage));
                }
                Ok(Err(io_err)) => {
                    let survivors = self.force_kill();
                    return Ok(warm_pipe_failure(
                        started.elapsed().as_secs_f64(),
                        peak_bytes,
                        ram_gb_seconds,
                        memory_samples,
                        survivors,
                        format!("warm stdout read error: {io_err}"),
                    ));
                }
                Err(RecvTimeoutError::Timeout) => {
                    let tick = Instant::now();
                    let dt = tick.saturating_duration_since(last_tick).as_secs_f64();
                    last_tick = tick;
                    let rss_now = sample_tree_rss_bytes(self.root_pid);
                    peak_bytes = peak_bytes.max(rss_now);
                    ram_gb_seconds += accumulate_ram_gb_seconds(rss_now, dt);
                    memory_samples += 1;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let survivors = self.force_kill();
                    return Ok(warm_pipe_failure(
                        started.elapsed().as_secs_f64(),
                        peak_bytes,
                        ram_gb_seconds,
                        memory_samples,
                        survivors,
                        "warm adapter closed stdout before replying with `done`".to_owned(),
                    ));
                }
            }
        }
    }

    /// Gracefully closes the warm session (`quit` message) with an atomic
    /// process-tree kill fallback and returns the surviving-child count (`0` expected).
    #[must_use]
    pub fn close(mut self) -> u32 {
        if self.closed {
            return 0;
        }
        let _ = self.send_message(&WarmMessageIn::Quit);
        self.stdin.take();

        let grace_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < grace_deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                self.closed = true;
                return count_surviving_pgroup_members(self.root_pid);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        self.force_kill()
    }

    fn send_message(&mut self, msg: &WarmMessageIn) -> Result<(), AdapterError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(AdapterError::Protocol {
                competitor: self.competitor_name.clone(),
                detail: "warm adapter stdin is already closed".to_owned(),
            });
        };
        let mut line = serde_json::to_string(msg).map_err(|source| AdapterError::Json {
            context: "serializing warm NDJSON request".to_owned(),
            source,
        })?;
        line.push('\n');
        stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.flush())
            .map_err(|source| AdapterError::Io {
                context: format!("writing to warm adapter `{}` stdin", self.competitor_name),
                source,
            })
    }

    fn recv_message(&self, timeout: Duration) -> Result<WarmMessageOut, AdapterError> {
        match self.lines_rx.recv_timeout(timeout) {
            Ok(Ok(line)) => serde_json::from_str(&line).map_err(|source| AdapterError::Json {
                context: format!("parsing warm NDJSON message `{line}`"),
                source,
            }),
            Ok(Err(err)) => Err(AdapterError::Protocol {
                competitor: self.competitor_name.clone(),
                detail: format!("stdout error: {err}"),
            }),
            Err(RecvTimeoutError::Timeout) => Err(AdapterError::Protocol {
                competitor: self.competitor_name.clone(),
                detail: format!(
                    "timed out after {}ms awaiting warm message",
                    timeout.as_millis()
                ),
            }),
            Err(RecvTimeoutError::Disconnected) => Err(AdapterError::Protocol {
                competitor: self.competitor_name.clone(),
                detail: "warm adapter exited before sending message".to_owned(),
            }),
        }
    }

    fn force_kill(&mut self) -> u32 {
        if self.closed {
            return 0;
        }
        self.stdin.take();
        #[cfg(windows)]
        terminate_windows_job(self.job_handle);
        terminate_process_tree(self.root_pid, &mut self.child);
        self.closed = true;
        count_surviving_pgroup_members(self.root_pid)
    }
}

impl Drop for WarmAdapterSession {
    fn drop(&mut self) {
        if !self.closed {
            let _ = self.force_kill();
        }
        #[cfg(windows)]
        close_windows_job(self.job_handle);
    }
}

fn resolve_command_program(raw: &str, competitor: &str) -> Result<PathBuf, AdapterError> {
    resolve_executable_on_path(raw).ok_or_else(|| AdapterError::ExecutableNotFound {
        competitor: competitor.to_owned(),
        program: raw.to_owned(),
    })
}

fn spawn_warm_child(
    competitor: &LoadedCompetitor,
    profile: &ProfileMapping,
) -> Result<Child, AdapterError> {
    let os = TargetOs::current();
    let mut argv =
        competitor
            .manifest
            .run_cmd
            .resolve_argv(os, &competitor.dir, &competitor.workspace_root);
    if argv.is_empty() {
        return Err(AdapterError::Protocol {
            competitor: competitor.manifest.name.clone(),
            detail: format!("run_cmd is empty for OS `{}`", os.label()),
        });
    }
    let program = resolve_command_program(&argv[0], &competitor.manifest.name)?;
    let mut cli_flags: Vec<String> = argv.drain(1..).collect();
    cli_flags.extend(profile.run_args.iter().cloned());
    cli_flags.push("--warm".to_owned());

    let cwd =
        competitor
            .manifest
            .run_cmd
            .resolve_cwd(os, &competitor.dir, &competitor.workspace_root);
    let mut env =
        competitor
            .manifest
            .run_cmd
            .resolve_env(os, &competitor.dir, &competitor.workspace_root);
    env.extend(profile.env.iter().map(|(k, v)| (k.clone(), v.clone())));

    let mut cmd = Command::new(&program);
    cmd.args(&cli_flags)
        .current_dir(&cwd)
        .envs(&env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        #[expect(
            unsafe_code,
            reason = "places the warm adapter and every descendant into a dedicated process group for atomic teardown"
        )]
        // SAFETY: `setpgid(0, 0)` is async-signal-safe between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    cmd.spawn().map_err(|source| AdapterError::Io {
        context: format!(
            "spawning warm adapter `{}` for `{}`",
            program.display(),
            competitor.manifest.name
        ),
        source,
    })
}

fn spawn_stdout_reader(
    competitor_name: &str,
    stdout: std::process::ChildStdout,
) -> Result<Receiver<Result<String, String>>, AdapterError> {
    let (tx, rx) = mpsc::sync_channel::<Result<String, String>>(64);
    let _reader_thread = std::thread::Builder::new()
        .name(format!("bench-warm-{competitor_name}"))
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim().to_owned();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if tx.send(Ok(trimmed)).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err.to_string()));
                        break;
                    }
                }
            }
        })
        .map_err(|source| AdapterError::Io {
            context: "spawning warm stdout reader thread".to_owned(),
            source,
        })?;
    Ok(rx)
}

fn build_warm_usage(
    cpu_before: CpuUsage,
    cpu_after: CpuUsage,
    peak_memory_bytes: u64,
    ram_gb_seconds: f64,
    memory_samples: u64,
    wall_seconds: f64,
) -> ProcessTreeUsage {
    ProcessTreeUsage {
        cpu: CpuUsage {
            user_seconds: (cpu_after.user_seconds - cpu_before.user_seconds).max(0.0),
            system_seconds: (cpu_after.system_seconds - cpu_before.system_seconds).max(0.0),
        },
        peak_memory_bytes,
        ram_gb_seconds,
        memory_samples,
        memory_breakdown: MemoryBreakdown::default(),
        processes_observed: 1,
        wall_seconds,
    }
}

fn decode_warm_done_line(
    attempt_id: &str,
    raw_line: &str,
    usage: ProcessTreeUsage,
) -> AdapterTrialExecution {
    match serde_json::from_str::<WarmMessageOut>(raw_line) {
        Ok(WarmMessageOut::Done { id, result }) if id == attempt_id => AdapterTrialExecution {
            lifecycle: LifecycleKind::Warm,
            termination: RunTermination::Exited { code: Some(0) },
            usage,
            surviving_children: 0,
            output: Some(result),
            diagnostic: None,
        },
        Ok(WarmMessageOut::Done { id, .. }) => AdapterTrialExecution {
            lifecycle: LifecycleKind::Warm,
            termination: RunTermination::Exited { code: Some(1) },
            usage,
            surviving_children: 0,
            output: None,
            diagnostic: Some(format!(
                "warm protocol id mismatch: expected `{attempt_id}`, got `{id}`"
            )),
        },
        Ok(WarmMessageOut::Error { message, .. }) => AdapterTrialExecution {
            lifecycle: LifecycleKind::Warm,
            termination: RunTermination::Exited { code: Some(1) },
            usage,
            surviving_children: 0,
            output: None,
            diagnostic: Some(format!("warm adapter error: {message}")),
        },
        Ok(other) => AdapterTrialExecution {
            lifecycle: LifecycleKind::Warm,
            termination: RunTermination::Exited { code: Some(1) },
            usage,
            surviving_children: 0,
            output: None,
            diagnostic: Some(format!(
                "unexpected warm message while awaiting `done`: {other:?}"
            )),
        },
        Err(err) => AdapterTrialExecution {
            lifecycle: LifecycleKind::Warm,
            termination: RunTermination::Exited { code: Some(1) },
            usage,
            surviving_children: 0,
            output: None,
            diagnostic: Some(format!("malformed warm NDJSON line `{raw_line}`: {err}")),
        },
    }
}

fn warm_timeout_execution(
    attempt_id: &str,
    timeout_ms: u64,
    wall_seconds: f64,
    peak_memory_bytes: u64,
    ram_gb_seconds: f64,
    memory_samples: u64,
    surviving_children: u32,
) -> AdapterTrialExecution {
    AdapterTrialExecution {
        lifecycle: LifecycleKind::Warm,
        termination: RunTermination::TimedOut,
        usage: ProcessTreeUsage {
            cpu: CpuUsage::default(),
            peak_memory_bytes,
            ram_gb_seconds,
            memory_samples,
            memory_breakdown: MemoryBreakdown::default(),
            processes_observed: 1,
            wall_seconds,
        },
        surviving_children,
        output: None,
        diagnostic: Some(format!(
            "warm trial `{attempt_id}` timed out after {timeout_ms}ms; process tree killed"
        )),
    }
}

fn warm_pipe_failure(
    wall_seconds: f64,
    peak_memory_bytes: u64,
    ram_gb_seconds: f64,
    memory_samples: u64,
    surviving_children: u32,
    diagnostic: String,
) -> AdapterTrialExecution {
    AdapterTrialExecution {
        lifecycle: LifecycleKind::Warm,
        termination: RunTermination::Exited { code: None },
        usage: ProcessTreeUsage {
            peak_memory_bytes,
            ram_gb_seconds,
            memory_samples,
            wall_seconds,
            ..ProcessTreeUsage::default()
        },
        surviving_children,
        output: None,
        diagnostic: Some(diagnostic),
    }
}

fn terminate_process_tree(root_pid: u32, child: &mut Child) {
    #[cfg(unix)]
    {
        if let Ok(pgid) = i32::try_from(root_pid) {
            #[expect(
                unsafe_code,
                reason = "sends SIGKILL to the dedicated process group on teardown/timeout"
            )]
            // SAFETY: negative pid targets the process group owned by `child`.
            unsafe {
                let _ = libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    #[cfg(not(unix))]
    let _ = root_pid;
}

#[cfg(target_os = "linux")]
fn count_surviving_pgroup_members(pgid: u32) -> u32 {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return 0;
    };
    let mut survivors = 0_u32;
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let stat_path = entry.path().join("stat");
        let Ok(stat) = std::fs::read_to_string(&stat_path) else {
            continue;
        };
        if let Some((state, proc_pgid)) = parse_linux_stat_state_and_pgid(&stat)
            && proc_pgid == pgid
            && state != 'Z'
        {
            survivors = survivors.saturating_add(1);
        }
    }
    survivors
}

#[cfg(not(target_os = "linux"))]
fn count_surviving_pgroup_members(_pgid: u32) -> u32 {
    0
}

#[cfg(target_os = "linux")]
fn parse_linux_stat_state_and_pgid(stat: &str) -> Option<(char, u32)> {
    let close = stat.rfind(')')?;
    let rest = stat.get(close + 2..)?;
    let mut parts = rest.split_whitespace();
    let state = parts.next()?.chars().next()?;
    let _ppid = parts.next()?;
    let pgid = parts.next()?.parse::<u32>().ok()?;
    Some((state, pgid))
}

#[cfg(target_os = "linux")]
fn sample_tree_rss_bytes(pgid: u32) -> u64 {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return 0;
    };
    let mut total = 0_u64;
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if let Some((state, proc_pgid)) = parse_linux_stat_state_and_pgid(&stat)
            && proc_pgid == pgid
            && state != 'Z'
            && let Ok(status) = std::fs::read_to_string(entry.path().join("status"))
        {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:")
                    && let Some(kb_str) = rest.split_whitespace().next()
                    && let Ok(kb) = kb_str.parse::<u64>()
                {
                    total = total.saturating_add(kb.saturating_mul(1024));
                    break;
                }
            }
        }
    }
    total
}

#[cfg(not(target_os = "linux"))]
fn sample_tree_rss_bytes(_pgid: u32) -> u64 {
    0
}

#[cfg(target_os = "linux")]
#[expect(
    clippy::cast_precision_loss,
    reason = "CPU ticks converted to seconds stay well within f64 precision"
)]
fn sample_tree_cpu_seconds(pgid: u32) -> CpuUsage {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return CpuUsage::default();
    };
    #[expect(
        unsafe_code,
        reason = "reads POSIX clock ticks per second via libc::sysconf(_SC_CLK_TCK)"
    )]
    // SAFETY: `sysconf(_SC_CLK_TCK)` is a thread-safe POSIX query taking an integer constant.
    let ticks_per_sec = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let hz = if ticks_per_sec > 0 {
        ticks_per_sec as f64
    } else {
        100.0
    };
    let mut user_ticks = 0_u64;
    let mut sys_ticks = 0_u64;
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let Some(rest) = stat.get(close + 2..) else {
            continue;
        };
        let fields: Vec<&str> = rest.split_whitespace().collect();
        if fields.len() < 14 {
            continue;
        }
        if let Ok(proc_pgid) = fields[2].parse::<u32>()
            && proc_pgid == pgid
        {
            user_ticks = user_ticks.saturating_add(fields[11].parse::<u64>().unwrap_or(0));
            sys_ticks = sys_ticks.saturating_add(fields[12].parse::<u64>().unwrap_or(0));
        }
    }
    CpuUsage {
        user_seconds: user_ticks as f64 / hz,
        system_seconds: sys_ticks as f64 / hz,
    }
}

#[cfg(not(target_os = "linux"))]
fn sample_tree_cpu_seconds(_pgid: u32) -> CpuUsage {
    CpuUsage::default()
}

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "attaches warm adapter child to a Win32 Job Object with JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE"
)]
fn attach_windows_kill_on_close_job(child: &Child) -> Result<isize, AdapterError> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(AdapterError::Io {
            context: "CreateJobObjectW for warm adapter".to_owned(),
            source: std::io::Error::last_os_error(),
        });
    }
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let set_ok = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                .unwrap_or(u32::MAX),
        )
    };
    if set_ok == 0 {
        let err = std::io::Error::last_os_error();
        unsafe { CloseHandle(job) };
        return Err(AdapterError::Io {
            context: "SetInformationJobObject for warm adapter".to_owned(),
            source: err,
        });
    }
    let assign_ok = unsafe { AssignProcessToJobObject(job, child.as_raw_handle().cast()) };
    if assign_ok == 0 {
        let err = std::io::Error::last_os_error();
        unsafe { CloseHandle(job) };
        return Err(AdapterError::Io {
            context: "AssignProcessToJobObject for warm adapter".to_owned(),
            source: err,
        });
    }
    Ok(job as isize)
}

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "terminates Win32 Job Object on warm adapter timeout or teardown"
)]
fn terminate_windows_job(job_handle: isize) {
    use windows_sys::Win32::System::JobObjects::TerminateJobObject;
    if job_handle != 0 {
        unsafe {
            let _ = TerminateJobObject(job_handle as *mut std::ffi::c_void, 1);
        }
    }
}

#[cfg(windows)]
#[expect(unsafe_code, reason = "closes Win32 Job Object handle on Drop")]
fn close_windows_job(job_handle: isize) {
    use windows_sys::Win32::Foundation::CloseHandle;
    if job_handle != 0 {
        unsafe {
            let _ = CloseHandle(job_handle as *mut std::ffi::c_void);
        }
    }
}

/// Convenience helper for locating a path relative to the workspace root.
#[must_use]
pub fn canonical_or_join(base: &Path, child: &str) -> PathBuf {
    let p = Path::new(child);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}
