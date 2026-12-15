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

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read as _, Write as _};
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
use crate::container_pod::{ContainerPodEvidence, merge_pod_evidence_into_usage};
use crate::types::{
    CommandSpec, ExecutionClass, HostError, PageCacheMode, ProcessTreeUsage,
    RenderedLifetimeEvidence, RenderedPageEvidence, RunTermination,
};

/// Wire protocol version for symmetric `warm` NDJSON sessions.
pub const WARM_PROTOCOL_VERSION: u32 = 1;

/// Maximum bytes retained from a warm adapter's stderr stream for failure diagnostics.
const WARM_STDERR_TAIL_LIMIT_BYTES: usize = 16 * 1024;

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

pub use crate::types::DeliveryTiming;

/// One fetched or extracted page reported by an adapter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
    /// Materialized consumer format (`"text"`, `"markdown"`, `"fields"`, etc.) when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Independently verified structured fields for the `handled` scenario (`#4777`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<BTreeMap<String, Value>>,
    /// Script-execution marker read from the rendered DOM (including leaves; `#4778`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_marker: Option<String>,
    /// Per-page rendered identity, viewport, and sandbox evidence (`#4778`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendered_page: Option<RenderedPageEvidence>,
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
    /// Detailed per-page records for `same_work`, `handled`, and extraction scoring.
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
    /// Optional delivery timing milestones through mandatory close (`#4775`, `#4776`, `#4777`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_timing: Option<DeliveryTiming>,
    /// Number of client handler callbacks invoked in the `handled` scenario (`#4777`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler_calls: Option<u64>,
    /// Handled reader mode (`"read"` for `#2857` `page.read`, `"getters"` reserved for `#2859`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handled_mode: Option<String>,
    /// Auditable process, engine, browser, cache, and identity lifetime evidence (`#4778`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendered_lifetime: Option<RenderedLifetimeEvidence>,
    /// Structured container pod evidence emitted by container-only HTTP scaffolds (`#4672`, `#4744`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_pod: Option<ContainerPodEvidence>,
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
        result: Box<AdapterTrialOutput>,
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
    let (exec, _pod) = run_cold_trial_with_pod_evidence(
        backend,
        competitor,
        profile,
        spec,
        page_cache,
        pinned_cores,
    )?;
    Ok(exec)
}

/// Executes a single `cold` trial and also returns any out-of-process
/// [`ContainerPodEvidence`] emitted alongside the adapter JSON output (`#4672`, `#4744`).
///
/// When `container_pod` evidence is present, its `sum(PSS)` and monotonic CPU
/// usage are merged into the returned [`AdapterTrialExecution::usage`].
///
/// # Errors
///
/// Returns [`AdapterError`] if staging files, resolving the executable, or invoking
/// `HostBackend::run_workload` fails.
pub fn run_cold_trial_with_pod_evidence(
    backend: &dyn HostBackend,
    competitor: &LoadedCompetitor,
    profile: &ProfileMapping,
    spec: &AdapterTrialSpec,
    page_cache: PageCacheMode,
    pinned_cores: &[u32],
) -> Result<(AdapterTrialExecution, Option<ContainerPodEvidence>), AdapterError> {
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

    let (output, pod_evidence, diagnostic) = if out_path.is_file() {
        match std::fs::read_to_string(&out_path) {
            Ok(raw) => match serde_json::from_str::<AdapterTrialOutput>(&raw) {
                Ok(parsed) => {
                    let pod_ev = parsed.container_pod.clone();
                    (Some(parsed), pod_ev, None)
                }
                Err(err) => (
                    None,
                    None,
                    Some(format!("invalid JSON in cold adapter output: {err}")),
                ),
            },
            Err(err) => (
                None,
                None,
                Some(format!("failed reading cold output file: {err}")),
            ),
        }
    } else {
        (
            None,
            None,
            Some(format!(
                "cold adapter did not write `--out` file (termination={:?})",
                run.termination
            )),
        )
    };

    let usage = match &pod_evidence {
        Some(pod_ev) => merge_pod_evidence_into_usage(run.usage, pod_ev),
        None => run.usage,
    };

    Ok((
        AdapterTrialExecution {
            lifecycle: LifecycleKind::Cold,
            termination: run.termination,
            usage,
            surviving_children: run.surviving_children,
            output,
            diagnostic,
        },
        pod_evidence,
    ))
}

/// Persistent symmetric `warm` NDJSON session (`run_cmd --warm`) with OS-native
/// process-tree containment (Linux rootless `cgroup v2` scopes, macOS recursive
/// `proc_listchildpids` + `proc_pid_rusage`, Windows Job Objects) and atomic
/// whole-tree teardown (#4719).
pub struct WarmAdapterSession {
    competitor_name: String,
    child: Child,
    stdin: Option<ChildStdin>,
    lines_rx: Receiver<Result<String, String>>,
    reader_thread: Option<std::thread::JoinHandle<()>>,
    stderr_thread: Option<std::thread::JoinHandle<String>>,
    stderr_tail: String,
    root_pid: u32,
    pinned_cores: Vec<u32>,
    containment: WarmContainment,
    is_container_scaffold: bool,
    closed: bool,
}

impl WarmAdapterSession {
    /// Starts a `warm` adapter process conditioned via `backend` (page cache
    /// and CPU affinity) under [`ExecutionClass::DevIsolated`] fallback rules
    /// and waits for the `ready` NDJSON handshake.
    ///
    /// Prefer [`Self::start_with_class`] whenever the caller has an explicit
    /// [`ExecutionClass`] (`strict-exclusive` vs `dev-isolated`).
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
        Self::start_with_class(
            backend,
            competitor,
            profile,
            pinned_cores,
            page_cache,
            startup_timeout,
            ExecutionClass::DevIsolated,
        )
    }

    /// Starts a `warm` adapter process inside persistent OS process-tree
    /// containment enforcing `execution_class`:
    ///
    /// - On Linux: rootless `systemd-run --user --scope` `cgroup v2` unit; if
    ///   unavailable, fails closed with [`HostError::UnsupportedOnOs`] under
    ///   [`ExecutionClass::StrictExclusive`] and falls back to recursive
    ///   `/proc/<pid>/task/*/children` traversal (`Metric::Partial`, never
    ///   `pgid`-filtered) under [`ExecutionClass::DevIsolated`].
    /// - On macOS: recursive `proc_listchildpids` + simultaneous
    ///   `proc_pid_rusage` (`ri_phys_footprint`).
    /// - On Windows: Win32 Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`,
    ///   optional hard affinity, and descendant working-set walks.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError`] if containment is unsupported for
    /// `execution_class`, spawning fails, or the `ready` handshake fails.
    pub fn start_with_class(
        backend: &dyn HostBackend,
        competitor: &LoadedCompetitor,
        profile: &ProfileMapping,
        pinned_cores: &[u32],
        page_cache: PageCacheMode,
        startup_timeout: Duration,
        execution_class: ExecutionClass,
    ) -> Result<Self, AdapterError> {
        let (mut child, containment) = spawn_warm_contained(
            backend,
            competitor,
            profile,
            pinned_cores,
            page_cache,
            execution_class,
        )?;
        let root_pid = child.id();

        let stdin = child.stdin.take();
        let stderr_thread =
            spawn_stderr_tail_drainer(&competitor.manifest.name, child.stderr.take());
        let Some(stdout) = child.stdout.take() else {
            let mut containment = containment;
            containment.terminate_all(root_pid, &mut child);
            let captured = stderr_thread
                .and_then(|handle| handle.join().ok())
                .unwrap_or_default();
            return Err(AdapterError::Protocol {
                competitor: competitor.manifest.name.clone(),
                detail: append_stderr_tail_to_detail(
                    "warm adapter stdout pipe unavailable".to_owned(),
                    &captured,
                ),
            });
        };
        let (rx, reader_thread) = spawn_stdout_reader(&competitor.manifest.name, stdout)?;

        let mut session = Self {
            competitor_name: competitor.manifest.name.clone(),
            child,
            stdin,
            lines_rx: rx,
            reader_thread: Some(reader_thread),
            stderr_thread,
            stderr_tail: String::new(),
            root_pid,
            pinned_cores: pinned_cores.to_vec(),
            containment,
            is_container_scaffold: competitor.manifest.container.is_some(),
            closed: false,
        };

        match session.recv_message(startup_timeout) {
            Ok(WarmMessageOut::Ready { protocol, .. }) if protocol == WARM_PROTOCOL_VERSION => {
                if let Err(err) = session
                    .containment
                    .finalize_after_ready(root_pid, execution_class)
                {
                    let _ = session.force_kill();
                    return Err(err);
                }
                Ok(session)
            }
            Ok(other) => {
                let _ = session.force_kill();
                Err(AdapterError::Protocol {
                    competitor: competitor.manifest.name.clone(),
                    detail: session.append_stderr_tail(format!(
                        "expected `ready` handshake (protocol={WARM_PROTOCOL_VERSION}), got {other:?}"
                    )),
                })
            }
            Err(AdapterError::Protocol { competitor, detail }) => {
                let _ = session.force_kill();
                Err(AdapterError::Protocol {
                    competitor,
                    detail: session.append_stderr_tail(detail),
                })
            }
            Err(err) => {
                let _ = session.force_kill();
                Err(err)
            }
        }
    }

    /// Returns the CPU core indices pinned onto this warm adapter session (empty when unpinned).
    #[must_use]
    pub fn pinned_cores(&self) -> &[u32] {
        &self.pinned_cores
    }

    /// Sends one `run` trial to the warm session and waits for the matching `done`
    /// message, collecting whole-tree resource deltas, refreshing the sliding
    /// mid-block external PSI baseline on `>=2.5s` intervals, and atomically
    /// killing the process tree on timeout.
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError`] if writing to stdin fails.
    pub fn run_trial(
        &mut self,
        backend: &dyn HostBackend,
        attempt_id: &str,
        spec: &AdapterTrialSpec,
    ) -> Result<AdapterTrialExecution, AdapterError> {
        let (exec, _pod) = self.run_trial_with_pod_evidence(backend, attempt_id, spec)?;
        Ok(exec)
    }

    /// Sends one `run` trial to the warm session and also returns any
    /// out-of-process [`ContainerPodEvidence`] emitted alongside the adapter
    /// JSON output (`#4672`, `#4744`).
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError`] if writing to stdin fails.
    pub fn run_trial_with_pod_evidence(
        &mut self,
        backend: &dyn HostBackend,
        attempt_id: &str,
        spec: &AdapterTrialSpec,
    ) -> Result<(AdapterTrialExecution, Option<ContainerPodEvidence>), AdapterError> {
        let mut sampler = self.containment.begin_trial(self.root_pid);

        let msg = WarmMessageIn::Run {
            id: attempt_id.to_owned(),
            spec: spec.clone(),
        };
        self.send_message(&msg)?;

        let started = Instant::now();
        let deadline = started + Duration::from_millis(spec.timeout_ms.max(1_000));
        let mut last_tick = started;
        let mut last_psi_refresh = started;

        loop {
            let now = Instant::now();
            if now >= deadline {
                let survivors = self.force_kill_recording(Some(backend));
                let usage = sampler.finish_without_cpu(started.elapsed().as_secs_f64());
                return Ok((
                    warm_timeout_execution(attempt_id, spec.timeout_ms, usage, survivors),
                    None,
                ));
            }
            let slice = Duration::from_millis(15).min(deadline.saturating_duration_since(now));
            match self.lines_rx.recv_timeout(slice) {
                Ok(Ok(raw_line)) => {
                    let wall_seconds = started.elapsed().as_secs_f64();
                    let dt = Instant::now()
                        .saturating_duration_since(last_tick)
                        .as_secs_f64();
                    self.containment
                        .sample_tick(self.root_pid, &mut sampler, dt);
                    self.containment.flush_exited_container_psi(backend);
                    let usage = self
                        .containment
                        .finish_trial(self.root_pid, sampler, wall_seconds);
                    return Ok(decode_warm_done_line_with_pod(attempt_id, &raw_line, usage));
                }
                Ok(Err(io_err)) => {
                    let survivors = self.force_kill_recording(Some(backend));
                    let usage = sampler.finish_without_cpu(started.elapsed().as_secs_f64());
                    return Ok((
                        warm_pipe_failure(
                            usage,
                            survivors,
                            self.append_stderr_tail(format!("warm stdout read error: {io_err}")),
                        ),
                        None,
                    ));
                }
                Err(RecvTimeoutError::Timeout) => {
                    let tick = Instant::now();
                    let dt = tick.saturating_duration_since(last_tick).as_secs_f64();
                    last_tick = tick;
                    self.containment
                        .sample_tick(self.root_pid, &mut sampler, dt);
                    if tick.saturating_duration_since(last_psi_refresh)
                        >= crate::platform::linux::BASELINE_ADVANCE_MIN_INTERVAL
                    {
                        last_psi_refresh = tick;
                        self.containment.flush_exited_container_psi(backend);
                        backend.refresh_mid_block_baseline();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let survivors = self.force_kill_recording(Some(backend));
                    let usage = sampler.finish_without_cpu(started.elapsed().as_secs_f64());
                    return Ok((
                        warm_pipe_failure(
                            usage,
                            survivors,
                            self.append_stderr_tail(
                                "warm adapter closed stdout before replying with `done`".to_owned(),
                            ),
                        ),
                        None,
                    ));
                }
            }
        }
    }

    /// Gracefully closes the warm session (`quit` message), detects any leaked
    /// descendants surviving graceful shutdown, terminates all residual
    /// processes cleanly via `cgroup.kill` (or OS-equivalent), and returns the
    /// leaked/surviving-child count (`0` expected on clean shutdown).
    #[must_use]
    pub fn close(mut self) -> u32 {
        if self.closed {
            return 0;
        }
        // Snapshot live members before quit so reparented leaks remain visible
        // even on non-cgroup platforms.
        self.containment.record_live_pids(self.root_pid);

        let _ = self.send_message(&WarmMessageIn::Quit);
        self.stdin.take();

        let grace = if self.is_container_scaffold {
            Duration::from_secs(15)
        } else {
            Duration::from_secs(2)
        };
        let grace_deadline = Instant::now() + grace;
        while Instant::now() < grace_deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                self.closed = true;
                self.join_reader();
                // Allow concurrently exiting well-behaved children a brief settle window
                // before flagging leaked descendants.
                let settle = Instant::now() + Duration::from_millis(80);
                let mut leaked = self.containment.count_surviving_descendants(self.root_pid);
                while leaked > 0 && Instant::now() < settle {
                    std::thread::sleep(Duration::from_millis(10));
                    leaked = self.containment.count_surviving_descendants(self.root_pid);
                }
                if leaked > 0 {
                    let post_kill = self.containment.terminate_residuals(self.root_pid);
                    return leaked.max(post_kill);
                }
                return 0;
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        // Root ignored graceful `quit` past the grace deadline: count live members,
        // kill the whole containment scope, and report non-zero survivors.
        let pre_kill = self
            .containment
            .count_all_live_members(self.root_pid)
            .max(1);
        let post_kill = self.force_kill();
        pre_kill.max(post_kill)
    }

    fn join_reader(&mut self) {
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take()
            && let Ok(tail) = handle.join()
        {
            self.stderr_tail = tail;
        }
    }

    fn append_stderr_tail(&self, detail: String) -> String {
        append_stderr_tail_to_detail(detail, &self.stderr_tail)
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
        self.force_kill_recording(None)
    }

    fn force_kill_recording(&mut self, backend: Option<&dyn HostBackend>) -> u32 {
        if self.closed {
            return 0;
        }
        self.stdin.take();
        self.containment.record_live_pids(self.root_pid);
        self.containment.sample_psi_totals();
        let survivors = self
            .containment
            .terminate_all(self.root_pid, &mut self.child);
        self.containment.sample_psi_totals();
        if let Some(backend) = backend {
            self.containment.report_all_completed_psi(backend);
        }
        self.closed = true;
        self.join_reader();
        survivors
    }
}

impl Drop for WarmAdapterSession {
    fn drop(&mut self) {
        if !self.closed {
            let _ = self.force_kill();
        }
        self.join_reader();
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

struct ResolvedWarmCommand {
    program: PathBuf,
    cli_flags: Vec<String>,
    cwd: PathBuf,
    env: BTreeMap<String, String>,
}

fn prepare_warm_command(
    backend: &dyn HostBackend,
    competitor: &LoadedCompetitor,
    profile: &ProfileMapping,
    page_cache: PageCacheMode,
) -> Result<ResolvedWarmCommand, AdapterError> {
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

    Ok(ResolvedWarmCommand {
        program,
        cli_flags,
        cwd,
        env,
    })
}

fn push_bounded_tail(ring: &mut VecDeque<u8>, chunk: &[u8]) {
    if chunk.is_empty() {
        return;
    }
    if chunk.len() >= WARM_STDERR_TAIL_LIMIT_BYTES {
        ring.clear();
        let start = chunk.len() - WARM_STDERR_TAIL_LIMIT_BYTES;
        ring.extend(&chunk[start..]);
        return;
    }
    let excess = (ring.len() + chunk.len()).saturating_sub(WARM_STDERR_TAIL_LIMIT_BYTES);
    if excess > 0 {
        ring.drain(..excess);
    }
    ring.extend(chunk);
}

fn append_stderr_tail_to_detail(detail: String, captured: &str) -> String {
    if captured.is_empty() {
        detail
    } else {
        format!("{detail}; stderr tail: {captured}")
    }
}

fn spawn_stderr_tail_drainer(
    competitor_name: &str,
    stderr: Option<std::process::ChildStderr>,
) -> Option<std::thread::JoinHandle<String>> {
    let mut pipe = stderr?;
    std::thread::Builder::new()
        .name(format!("bench-warm-stderr-{competitor_name}"))
        .spawn(move || {
            let mut ring = VecDeque::new();
            let mut buf = [0_u8; 4096];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => push_bounded_tail(&mut ring, &buf[..n]),
                }
            }
            if ring.is_empty() {
                return String::new();
            }
            let (head, tail) = ring.as_slices();
            let mut out = Vec::with_capacity(head.len() + tail.len());
            out.extend_from_slice(head);
            out.extend_from_slice(tail);
            String::from_utf8_lossy(&out).trim().to_owned()
        })
        .ok()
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

fn decode_warm_done_line_with_pod(
    attempt_id: &str,
    raw_line: &str,
    usage: ProcessTreeUsage,
) -> (AdapterTrialExecution, Option<ContainerPodEvidence>) {
    match serde_json::from_str::<WarmMessageOut>(raw_line) {
        Ok(WarmMessageOut::Done { id, result }) if id == attempt_id => {
            let pod_evidence = result.container_pod.clone();
            let merged_usage = match &pod_evidence {
                Some(pod_ev) => merge_pod_evidence_into_usage(usage, pod_ev),
                None => usage,
            };
            (
                AdapterTrialExecution {
                    lifecycle: LifecycleKind::Warm,
                    termination: RunTermination::Exited { code: Some(0) },
                    usage: merged_usage,
                    surviving_children: 0,
                    output: Some(*result),
                    diagnostic: None,
                },
                pod_evidence,
            )
        }
        Ok(WarmMessageOut::Done { id, .. }) => (
            AdapterTrialExecution {
                lifecycle: LifecycleKind::Warm,
                termination: RunTermination::Exited { code: Some(1) },
                usage,
                surviving_children: 0,
                output: None,
                diagnostic: Some(format!(
                    "warm protocol id mismatch: expected `{attempt_id}`, got `{id}`"
                )),
            },
            None,
        ),
        Ok(WarmMessageOut::Error { message, .. }) => (
            AdapterTrialExecution {
                lifecycle: LifecycleKind::Warm,
                termination: RunTermination::Exited { code: Some(1) },
                usage,
                surviving_children: 0,
                output: None,
                diagnostic: Some(format!("warm adapter error: {message}")),
            },
            None,
        ),
        Ok(other) => (
            AdapterTrialExecution {
                lifecycle: LifecycleKind::Warm,
                termination: RunTermination::Exited { code: Some(1) },
                usage,
                surviving_children: 0,
                output: None,
                diagnostic: Some(format!(
                    "unexpected warm message while awaiting `done`: {other:?}"
                )),
            },
            None,
        ),
        Err(err) => (
            AdapterTrialExecution {
                lifecycle: LifecycleKind::Warm,
                termination: RunTermination::Exited { code: Some(1) },
                usage,
                surviving_children: 0,
                output: None,
                diagnostic: Some(format!("malformed warm NDJSON line `{raw_line}`: {err}")),
            },
            None,
        ),
    }
}

fn warm_timeout_execution(
    attempt_id: &str,
    timeout_ms: u64,
    usage: ProcessTreeUsage,
    surviving_children: u32,
) -> AdapterTrialExecution {
    AdapterTrialExecution {
        lifecycle: LifecycleKind::Warm,
        termination: RunTermination::TimedOut,
        usage,
        surviving_children,
        output: None,
        diagnostic: Some(format!(
            "warm trial `{attempt_id}` timed out after {timeout_ms}ms; process tree killed"
        )),
    }
}

fn warm_pipe_failure(
    usage: ProcessTreeUsage,
    surviving_children: u32,
    diagnostic: String,
) -> AdapterTrialExecution {
    AdapterTrialExecution {
        lifecycle: LifecycleKind::Warm,
        termination: RunTermination::Exited { code: None },
        usage,
        surviving_children,
        output: None,
        diagnostic: Some(diagnostic),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn poll_until_settled<T>(
    state: &mut T,
    mut kill_pass: impl FnMut(&mut T),
    count_alive: impl Fn(&T) -> u32,
) -> u32 {
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        let alive = count_alive(state);
        if alive == 0 || Instant::now() >= deadline {
            return alive;
        }
        kill_pass(state);
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl WarmContainment {
    fn terminate_residuals(&mut self, root_pid: u32) -> u32 {
        self.send_kills(root_pid);
        poll_until_settled(
            self,
            |this| this.send_kills(root_pid),
            |this| this.count_surviving_descendants(root_pid),
        )
    }

    fn terminate_all(&mut self, root_pid: u32, child: &mut Child) -> u32 {
        self.send_kills(root_pid);
        let _ = child.kill();
        let _ = child.wait();
        poll_until_settled(
            self,
            |this| this.send_kills(root_pid),
            |this| this.count_all_live_members(root_pid),
        )
    }
}

#[cfg(target_os = "linux")]
mod os_warm {
    use std::cell::Cell;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use super::{AdapterError, ResolvedWarmCommand, prepare_warm_command};
    use crate::backend::HostBackend;
    use crate::competitor::{LoadedCompetitor, ProfileMapping};
    use crate::platform::accumulate_ram_gb_seconds;
    use crate::platform::linux::{
        CgroupCpuStat, ConmonContainerTracker, ProcPidCpuTicks, collect_proc_descendants,
        discover_scope_cgroup, format_allowed_cpus, is_pid_alive_not_zombie, kill_cgroup_unit,
        proc_ticks_delta_to_cpu_usage, read_cgroup_cpu_stat, read_cgroup_memory_peak_bytes,
        read_cgroup_pids, read_cgroup_psi_totals, read_cgroup_working_set_bytes,
        sample_pids_cpu_ticks, sample_pids_smaps, send_sigkill, send_sigkill_pgroup,
    };
    use crate::types::{
        CpuUsage, ExecutionClass, HostError, MemorySample, Metric, MissingReason,
        OptionalCapabilityState, PageCacheMode, ProcessTreeUsage,
    };

    thread_local! {
        static WARM_UNIT_SEQ: Cell<u64> = const { Cell::new(0) };
    }

    fn next_warm_unit_seq() -> u64 {
        WARM_UNIT_SEQ.with(|seq| {
            let next = seq.get().wrapping_add(1);
            seq.set(next);
            next
        })
    }

    pub(super) enum WarmContainment {
        CgroupV2 {
            unit_name: String,
            cgroup_dir: Option<PathBuf>,
            seen_pids: BTreeSet<u32>,
            max_cpu_psi_total: u64,
            max_io_psi_total: u64,
            conmon_containers: ConmonContainerTracker,
        },
        ProcFallback {
            partial_reason: String,
            seen_pids: BTreeSet<u32>,
        },
    }

    #[derive(Default)]
    pub(super) struct WarmTrialSampler {
        partial_reason: Option<String>,
        has_cgroup: bool,
        cpu_before: Option<CgroupCpuStat>,
        proc_cpu_before: BTreeMap<u32, ProcPidCpuTicks>,
        proc_cpu_latest: BTreeMap<u32, ProcPidCpuTicks>,
        peak_working_set_bytes: Option<u64>,
        cgroup_peak_bytes: Option<u64>,
        peak_pss_bytes: Option<u64>,
        peak_uss_bytes: Option<u64>,
        peak_anon_bytes: Option<u64>,
        smaps_denied: bool,
        smaps_partial_reason: Option<String>,
        ram_gb_seconds: f64,
        memory_samples: u64,
        max_processes: u32,
    }

    impl WarmTrialSampler {
        pub(super) fn finish_without_cpu(self, wall_seconds: f64) -> ProcessTreeUsage {
            self.into_usage(
                Metric::Missing(MissingReason::NoSamplesCollected {}),
                wall_seconds,
            )
        }

        fn into_usage(self, cpu: Metric<CpuUsage>, wall_seconds: f64) -> ProcessTreeUsage {
            let tag_u64 = |v: u64| -> Metric<u64> {
                match &self.partial_reason {
                    Some(reason) => Metric::Partial {
                        value: v,
                        reason: reason.clone(),
                    },
                    None => Metric::Measured(v),
                }
            };
            let wrap_smaps =
                |val: Option<u64>| match (val, &self.partial_reason, &self.smaps_partial_reason) {
                    (Some(v), Some(reason), _) | (Some(v), None, Some(reason)) => Metric::Partial {
                        value: v,
                        reason: reason.clone(),
                    },
                    (Some(v), None, None) => Metric::Measured(v),
                    (None, _, _) if self.smaps_denied => Metric::Denied,
                    (None, _, _) => Metric::Missing(MissingReason::NoSamplesCollected {}),
                };
            let cgroup_metric = |val: Option<u64>| {
                if self.has_cgroup {
                    val.map_or(
                        Metric::Missing(MissingReason::NoSamplesCollected {}),
                        Metric::Measured,
                    )
                } else {
                    Metric::Unsupported
                }
            };

            let peak_opt = match (self.peak_working_set_bytes, self.peak_pss_bytes) {
                (Some(ws), Some(pss)) => Some(ws.max(pss)),
                (Some(v), None) | (None, Some(v)) => Some(v),
                (None, None) => self.cgroup_peak_bytes,
            };
            let peak_memory_bytes = peak_opt.map_or(
                if self.smaps_denied && !self.has_cgroup {
                    Metric::Denied
                } else {
                    Metric::Missing(MissingReason::NoSamplesCollected {})
                },
                tag_u64,
            );
            let ram_gb_seconds = if self.memory_samples > 0 {
                match &self.partial_reason {
                    Some(reason) => Metric::Partial {
                        value: self.ram_gb_seconds,
                        reason: reason.clone(),
                    },
                    None => Metric::Measured(self.ram_gb_seconds),
                }
            } else if self.smaps_denied && !self.has_cgroup {
                Metric::Denied
            } else {
                Metric::Missing(MissingReason::NoSamplesCollected {})
            };

            ProcessTreeUsage {
                cpu,
                peak_memory_bytes,
                ram_gb_seconds,
                memory_samples: self.memory_samples,
                memory_sample: MemorySample {
                    sum_pss_bytes: wrap_smaps(self.peak_pss_bytes),
                    sum_uss_bytes: wrap_smaps(self.peak_uss_bytes),
                    rss_anon_bytes: wrap_smaps(self.peak_anon_bytes),
                    cgroup_working_set_bytes: cgroup_metric(self.peak_working_set_bytes),
                    cgroup_peak_bytes: cgroup_metric(self.cgroup_peak_bytes),
                    phys_footprint_bytes: Metric::Unsupported,
                    private_working_set_bytes: Metric::Unsupported,
                    max_rss_bytes: Metric::NotApplicable,
                    idle_memory_bytes: Metric::NotApplicable,
                },
                processes_observed: self.max_processes.max(1),
                wall_seconds,
            }
        }
    }

    pub(super) fn spawn_warm_contained(
        backend: &dyn HostBackend,
        competitor: &LoadedCompetitor,
        profile: &ProfileMapping,
        pinned_cores: &[u32],
        page_cache: PageCacheMode,
        execution_class: ExecutionClass,
    ) -> Result<(Child, WarmContainment), AdapterError> {
        let resolved = prepare_warm_command(backend, competitor, profile, page_cache)?;
        let caps = backend.capabilities();
        match caps.optional.cgroup_v2 {
            OptionalCapabilityState::Available { .. } => {
                let stamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos());
                let seq = next_warm_unit_seq();
                let unit_name =
                    format!("goodfetch-warm-{}-{seq}-{stamp}.scope", std::process::id());
                match spawn_in_systemd_user_scope(&resolved, pinned_cores, &unit_name) {
                    Ok(child) => {
                        let root_pid = child.id();
                        Ok((
                            child,
                            WarmContainment::CgroupV2 {
                                unit_name,
                                cgroup_dir: None,
                                seen_pids: BTreeSet::from([root_pid]),
                                max_cpu_psi_total: 0,
                                max_io_psi_total: 0,
                                conmon_containers: ConmonContainerTracker::default(),
                            },
                        ))
                    }
                    Err(spawn_err) => {
                        if execution_class == ExecutionClass::StrictExclusive {
                            return Err(AdapterError::Host(HostError::UnsupportedOnOs {
                                capability:
                                    "warm process-tree containment (rootless cgroup v2 / systemd-run --user)"
                                        .to_owned(),
                                os: "linux".to_owned(),
                                detail: format!(
                                    "failed to start systemd-run --user --scope for `{}`: {spawn_err}",
                                    competitor.manifest.name
                                ),
                            }));
                        }
                        let reason = format!(
                            "systemd-run --user --scope unavailable ({spawn_err}); dev-isolated recursive /proc children traversal"
                        );
                        spawn_dev_proc_fallback(
                            &resolved,
                            &competitor.manifest.name,
                            pinned_cores,
                            reason,
                        )
                    }
                }
            }
            OptionalCapabilityState::Unavailable { reason } => {
                if execution_class == ExecutionClass::StrictExclusive {
                    return Err(AdapterError::Host(HostError::UnsupportedOnOs {
                        capability:
                            "warm process-tree containment (rootless cgroup v2 / systemd-run --user)"
                                .to_owned(),
                        os: "linux".to_owned(),
                        detail: format!(
                            "rootless cgroup v2 warm containment is unavailable ({reason}); strict-exclusive fails closed — enable user cgroup v2 delegation or run under dev-isolated"
                        ),
                    }));
                }
                let partial_reason = format!(
                    "cgroup v2 unavailable ({reason}); dev-isolated recursive /proc children traversal"
                );
                spawn_dev_proc_fallback(
                    &resolved,
                    &competitor.manifest.name,
                    pinned_cores,
                    partial_reason,
                )
            }
        }
    }

    fn spawn_in_systemd_user_scope(
        resolved: &ResolvedWarmCommand,
        pinned_cores: &[u32],
        unit_name: &str,
    ) -> Result<Child, std::io::Error> {
        let mut cmd = Command::new("systemd-run");
        cmd.args([
            "--user",
            "--scope",
            "--quiet",
            &format!("--unit={unit_name}"),
            "-p",
            "MemoryAccounting=yes",
        ]);
        if !pinned_cores.is_empty() {
            cmd.args([
                "-p",
                &format!("AllowedCPUs={}", format_allowed_cpus(pinned_cores)),
            ]);
        }
        cmd.arg("--")
            .arg(&resolved.program)
            .args(&resolved.cli_flags)
            .current_dir(&resolved.cwd)
            .envs(&resolved.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd.spawn()
    }

    fn spawn_dev_proc_fallback(
        resolved: &ResolvedWarmCommand,
        competitor_name: &str,
        pinned_cores: &[u32],
        partial_reason: String,
    ) -> Result<(Child, WarmContainment), AdapterError> {
        use std::os::unix::process::CommandExt as _;

        let mut cmd = Command::new(&resolved.program);
        cmd.args(&resolved.cli_flags)
            .current_dir(&resolved.cwd)
            .envs(&resolved.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[expect(
            unsafe_code,
            reason = "places dev-isolated fallback warm child into its own process group before exec"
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
        let child = cmd.spawn().map_err(|source| AdapterError::Io {
            context: format!(
                "spawning warm adapter `{}` for `{competitor_name}`",
                resolved.program.display()
            ),
            source,
        })?;
        let root_pid = child.id();
        if !pinned_cores.is_empty() {
            apply_linux_affinity(root_pid, pinned_cores);
        }
        Ok((
            child,
            WarmContainment::ProcFallback {
                partial_reason,
                seen_pids: BTreeSet::from([root_pid]),
            },
        ))
    }

    #[expect(
        unsafe_code,
        reason = "best-effort core affinity for dev-isolated Linux warm fallback via libc::sched_setaffinity"
    )]
    fn apply_linux_affinity(pid: u32, pinned_cores: &[u32]) {
        // SAFETY: `cpu_set_t` is a POD C bitset initialized via `CPU_ZERO`/`CPU_SET`.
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

    impl WarmContainment {
        pub(super) fn finalize_after_ready(
            &mut self,
            root_pid: u32,
            execution_class: ExecutionClass,
        ) -> Result<(), AdapterError> {
            let Self::CgroupV2 {
                unit_name,
                cgroup_dir,
                seen_pids,
                ..
            } = self
            else {
                return Ok(());
            };
            let deadline = Instant::now() + Duration::from_millis(200);
            while cgroup_dir.is_none() {
                *cgroup_dir = discover_scope_cgroup(root_pid, unit_name);
                if cgroup_dir.is_some() || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            if cgroup_dir.is_some() {
                return Ok(());
            }
            if execution_class == ExecutionClass::StrictExclusive {
                return Err(AdapterError::Host(HostError::UnsupportedOnOs {
                    capability:
                        "warm process-tree containment (rootless cgroup v2 / systemd-run --user)"
                            .to_owned(),
                    os: "linux".to_owned(),
                    detail: format!(
                        "systemd-run scope `{unit_name}` cgroup directory did not appear for PID {root_pid}"
                    ),
                }));
            }
            let carried = std::mem::take(seen_pids);
            *self = Self::ProcFallback {
                partial_reason: format!(
                    "systemd-run scope `{unit_name}` cgroup directory unreadable; dev-isolated recursive /proc children traversal"
                ),
                seen_pids: carried,
            };
            Ok(())
        }

        pub(super) fn begin_trial(&mut self, root_pid: u32) -> WarmTrialSampler {
            let mut sampler = match self {
                Self::CgroupV2 { cgroup_dir, .. } => WarmTrialSampler {
                    partial_reason: None,
                    has_cgroup: cgroup_dir.is_some(),
                    cpu_before: cgroup_dir.as_deref().and_then(read_cgroup_cpu_stat),
                    ..WarmTrialSampler::default()
                },
                Self::ProcFallback { partial_reason, .. } => {
                    let pids = collect_proc_descendants(root_pid);
                    let ticks = sample_pids_cpu_ticks(&pids);
                    WarmTrialSampler {
                        partial_reason: Some(partial_reason.clone()),
                        has_cgroup: false,
                        proc_cpu_before: ticks.clone(),
                        proc_cpu_latest: ticks,
                        ..WarmTrialSampler::default()
                    }
                }
            };
            self.sample_tick(root_pid, &mut sampler, 0.0);
            sampler
        }

        pub(super) fn sample_tick(
            &mut self,
            root_pid: u32,
            sampler: &mut WarmTrialSampler,
            dt: f64,
        ) {
            let pids = match self {
                Self::CgroupV2 {
                    cgroup_dir,
                    seen_pids,
                    max_cpu_psi_total,
                    max_io_psi_total,
                    conmon_containers,
                    ..
                } => {
                    if let Some(cg) = cgroup_dir.as_deref() {
                        sampler.has_cgroup = true;
                        if let Some(ws) = read_cgroup_working_set_bytes(cg) {
                            sampler.peak_working_set_bytes = Some(
                                sampler
                                    .peak_working_set_bytes
                                    .map_or(ws, |prev| prev.max(ws)),
                            );
                            sampler.ram_gb_seconds += accumulate_ram_gb_seconds(ws, dt);
                            sampler.memory_samples = sampler.memory_samples.saturating_add(1);
                        }
                        if let Some(peak) = read_cgroup_memory_peak_bytes(cg) {
                            sampler.cgroup_peak_bytes = Some(
                                sampler
                                    .cgroup_peak_bytes
                                    .map_or(peak, |prev| prev.max(peak)),
                            );
                        }
                        let (scope_cpu, scope_io) = read_cgroup_psi_totals(cg);
                        *max_cpu_psi_total = (*max_cpu_psi_total).max(scope_cpu);
                        *max_io_psi_total = (*max_io_psi_total).max(scope_io);
                        let cg_pids = read_cgroup_pids(cg);
                        seen_pids.extend(cg_pids.iter().copied());
                        conmon_containers.track_pids(cg, &cg_pids);
                        cg_pids
                    } else {
                        Vec::new()
                    }
                }
                Self::ProcFallback { seen_pids, .. } => {
                    let tree = collect_proc_descendants(root_pid);
                    for &pid in &tree {
                        seen_pids.insert(pid);
                    }
                    let ticks = sample_pids_cpu_ticks(&tree);
                    for (pid, cur) in ticks {
                        sampler
                            .proc_cpu_latest
                            .entry(pid)
                            .and_modify(|prev| {
                                prev.utime = prev.utime.max(cur.utime);
                                prev.stime = prev.stime.max(cur.stime);
                                prev.cutime = prev.cutime.max(cur.cutime);
                                prev.cstime = prev.cstime.max(cur.cstime);
                            })
                            .or_insert(cur);
                    }
                    tree
                }
            };

            let count = u32::try_from(pids.len()).unwrap_or(u32::MAX);
            sampler.max_processes = sampler.max_processes.max(count);

            let smaps = sample_pids_smaps(&pids);
            if smaps.denied_count > 0 {
                sampler.smaps_denied = true;
            }
            if smaps.saw_any {
                if !sampler.has_cgroup {
                    sampler.ram_gb_seconds += accumulate_ram_gb_seconds(smaps.total_pss_bytes, dt);
                    sampler.memory_samples = sampler.memory_samples.saturating_add(1);
                }
                if smaps.total_pss_bytes >= sampler.peak_pss_bytes.unwrap_or(0) {
                    sampler.peak_pss_bytes = Some(smaps.total_pss_bytes);
                    sampler.peak_uss_bytes = Some(smaps.total_uss_bytes);
                    sampler.peak_anon_bytes = Some(smaps.total_anon_bytes);
                    sampler.smaps_partial_reason = (smaps.denied_count > 0).then(|| {
                        format!(
                            "{} child process(es) denied smaps_rollup read",
                            smaps.denied_count
                        )
                    });
                }
            }
        }

        #[expect(
            clippy::cast_precision_loss,
            reason = "cgroup cpu.stat microsecond deltas stay well within f64 precision"
        )]
        pub(super) fn finish_trial(
            &self,
            root_pid: u32,
            sampler: WarmTrialSampler,
            wall_seconds: f64,
        ) -> ProcessTreeUsage {
            let cpu = match self {
                Self::CgroupV2 { cgroup_dir, .. } => {
                    match (
                        sampler.cpu_before,
                        cgroup_dir.as_deref().and_then(read_cgroup_cpu_stat),
                    ) {
                        (Some(before), Some(after)) => {
                            let user_usec = after.user_usec.saturating_sub(before.user_usec);
                            let sys_usec = after.system_usec.saturating_sub(before.system_usec);
                            Metric::Measured(CpuUsage {
                                user_seconds: user_usec as f64 / 1_000_000.0,
                                system_seconds: sys_usec as f64 / 1_000_000.0,
                            })
                        }
                        _ => Metric::Missing(MissingReason::NoSamplesCollected {}),
                    }
                }
                Self::ProcFallback { partial_reason, .. } => {
                    let usage = proc_ticks_delta_to_cpu_usage(
                        &sampler.proc_cpu_before,
                        &sampler.proc_cpu_latest,
                        root_pid,
                    );
                    Metric::Partial {
                        value: usage,
                        reason: partial_reason.clone(),
                    }
                }
            };
            sampler.into_usage(cpu, wall_seconds)
        }

        pub(super) fn sample_psi_totals(&mut self) {
            if let Self::CgroupV2 {
                cgroup_dir,
                max_cpu_psi_total,
                max_io_psi_total,
                conmon_containers,
                ..
            } = self
            {
                if let Some(cg) = cgroup_dir.as_deref() {
                    let (cpu, io) = read_cgroup_psi_totals(cg);
                    *max_cpu_psi_total = (*max_cpu_psi_total).max(cpu);
                    *max_io_psi_total = (*max_io_psi_total).max(io);
                }
                conmon_containers.sample_totals();
            }
        }

        pub(super) fn flush_exited_container_psi(&mut self, backend: &dyn HostBackend) {
            let Self::CgroupV2 {
                conmon_containers, ..
            } = self
            else {
                return;
            };
            conmon_containers.flush_exited(|dir, cpu, io| {
                backend.record_completed_sut_cgroup(dir, cpu, io);
            });
        }

        pub(super) fn report_all_completed_psi(&mut self, backend: &dyn HostBackend) {
            let Self::CgroupV2 {
                cgroup_dir,
                max_cpu_psi_total,
                max_io_psi_total,
                conmon_containers,
                ..
            } = self
            else {
                return;
            };
            if let Some(cg) = cgroup_dir.as_deref() {
                backend.record_completed_sut_cgroup(cg, *max_cpu_psi_total, *max_io_psi_total);
            }
            conmon_containers.drain_all(|dir, cpu, io| {
                backend.record_completed_sut_cgroup(dir, cpu, io);
            });
        }

        pub(super) fn record_live_pids(&mut self, root_pid: u32) {
            match self {
                Self::CgroupV2 {
                    cgroup_dir,
                    seen_pids,
                    ..
                } => {
                    if let Some(cg) = cgroup_dir.as_deref() {
                        for pid in read_cgroup_pids(cg) {
                            seen_pids.insert(pid);
                        }
                    }
                }
                Self::ProcFallback { seen_pids, .. } => {
                    for pid in collect_proc_descendants(root_pid) {
                        seen_pids.insert(pid);
                    }
                }
            }
        }

        fn live_member_pids(&self, root_pid: u32, exclude_root: bool) -> BTreeSet<u32> {
            let mut alive = BTreeSet::new();
            match self {
                Self::CgroupV2 {
                    cgroup_dir,
                    seen_pids,
                    ..
                } => {
                    if let Some(cg) = cgroup_dir.as_deref() {
                        for pid in read_cgroup_pids(cg) {
                            if (!exclude_root || pid != root_pid) && is_pid_alive_not_zombie(pid) {
                                alive.insert(pid);
                            }
                        }
                    }
                    for &pid in seen_pids {
                        if (!exclude_root || pid != root_pid) && is_pid_alive_not_zombie(pid) {
                            alive.insert(pid);
                        }
                    }
                }
                Self::ProcFallback { seen_pids, .. } => {
                    for pid in collect_proc_descendants(root_pid) {
                        if (!exclude_root || pid != root_pid) && is_pid_alive_not_zombie(pid) {
                            alive.insert(pid);
                        }
                    }
                    for &pid in seen_pids {
                        if (!exclude_root || pid != root_pid) && is_pid_alive_not_zombie(pid) {
                            alive.insert(pid);
                        }
                    }
                }
            }
            alive
        }

        pub(super) fn count_surviving_descendants(&self, root_pid: u32) -> u32 {
            u32::try_from(self.live_member_pids(root_pid, true).len()).unwrap_or(u32::MAX)
        }

        pub(super) fn count_all_live_members(&self, root_pid: u32) -> u32 {
            u32::try_from(self.live_member_pids(root_pid, false).len()).unwrap_or(u32::MAX)
        }

        pub(super) fn send_kills(&mut self, root_pid: u32) {
            match self {
                Self::CgroupV2 {
                    cgroup_dir,
                    seen_pids,
                    ..
                } => {
                    if let Some(cg) = cgroup_dir.as_deref() {
                        for pid in read_cgroup_pids(cg) {
                            seen_pids.insert(pid);
                        }
                        kill_cgroup_unit(cg);
                    }
                    for &pid in seen_pids.iter() {
                        send_sigkill(pid);
                    }
                }
                Self::ProcFallback { seen_pids, .. } => {
                    for pid in collect_proc_descendants(root_pid) {
                        seen_pids.insert(pid);
                    }
                    send_sigkill_pgroup(root_pid);
                    for &pid in seen_pids.iter() {
                        send_sigkill(pid);
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod os_warm {
    use std::collections::BTreeSet;
    use std::process::{Child, Command, Stdio};

    use super::{AdapterError, prepare_warm_command};
    use crate::backend::HostBackend;
    use crate::competitor::{LoadedCompetitor, ProfileMapping};
    use crate::platform::macos::{
        MacOsWarmTrialTracker, collect_descendants, is_pid_alive, read_pid_rusage, read_timebase,
        send_sigkill,
    };
    use crate::types::{ExecutionClass, PageCacheMode, ProcessTreeUsage};

    pub(super) struct WarmContainment {
        timebase: (u32, u32),
        seen_pids: BTreeSet<u32>,
    }

    pub(super) struct WarmTrialSampler {
        tracker: MacOsWarmTrialTracker,
    }

    impl WarmTrialSampler {
        pub(super) fn finish_without_cpu(self, wall_seconds: f64) -> ProcessTreeUsage {
            self.tracker.into_usage(wall_seconds)
        }
    }

    pub(super) fn spawn_warm_contained(
        backend: &dyn HostBackend,
        competitor: &LoadedCompetitor,
        profile: &ProfileMapping,
        _pinned_cores: &[u32],
        page_cache: PageCacheMode,
        _execution_class: ExecutionClass,
    ) -> Result<(Child, WarmContainment), AdapterError> {
        use std::os::unix::process::CommandExt as _;

        let resolved = prepare_warm_command(backend, competitor, profile, page_cache)?;
        let mut cmd = Command::new(&resolved.program);
        cmd.args(&resolved.cli_flags)
            .current_dir(&resolved.cwd)
            .envs(&resolved.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[expect(
            unsafe_code,
            reason = "places macOS warm adapter into a dedicated process group before exec"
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
        let child = cmd.spawn().map_err(|source| AdapterError::Io {
            context: format!(
                "spawning warm adapter `{}` for `{}`",
                resolved.program.display(),
                competitor.manifest.name
            ),
            source,
        })?;
        let root_pid = child.id();
        Ok((
            child,
            WarmContainment {
                timebase: read_timebase(),
                seen_pids: BTreeSet::from([root_pid]),
            },
        ))
    }

    impl WarmContainment {
        pub(super) fn finalize_after_ready(
            &mut self,
            _root_pid: u32,
            _execution_class: ExecutionClass,
        ) -> Result<(), AdapterError> {
            Ok(())
        }

        fn sample_current(
            &mut self,
            root_pid: u32,
        ) -> (
            Vec<u32>,
            Vec<(u32, crate::platform::macos::MacOsRusageSample)>,
        ) {
            let live_pids = collect_descendants(root_pid);
            let mut samples = Vec::with_capacity(live_pids.len());
            let (num, den) = self.timebase;
            for &pid in &live_pids {
                self.seen_pids.insert(pid);
                if let Some(sample) = read_pid_rusage(pid, num, den) {
                    samples.push((pid, sample));
                }
            }
            (live_pids, samples)
        }

        pub(super) fn begin_trial(&mut self, root_pid: u32) -> WarmTrialSampler {
            let (live_pids, samples) = self.sample_current(root_pid);
            WarmTrialSampler {
                tracker: MacOsWarmTrialTracker::with_baseline(&live_pids, &samples),
            }
        }

        pub(super) fn sample_tick(
            &mut self,
            root_pid: u32,
            sampler: &mut WarmTrialSampler,
            dt: f64,
        ) {
            let (live_pids, samples) = self.sample_current(root_pid);
            sampler.tracker.record_sample(&live_pids, &samples, dt);
        }

        pub(super) fn finish_trial(
            &self,
            _root_pid: u32,
            sampler: WarmTrialSampler,
            wall_seconds: f64,
        ) -> ProcessTreeUsage {
            sampler.tracker.into_usage(wall_seconds)
        }

        pub(super) fn record_live_pids(&mut self, root_pid: u32) {
            for pid in collect_descendants(root_pid) {
                self.seen_pids.insert(pid);
            }
        }

        fn live_member_pids(&self, root_pid: u32, exclude_root: bool) -> BTreeSet<u32> {
            let mut alive = BTreeSet::new();
            for pid in collect_descendants(root_pid) {
                if (!exclude_root || pid != root_pid) && is_pid_alive(pid) {
                    alive.insert(pid);
                }
            }
            for &pid in &self.seen_pids {
                if (!exclude_root || pid != root_pid) && is_pid_alive(pid) {
                    alive.insert(pid);
                }
            }
            alive
        }

        pub(super) fn count_surviving_descendants(&self, root_pid: u32) -> u32 {
            u32::try_from(self.live_member_pids(root_pid, true).len()).unwrap_or(u32::MAX)
        }

        pub(super) fn count_all_live_members(&self, root_pid: u32) -> u32 {
            u32::try_from(self.live_member_pids(root_pid, false).len()).unwrap_or(u32::MAX)
        }

        pub(super) fn send_kills(&mut self, root_pid: u32) {
            self.record_live_pids(root_pid);
            if let Ok(pgid) = libc::pid_t::try_from(root_pid)
                && pgid > 1
            {
                #[expect(
                    unsafe_code,
                    reason = "sends SIGKILL to the dedicated process group on macOS teardown"
                )]
                // SAFETY: `pgid` is the child's dedicated process group ID.
                unsafe {
                    let _ = libc::killpg(pgid, libc::SIGKILL);
                }
            }
            for &pid in &self.seen_pids {
                send_sigkill(pid);
            }
        }

        #[expect(
            clippy::unused_self,
            reason = "no-op stub matching Linux WarmContainment API"
        )]
        pub(super) fn sample_psi_totals(&mut self) {}

        #[expect(
            clippy::unused_self,
            reason = "no-op stub matching Linux WarmContainment API"
        )]
        pub(super) fn flush_exited_container_psi(&mut self, _backend: &dyn HostBackend) {}

        #[expect(
            clippy::unused_self,
            reason = "no-op stub matching Linux WarmContainment API"
        )]
        pub(super) fn report_all_completed_psi(&mut self, _backend: &dyn HostBackend) {}
    }
}

#[cfg(windows)]
mod os_warm {
    use std::os::windows::io::AsRawHandle as _;
    use std::process::{Child, Command, Stdio};

    use super::{AdapterError, prepare_warm_command};
    use crate::backend::HostBackend;
    use crate::competitor::{LoadedCompetitor, ProfileMapping};
    use crate::platform::windows::{
        WindowsWarmTrialTracker, assign_process_to_job, close_job_handle, create_warm_job,
        sample_job_snapshot, terminate_and_drain_job,
    };
    use crate::types::{ExecutionClass, PageCacheMode, ProcessTreeUsage};

    pub(super) struct WarmContainment {
        job_handle: isize,
    }

    pub(super) struct WarmTrialSampler {
        tracker: WindowsWarmTrialTracker,
    }

    impl WarmTrialSampler {
        pub(super) fn finish_without_cpu(self, wall_seconds: f64) -> ProcessTreeUsage {
            self.tracker.into_usage(wall_seconds)
        }
    }

    pub(super) fn spawn_warm_contained(
        backend: &dyn HostBackend,
        competitor: &LoadedCompetitor,
        profile: &ProfileMapping,
        pinned_cores: &[u32],
        page_cache: PageCacheMode,
        _execution_class: ExecutionClass,
    ) -> Result<(Child, WarmContainment), AdapterError> {
        let resolved = prepare_warm_command(backend, competitor, profile, page_cache)?;
        let job_handle = create_warm_job(pinned_cores)?;
        let mut cmd = Command::new(&resolved.program);
        cmd.args(&resolved.cli_flags)
            .current_dir(&resolved.cwd)
            .envs(&resolved.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(source) => {
                close_job_handle(job_handle);
                return Err(AdapterError::Io {
                    context: format!(
                        "spawning warm adapter `{}` for `{}`",
                        resolved.program.display(),
                        competitor.manifest.name
                    ),
                    source,
                });
            }
        };
        if let Err(err) = assign_process_to_job(job_handle, child.as_raw_handle().cast()) {
            let _ = child.kill();
            let _ = child.wait();
            close_job_handle(job_handle);
            return Err(AdapterError::Host(err));
        }
        Ok((child, WarmContainment { job_handle }))
    }

    impl WarmContainment {
        pub(super) fn finalize_after_ready(
            &mut self,
            _root_pid: u32,
            _execution_class: ExecutionClass,
        ) -> Result<(), AdapterError> {
            Ok(())
        }

        pub(super) fn begin_trial(&mut self, _root_pid: u32) -> WarmTrialSampler {
            let snap = sample_job_snapshot(self.job_handle);
            WarmTrialSampler {
                tracker: WindowsWarmTrialTracker::with_baseline(&snap),
            }
        }

        pub(super) fn sample_tick(
            &mut self,
            _root_pid: u32,
            sampler: &mut WarmTrialSampler,
            dt: f64,
        ) {
            let snap = sample_job_snapshot(self.job_handle);
            sampler.tracker.record_snapshot(&snap, dt);
        }

        pub(super) fn finish_trial(
            &self,
            _root_pid: u32,
            sampler: WarmTrialSampler,
            wall_seconds: f64,
        ) -> ProcessTreeUsage {
            sampler.tracker.into_usage(wall_seconds)
        }

        pub(super) fn record_live_pids(&mut self, _root_pid: u32) {}

        #[expect(
            clippy::unused_self,
            reason = "no-op stub matching Linux WarmContainment API"
        )]
        pub(super) fn sample_psi_totals(&mut self) {}

        #[expect(
            clippy::unused_self,
            reason = "no-op stub matching Linux WarmContainment API"
        )]
        pub(super) fn flush_exited_container_psi(&mut self, _backend: &dyn HostBackend) {}

        #[expect(
            clippy::unused_self,
            reason = "no-op stub matching Linux WarmContainment API"
        )]
        pub(super) fn report_all_completed_psi(&mut self, _backend: &dyn HostBackend) {}

        pub(super) fn count_surviving_descendants(&self, root_pid: u32) -> u32 {
            let snap = sample_job_snapshot(self.job_handle);
            let non_root = snap
                .live_pids
                .iter()
                .filter(|&&pid| pid != root_pid)
                .count();
            u32::try_from(non_root)
                .unwrap_or(u32::MAX)
                .max(snap.active_processes)
        }

        pub(super) fn count_all_live_members(&self, _root_pid: u32) -> u32 {
            let snap = sample_job_snapshot(self.job_handle);
            let listed = u32::try_from(snap.live_pids.len()).unwrap_or(u32::MAX);
            snap.active_processes.max(listed)
        }

        pub(super) fn terminate_residuals(&mut self, _root_pid: u32) -> u32 {
            terminate_and_drain_job(self.job_handle)
        }

        pub(super) fn terminate_all(&mut self, _root_pid: u32, child: &mut Child) -> u32 {
            let survivors = terminate_and_drain_job(self.job_handle);
            let _ = child.kill();
            let _ = child.wait();
            survivors
        }
    }

    impl Drop for WarmContainment {
        fn drop(&mut self) {
            let handle = std::mem::replace(&mut self.job_handle, 0);
            close_job_handle(handle);
        }
    }
}

use os_warm::{WarmContainment, spawn_warm_contained};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_trial_output_rejects_malformed_container_pod_json() {
        let raw =
            r#"{"ok":true,"pages_fetched":1,"items":[],"container_pod":{"deployment_shape":123}}"#;
        let parsed = serde_json::from_str::<AdapterTrialOutput>(raw);
        assert!(
            parsed.is_err(),
            "malformed container_pod JSON must fail AdapterTrialOutput deserialization loudly, got {parsed:?}"
        );
    }

    #[test]
    fn decode_warm_done_line_rejects_malformed_container_pod_json() {
        let raw_line = r#"{"type":"done","id":"attempt-1","result":{"ok":true,"pages_fetched":1,"items":[],"container_pod":{"pod_name":42}}}"#;
        let (exec, pod_evidence) =
            decode_warm_done_line_with_pod("attempt-1", raw_line, ProcessTreeUsage::default());
        assert!(
            exec.output.is_none(),
            "malformed container_pod must fail warm NDJSON parsing instead of silently dropping pod_evidence"
        );
        assert!(pod_evidence.is_none());
        assert!(
            exec.diagnostic
                .as_deref()
                .is_some_and(|d| d.contains("malformed warm NDJSON line")),
            "expected malformed NDJSON diagnostic, got {:?}",
            exec.diagnostic
        );
    }

    #[test]
    fn decode_warm_done_line_parses_typed_container_pod_evidence() {
        let raw_line = r#"{"type":"done","id":"attempt-2","result":{"ok":true,"pages_fetched":1,"items":[],"container_pod":{"deployment_shape":"standalone-zero-db-local","pod_name":"gf-bench-pod-1","executable":"lightpanda","image_digest":"sha256:abc123","accounted_containers":["primary"],"total_peak_sum_pss_bytes":1024,"total_ram_gb_seconds":0.25,"total_cpu_user_seconds":0.1,"total_cpu_system_seconds":0.05,"total_cpu_total_seconds":0.15,"total_processes_observed":2,"surviving_containers":0}}}"#;
        let (exec, pod_evidence) =
            decode_warm_done_line_with_pod("attempt-2", raw_line, ProcessTreeUsage::default());
        let output = exec.output.expect("valid warm output must parse");
        assert_eq!(output.container_pod, pod_evidence);
        let pod = pod_evidence.expect("typed container_pod must be populated");
        assert_eq!(pod.pod_name, "gf-bench-pod-1");
        assert_eq!(pod.total_peak_sum_pss_bytes, 1024);
    }

    fn load_python_warm_script_competitor(
        dir: &std::path::Path,
        script_body: &str,
    ) -> (LoadedCompetitor, ProfileMapping) {
        let comp_dir = dir.join("warm-stderr-fixture");
        std::fs::create_dir_all(&comp_dir).expect("create fixture dir");
        let script_path = comp_dir.join("adapter.py");
        std::fs::write(&script_path, script_body).expect("write python fixture");
        let python = if cfg!(windows) { "python" } else { "python3" };
        let script_json =
            serde_json::to_string(&script_path.to_string_lossy().into_owned()).expect("json path");
        let manifest = format!(
            r#"name = "warm-stderr-fixture"
display_name = "Warm Stderr Fixture"
ecosystem = "python"
tier = "core"
version = "0.0.0"
lockfile = "competitor.toml"
license = "MIT"
homepage = "https://example.test"
lifecycles = ["warm"]

[build_cmd]
default = []

[run_cmd]
default = ["{python}", {script_json}]

[profiles.base_matched]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[profiles.peak_default]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[profiles.peak_matched]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[scenarios.raw]
supported = true
guarantees = ["no-browser-on-http"]
"#
        );
        std::fs::write(comp_dir.join("competitor.toml"), manifest).expect("write manifest");
        let loaded = crate::competitor::load_competitor_dir(&comp_dir, dir)
            .expect("load python fixture competitor");
        let profile = loaded
            .manifest
            .profiles
            .get(CompileAxis::Base, GuaranteeAxis::Matched)
            .expect("base_matched profile")
            .clone();
        (loaded, profile)
    }

    #[test]
    fn warm_session_startup_failure_includes_stderr_tail() {
        let tmp = TempDir::new().expect("tempdir");
        let (comp, profile) = load_python_warm_script_competitor(
            tmp.path(),
            "import sys\nsys.stderr.write('x' * 20000 + '\\nboom-startup-diagnostic\\n')\nsys.stderr.flush()\nsys.exit(1)\n",
        );
        let backend = crate::session::native_backend();
        let err = WarmAdapterSession::start(
            backend.as_ref(),
            &comp,
            &profile,
            &[],
            PageCacheMode::Unchanged,
            Duration::from_secs(10),
        )
        .err()
        .expect("crashing warm adapter must fail startup");
        let msg = err.to_string();
        assert!(
            msg.contains("boom-startup-diagnostic"),
            "startup AdapterError::Protocol must include stderr tail, got: {msg}"
        );
        assert!(
            msg.len() <= 20_000,
            "stderr tail must stay bounded (<= 16 KiB payload), got {} bytes",
            msg.len()
        );
    }

    #[test]
    fn warm_session_mid_trial_crash_includes_stderr_tail() {
        let tmp = TempDir::new().expect("tempdir");
        let (comp, profile) = load_python_warm_script_competitor(
            tmp.path(),
            "import json, sys\nprint(json.dumps({'type':'ready','protocol':1}), flush=True)\n_ = sys.stdin.readline()\nsys.stderr.write('boom-mid-trial-diagnostic\\n')\nsys.stderr.flush()\nsys.exit(1)\n",
        );
        let backend = crate::session::native_backend();
        let mut session = WarmAdapterSession::start(
            backend.as_ref(),
            &comp,
            &profile,
            &[],
            PageCacheMode::Unchanged,
            Duration::from_secs(10),
        )
        .expect("warm adapter starts cleanly");
        let spec = AdapterTrialSpec {
            scenario: "raw".to_owned(),
            seed_url: "http://127.0.0.1:8080/".to_owned(),
            proving_ground_addr: "127.0.0.1:8080".to_owned(),
            expected_pages: 1,
            concurrency: 1,
            compile_axis: CompileAxis::Base,
            guarantee_axis: GuaranteeAxis::Matched,
            profile_name: "base-matched".to_owned(),
            respect_robots: false,
            render_js: false,
            extract_main_content: false,
            timeout_ms: 10_000,
            extra: BTreeMap::new(),
        };
        let exec = session
            .run_trial(backend.as_ref(), "stderr-crash-1", &spec)
            .expect("run_trial returns pipe failure execution");
        assert!(exec.output.is_none());
        let diag = exec
            .diagnostic
            .as_deref()
            .expect("diagnostic must be populated on warm pipe failure");
        assert!(
            diag.contains("boom-mid-trial-diagnostic"),
            "warm_pipe_failure diagnostic must include stderr tail, got: {diag}"
        );
    }
}
