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
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempfile::TempDir;
use thiserror::Error;

use crate::backend::HostBackend;
use crate::collie_actions::CollieActionSummary;
use crate::competitor::{
    CompileAxis, GuaranteeAxis, LifecycleKind, LoadedCompetitor, ProfileMapping, TargetOs,
    resolve_executable_on_path,
};
use crate::platform::accumulate_ram_gb_seconds;
use crate::types::{
    CommandSpec, CpuUsage, HostError, MemorySample, Metric, MissingReason, PageCacheMode,
    ProcessTreeUsage, RunTermination,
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
    /// Optional Collie actionability and Guard-off Provenance telemetry (`#2440`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collie_actions: Option<CollieActionSummary>,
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
    let mut argv = competitor.manifest.build_cmd.resolve_argv_with_allocator(
        os,
        &competitor.dir,
        &competitor.workspace_root,
        &profile.allocator,
    );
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

    // Drain stdout and stderr concurrently on reader threads so verbose build
    // logs (> 64 KiB) never deadlock the child process on a full OS pipe buffer.
    let stdout_handle = spawn_pipe_drainer(child.stdout.take());
    let stderr_handle = spawn_pipe_drainer(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = join_pipe_drainer(stdout_handle);
                    let _ = join_pipe_drainer(stderr_handle);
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
                let _ = join_pipe_drainer(stdout_handle);
                let _ = join_pipe_drainer(stderr_handle);
                return Err(AdapterError::Io {
                    context: format!("waiting for build of `{}`", competitor.manifest.name),
                    source,
                });
            }
        }
    };

    let stdout_bytes = join_pipe_drainer(stdout_handle);
    let stderr_bytes = join_pipe_drainer(stderr_handle);
    if status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    let stdout = String::from_utf8_lossy(&stdout_bytes);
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
    Err(AdapterError::BuildFailed {
        competitor: competitor.manifest.name.clone(),
        detail: format!("exit {status}: {tail}"),
    })
}

fn spawn_pipe_drainer<R: std::io::Read + Send + 'static>(
    pipe: Option<R>,
) -> Option<std::thread::JoinHandle<Vec<u8>>> {
    pipe.map(|mut reader| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut reader, &mut buf);
            buf
        })
    })
}

fn join_pipe_drainer(handle: Option<std::thread::JoinHandle<Vec<u8>>>) -> Vec<u8> {
    handle.and_then(|h| h.join().ok()).unwrap_or_default()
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
    let (os, program, mut cli_flags) = resolve_competitor_run_command(competitor, profile)?;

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
    reader_thread: Option<std::thread::JoinHandle<()>>,
    root_pid: u32,
    #[cfg(windows)]
    job_handle: isize,
    closed: bool,
}

impl WarmAdapterSession {
    /// Starts a `warm` adapter process conditioned via `backend` (page cache
    /// and CPU affinity) and waits for the `ready` NDJSON handshake.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError`] if page-cache conditioning or spawning fails,
    /// the handshake times out, or the first line is not a valid `ready` message
    /// with protocol version 1.
    pub fn start(
        backend: &dyn HostBackend,
        competitor: &LoadedCompetitor,
        profile: &ProfileMapping,
        pinned_cores: &[u32],
        page_cache: PageCacheMode,
        startup_timeout: Duration,
    ) -> Result<Self, AdapterError> {
        let mut child = spawn_warm_child(backend, competitor, profile, page_cache)?;
        let root_pid = child.id();

        if !pinned_cores.is_empty() {
            apply_warm_cpu_affinity(root_pid, &child, pinned_cores);
        }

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
        let (rx, reader_thread) = spawn_stdout_reader(&competitor.manifest.name, stdout)?;

        let mut session = Self {
            competitor_name: competitor.manifest.name.clone(),
            child,
            stdin,
            lines_rx: rx,
            reader_thread: Some(reader_thread),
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
                self.join_reader();
                return self.surviving_members();
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        self.force_kill()
    }

    fn join_reader(&mut self) {
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }

    fn surviving_members(&self) -> u32 {
        #[cfg(windows)]
        {
            count_surviving_windows_job_members(self.job_handle)
        }
        #[cfg(not(windows))]
        {
            count_surviving_pgroup_members(self.root_pid)
        }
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
        self.join_reader();
        self.surviving_members()
    }
}

impl Drop for WarmAdapterSession {
    fn drop(&mut self) {
        if !self.closed {
            let _ = self.force_kill();
        }
        self.join_reader();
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

fn resolve_competitor_run_command(
    competitor: &LoadedCompetitor,
    profile: &ProfileMapping,
) -> Result<(TargetOs, PathBuf, Vec<String>), AdapterError> {
    let os = TargetOs::current();
    let mut argv = competitor.manifest.run_cmd.resolve_argv_with_allocator(
        os,
        &competitor.dir,
        &competitor.workspace_root,
        &profile.allocator,
    );
    if argv.is_empty() {
        return Err(AdapterError::Protocol {
            competitor: competitor.manifest.name.clone(),
            detail: format!("run_cmd is empty for OS `{}`", os.label()),
        });
    }
    let program = resolve_command_program(&argv[0], &competitor.manifest.name)?;
    let cli_flags: Vec<String> = argv.drain(1..).collect();
    Ok((os, program, cli_flags))
}

fn spawn_warm_child(
    backend: &dyn HostBackend,
    competitor: &LoadedCompetitor,
    profile: &ProfileMapping,
    page_cache: PageCacheMode,
) -> Result<Child, AdapterError> {
    let (os, program, mut cli_flags) = resolve_competitor_run_command(competitor, profile)?;
    backend.prepare_page_cache(&program, page_cache)?;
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

type StdoutReader = (
    Receiver<Result<String, String>>,
    std::thread::JoinHandle<()>,
);

fn spawn_stdout_reader(
    competitor_name: &str,
    stdout: std::process::ChildStdout,
) -> Result<StdoutReader, AdapterError> {
    let (tx, rx) = mpsc::sync_channel::<Result<String, String>>(64);
    let reader_thread = std::thread::Builder::new()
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
    Ok((rx, reader_thread))
}

fn build_warm_usage(
    cpu_before: CpuUsage,
    cpu_after: CpuUsage,
    peak_memory_bytes: u64,
    ram_gb_seconds: f64,
    memory_samples: u64,
    wall_seconds: f64,
) -> ProcessTreeUsage {
    let peak_metric = if memory_samples > 0 || peak_memory_bytes > 0 {
        Metric::Measured(peak_memory_bytes)
    } else {
        Metric::Missing(MissingReason::NoSamplesCollected)
    };
    let ram_metric = if memory_samples > 0 {
        Metric::Measured(ram_gb_seconds)
    } else {
        Metric::Missing(MissingReason::NoSamplesCollected)
    };
    ProcessTreeUsage {
        cpu: Metric::Measured(CpuUsage {
            user_seconds: (cpu_after.user_seconds - cpu_before.user_seconds).max(0.0),
            system_seconds: (cpu_after.system_seconds - cpu_before.system_seconds).max(0.0),
        }),
        peak_memory_bytes: peak_metric,
        ram_gb_seconds: ram_metric,
        memory_samples,
        memory_sample: MemorySample::not_applicable(),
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
            cpu: Metric::Missing(MissingReason::NoSamplesCollected),
            peak_memory_bytes: if memory_samples > 0 || peak_memory_bytes > 0 {
                Metric::Measured(peak_memory_bytes)
            } else {
                Metric::Missing(MissingReason::NoSamplesCollected)
            },
            ram_gb_seconds: if memory_samples > 0 {
                Metric::Measured(ram_gb_seconds)
            } else {
                Metric::Missing(MissingReason::NoSamplesCollected)
            },
            memory_samples,
            memory_sample: MemorySample::not_applicable(),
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
            peak_memory_bytes: if memory_samples > 0 || peak_memory_bytes > 0 {
                Metric::Measured(peak_memory_bytes)
            } else {
                Metric::Missing(MissingReason::NoSamplesCollected)
            },
            ram_gb_seconds: if memory_samples > 0 {
                Metric::Measured(ram_gb_seconds)
            } else {
                Metric::Missing(MissingReason::NoSamplesCollected)
            },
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

#[cfg(target_os = "macos")]
fn count_surviving_pgroup_members(pgid: u32) -> u32 {
    let Ok(out) = Command::new("ps")
        .args(["-g", &pgid.to_string(), "-o", "pid="])
        .output()
    else {
        return 0;
    };
    if !out.status.success() {
        return 0;
    }
    u32::try_from(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count(),
    )
    .unwrap_or(u32::MAX)
}

#[cfg(target_os = "macos")]
fn sample_tree_rss_bytes(pgid: u32) -> u64 {
    let Ok(out) = Command::new("ps")
        .args(["-g", &pgid.to_string(), "-o", "rss="])
        .output()
    else {
        return 0;
    };
    if !out.status.success() {
        return 0;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.trim().parse::<u64>().ok())
        .fold(0_u64, |acc, kb| acc.saturating_add(kb.saturating_mul(1024)))
}

#[cfg(target_os = "macos")]
fn sample_tree_cpu_seconds(pgid: u32) -> CpuUsage {
    let Ok(out) = Command::new("ps")
        .args(["-g", &pgid.to_string(), "-o", "time="])
        .output()
    else {
        return CpuUsage::default();
    };
    if !out.status.success() {
        return CpuUsage::default();
    }
    let mut total_secs = 0.0_f64;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(':').collect();
        let secs = match parts.as_slice() {
            [m, s] => m.parse::<f64>().unwrap_or(0.0) * 60.0 + s.parse::<f64>().unwrap_or(0.0),
            [h, m, s] => {
                h.parse::<f64>().unwrap_or(0.0) * 3600.0
                    + m.parse::<f64>().unwrap_or(0.0) * 60.0
                    + s.parse::<f64>().unwrap_or(0.0)
            }
            _ => 0.0,
        };
        total_secs += secs;
    }
    CpuUsage {
        user_seconds: total_secs,
        system_seconds: 0.0,
    }
}

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "queries Win32 Job Object active process count for surviving-member check"
)]
fn count_surviving_windows_job_members(job_handle: isize) -> u32 {
    use windows_sys::Win32::System::JobObjects::{
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
        QueryInformationJobObject,
    };
    if job_handle == 0 {
        return 0;
    }
    // SAFETY: `JOBOBJECT_BASIC_ACCOUNTING_INFORMATION` is a plain C POD struct where all-zero is valid.
    let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `job_handle` is a valid Win32 Job Object handle owned by `WarmAdapterSession`, and
    // `&raw mut info` points to a properly sized output buffer.
    let ok = unsafe {
        QueryInformationJobObject(
            job_handle as *mut std::ffi::c_void,
            JobObjectBasicAccountingInformation,
            (&raw mut info).cast(),
            u32::try_from(std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>())
                .unwrap_or(u32::MAX),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 { 0 } else { info.ActiveProcesses }
}

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "queries Win32 process working set via OpenProcess + K32GetProcessMemoryInfo"
)]
fn sample_tree_rss_bytes(pid: u32) -> u64 {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
    };
    // SAFETY: `OpenProcess` is a standard Win32 FFI call returning a handle or null on failure.
    let handle =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid) };
    if handle.is_null() {
        return 0;
    }
    // SAFETY: `PROCESS_MEMORY_COUNTERS` is a plain C POD struct where all-zero is valid.
    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    let cb = u32::try_from(std::mem::size_of::<PROCESS_MEMORY_COUNTERS>()).unwrap_or(u32::MAX);
    counters.cb = cb;
    // SAFETY: `handle` is non-null from `OpenProcess` and `counters` is a valid output buffer of size `cb`.
    let ok = unsafe { K32GetProcessMemoryInfo(handle, &raw mut counters, cb) };
    // SAFETY: `handle` was successfully opened above and is closed exactly once here.
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        0
    } else {
        counters.WorkingSetSize as u64
    }
}

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "queries Win32 process CPU times via OpenProcess + GetProcessTimes"
)]
#[expect(
    clippy::cast_precision_loss,
    reason = "100ns FILETIME ticks converted to seconds fit cleanly in f64"
)]
fn sample_tree_cpu_seconds(pid: u32) -> CpuUsage {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: `OpenProcess` is a standard Win32 FFI call returning a handle or null on failure.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return CpuUsage::default();
    }
    // SAFETY: `FILETIME` is a plain C POD struct where all-zero is valid.
    let (mut creation, mut exit, mut kernel, mut user): (FILETIME, FILETIME, FILETIME, FILETIME) =
        unsafe { std::mem::zeroed() };
    // SAFETY: `handle` is non-null and all four `FILETIME` output pointers are valid stack locals.
    let ok = unsafe {
        GetProcessTimes(
            handle,
            &raw mut creation,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        )
    };
    // SAFETY: `handle` was opened above and is closed exactly once here.
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        return CpuUsage::default();
    }
    let to_secs = |ft: FILETIME| -> f64 {
        let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
        ticks as f64 / 10_000_000.0
    };
    CpuUsage {
        user_seconds: to_secs(user),
        system_seconds: to_secs(kernel),
    }
}

#[cfg(target_os = "linux")]
#[expect(
    unsafe_code,
    reason = "pins warm adapter child to requested CPU cores via libc::sched_setaffinity"
)]
fn apply_warm_cpu_affinity(pid: u32, _child: &Child, pinned_cores: &[u32]) {
    // SAFETY: `cpu_set_t` is a POD C bitset; `CPU_ZERO`/`CPU_SET` initialize it before `sched_setaffinity`.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        for &core in pinned_cores {
            if let Ok(idx) = usize::try_from(core)
                && idx < libc::CPU_SETSIZE as usize
            {
                libc::CPU_SET(idx, &mut set);
            }
        }
        let _ = libc::sched_setaffinity(
            libc::pid_t::try_from(pid).unwrap_or(0),
            std::mem::size_of::<libc::cpu_set_t>(),
            &raw const set,
        );
    }
}

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "pins warm adapter child to requested CPU cores via SetProcessAffinityMask"
)]
fn apply_warm_cpu_affinity(_pid: u32, child: &Child, pinned_cores: &[u32]) {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::System::Threading::SetProcessAffinityMask;
    let mut mask = 0usize;
    for &core in pinned_cores {
        if (core as usize) < usize::BITS as usize {
            mask |= 1usize << core;
        }
    }
    if mask != 0 {
        // SAFETY: `child.as_raw_handle()` is a live Win32 process handle owned by `Child`.
        unsafe {
            let _ = SetProcessAffinityMask(child.as_raw_handle().cast(), mask);
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn apply_warm_cpu_affinity(_pid: u32, _child: &Child, _pinned_cores: &[u32]) {}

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

    // SAFETY: Passing null security attributes and null name creates an unnamed Win32 Job Object.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(AdapterError::Io {
            context: "CreateJobObjectW for warm adapter".to_owned(),
            source: std::io::Error::last_os_error(),
        });
    }
    // SAFETY: `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` is a plain C POD struct where all-zero is valid.
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `job` is a valid non-null handle from `CreateJobObjectW` and `&raw const info` has exact size.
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
        // SAFETY: `job` is a valid handle owned exclusively by this function and closed once on error.
        unsafe { CloseHandle(job) };
        return Err(AdapterError::Io {
            context: "SetInformationJobObject for warm adapter".to_owned(),
            source: err,
        });
    }
    // SAFETY: `job` is a valid Job Object handle and `child.as_raw_handle()` is a live process handle.
    let assign_ok = unsafe { AssignProcessToJobObject(job, child.as_raw_handle().cast()) };
    if assign_ok == 0 {
        let err = std::io::Error::last_os_error();
        // SAFETY: `job` is a valid handle owned exclusively by this function and closed once on error.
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
        // SAFETY: `job_handle` is a valid Win32 Job Object handle created by `attach_windows_kill_on_close_job`.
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
        // SAFETY: `job_handle` is closed exactly once during `WarmAdapterSession::drop`.
        unsafe {
            let _ = CloseHandle(job_handle as *mut std::ffi::c_void);
        }
    }
}
