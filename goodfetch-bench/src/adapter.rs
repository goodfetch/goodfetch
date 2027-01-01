//! Symmetric `cold` and `warm` NDJSON competitor adapter runner (spec #4144,
//! ticket #4172).
//!
//! Eliminates legacy bug D by running Goodfetch and every external competitor
//! through the exact same wire contract:
//!
//! - `cold`: spawns `run_cmd --spec <json> --out <json>` inside [`HostBackend::run_workload`]
//!   so every trial gets an isolated OS process-tree scope, whole-tree `CPU·s` /
//!   `memory.peak` / `RAM·GB·s`, and `surviving_children == 0`.
//! - `warm`: in each comparison cell, one isolated `run_cmd --warm` process per
//!   scheduled arm and allocator handles warmup and all blocks. The driver
//!   may recreate the engine or browser for each job. It exchanges stdin/stdout
//!   NDJSON (`ready` -> `run` -> `done` -> `quit`) with bounded deadlines and
//!   atomic whole-tree kill fallback on timeout or drop.
//!
//! Size: one concern — the symmetric `cold`/`warm` competitor adapter runner,
//! NDJSON wire protocol, and OS-native process-tree isolation/sampling helpers.
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench spawns adapter processes, manages bounded pipe threads, and reads OS process metrics synchronously (STYLE.md)"
)]

mod warm_pipe;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempfile::TempDir;
use thiserror::Error;
use warm_pipe::{Failure, PipeWorkers, WarmChannel};

use crate::backend::HostBackend;
use crate::collie_actions::CollieActionSummary;
use crate::competitor::{
    CompileAxis, GuaranteeAxis, LifecycleKind, LoadedCompetitor, ProfileMapping, TargetOs,
    resolve_executable_on_path,
};
use crate::container_pod::{
    ContainerPodEvidence, mark_unobserved_pod_usage, merge_pod_evidence_into_usage,
};
use crate::platform::BlockingWorker;
use crate::types::{
    CommandSpec, ExecutionClass, HostError, PageCacheMode, ProcessTreeUsage,
    RenderedLifetimeEvidence, RenderedPageEvidence, RunTermination,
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
    /// Effective worker ceiling for this job after profile and peer limits.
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

impl AdapterTrialSpec {
    /// Record earlier policy requests independently of whether a
    /// scenario permits a cached policy to satisfy its own witness.
    pub(crate) fn tracks_policy_origins(&self, lifecycle: LifecycleKind) -> bool {
        lifecycle == LifecycleKind::Warm
            && self.guarantee_axis == GuaranteeAxis::Default
            && self.respect_robots
    }
}

pub use crate::types::DeliveryTiming;

/// One fetched or extracted page reported by an adapter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AdapterItem {
    /// Fetched URL.
    pub url: String,
    /// Observed HTTP status, or zero when the API exposes no status.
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
    /// Adapter-local byte diagnostic (body or materialized output, zero when
    /// unknown). Never aggregate or rank this value across adapters.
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
    /// Required self-disclosure. Silence cannot prove HTTP-only work.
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
    /// Native HTTP client disclosure, independent of site and delivery counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_client: Option<Box<crate::types::HttpClientEvidence>>,
}

/// One complete NDJSON reply, including the delimiter. The comparison's
/// largest article task has 10,000 pages of up to eight short paragraphs.
/// Bound input before allocation, including when a producer never flushes LF.
pub(crate) fn read_warm_reply(reader: &mut impl std::io::BufRead) -> std::io::Result<String> {
    use std::io::{BufRead as _, Error, ErrorKind, Read as _};

    const MAX_FRAME: usize = 64 * 1024 * 1024;
    let mut line = String::new();
    let bytes = reader.take(MAX_FRAME as u64).read_line(&mut line)?;
    if line.ends_with('\n') {
        return Ok(line);
    }
    if bytes == MAX_FRAME {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "warm NDJSON reply exceeds 64 MiB",
        ));
    }
    Err(Error::new(
        ErrorKind::UnexpectedEof,
        "warm adapter closed stdout before a complete reply",
    ))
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
    /// Cold process launch in Unix microseconds, observed by the host.
    /// Warm dispatches reuse a running process and have no launch timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_unix_micros: Option<u64>,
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
    let failed_start = |child: &mut Child, source| {
        let _ = child.kill();
        let _ = child.wait();
        AdapterError::Io {
            context: format!(
                "starting build pipe readers for `{}`",
                competitor.manifest.name
            ),
            source,
        }
    };
    let stdout_handle = spawn_pipe_drainer("build-stdout", child.stdout.take())
        .map_err(|err| failed_start(&mut child, err))?;
    let stderr_handle = spawn_pipe_drainer("build-stderr", child.stderr.take())
        .map_err(|err| failed_start(&mut child, err))?;

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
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
    };

    let stdout = join_pipe_drainer(stdout_handle)?;
    let stderr = join_pipe_drainer(stderr_handle)?;
    if status.success() {
        return Ok(());
    }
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

fn spawn_pipe_drainer(
    name: &str,
    pipe: Option<impl std::io::Read + Send + 'static>,
) -> std::io::Result<BlockingWorker<std::io::Result<String>>> {
    let pipe = pipe.ok_or_else(|| std::io::Error::other("missing build pipe"))?;
    BlockingWorker::spawn(name, move || diagnostic_tail(pipe))
}

fn join_pipe_drainer(
    handle: BlockingWorker<std::io::Result<String>>,
) -> Result<String, AdapterError> {
    handle
        .join()
        .and_then(std::convert::identity)
        .map_err(|source| AdapterError::Io {
            context: "draining build output".into(),
            source,
        })
}

/// Drain the entire pipe even if there is no newline. Only the last 16 KiB
/// can enter the adapter diagnostic.
fn diagnostic_tail(mut pipe: impl std::io::Read) -> std::io::Result<String> {
    let mut buffer = [0; 16 * 1024];
    let mut end = 0;
    let mut full = false;
    loop {
        match pipe.read(&mut buffer[end..]) {
            Ok(0) => break,
            Ok(n) => end += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
        if end == buffer.len() {
            full = true;
            end = 0;
        }
    }
    let tail = if full {
        buffer.rotate_left(end);
        &buffer[..]
    } else {
        &buffer[..end]
    };
    Ok(String::from_utf8_lossy(tail).trim().to_owned())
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
        timeout: Duration::from_millis(spec.timeout_ms),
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
        None if competitor.manifest.container.is_some() => mark_unobserved_pod_usage(run.usage),
        None => run.usage,
    };

    Ok((
        AdapterTrialExecution {
            lifecycle: LifecycleKind::Cold,
            launch_unix_micros: run.launch_unix_micros,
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
    channel: Option<WarmChannel>,
    pipes: PipeWorkers,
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
        let started = Instant::now();
        let (child, containment) = spawn_warm_contained(
            backend,
            competitor,
            profile,
            pinned_cores,
            page_cache,
            execution_class,
        )?;
        let root_pid = child.id();

        let mut session = Self {
            competitor_name: competitor.manifest.name.clone(),
            child,
            channel: None,
            pipes: PipeWorkers::default(),
            stderr_tail: String::new(),
            root_pid,
            pinned_cores: pinned_cores.to_vec(),
            containment,
            is_container_scaffold: competitor.manifest.container.is_some(),
            closed: false,
        };
        let channel = match session.pipes.attach(
            &session.competitor_name,
            session.child.stdin.take(),
            session.child.stdout.take(),
            session.child.stderr.take(),
        ) {
            Ok(channel) => channel,
            Err(error) => {
                session.force_kill()?;
                return Err(match error {
                    AdapterError::Io { context, source } => AdapterError::Io {
                        context: session.append_stderr_tail(context),
                        source,
                    },
                    other => other,
                });
            }
        };
        let ready = channel.wait_for_ready(&session.pipes, started, startup_timeout);
        session.channel = Some(channel);
        if let Err(detail) = ready {
            session.force_kill()?;
            return Err(AdapterError::Protocol {
                competitor: competitor.manifest.name.clone(),
                detail: session.append_stderr_tail(detail),
            });
        }
        if let Err(error) = session
            .containment
            .finalize_after_ready(root_pid, execution_class)
        {
            session.force_kill()?;
            return Err(error);
        }
        Ok(session)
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
    /// Returns [`AdapterError`] for a closed session, an invalid request or
    /// a failed pipe worker.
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
    /// Returns [`AdapterError`] for a closed session, an invalid request or
    /// a failed pipe worker.
    pub fn run_trial_with_pod_evidence(
        &mut self,
        backend: &dyn HostBackend,
        attempt_id: &str,
        spec: &AdapterTrialSpec,
    ) -> Result<(AdapterTrialExecution, Option<ContainerPodEvidence>), AdapterError> {
        let (mut execution, evidence) = self.run_warm_command(backend, attempt_id, spec)?;
        // Include timeout, broken pipe, malformed replies and adapter-reported failures.
        if self.is_container_scaffold && evidence.is_none() {
            execution.usage = mark_unobserved_pod_usage(execution.usage);
        }
        Ok((execution, evidence))
    }

    fn run_warm_command(
        &mut self,
        backend: &dyn HostBackend,
        attempt_id: &str,
        spec: &AdapterTrialSpec,
    ) -> Result<(AdapterTrialExecution, Option<ContainerPodEvidence>), AdapterError> {
        let channel = self
            .channel
            .as_ref()
            .ok_or_else(|| AdapterError::Protocol {
                competitor: self.competitor_name.clone(),
                detail: "warm adapter session is already closed".to_owned(),
            })?;
        let command = warm_pipe::encode(&WarmMessageIn::Run {
            id: attempt_id.to_owned(),
            spec: spec.clone(),
        })?;
        let mut sampler = self.containment.begin_trial(self.root_pid);
        let timeout = Duration::from_millis(spec.timeout_ms);
        let started = Instant::now();
        let mut last_tick = started;
        let mut last_psi_refresh = started;
        let reply = channel.send(command).and_then(|()| {
            channel.receive(&self.pipes, started, timeout, |tick| {
                let dt = tick.saturating_duration_since(last_tick).as_secs_f64();
                last_tick = tick;
                self.containment
                    .sample_tick(self.root_pid, &mut sampler, dt);
                if tick.saturating_duration_since(last_psi_refresh)
                    >= crate::platform::linux::BASELINE_ADVANCE_MIN_INTERVAL
                {
                    last_psi_refresh = tick;
                    #[cfg(target_os = "linux")]
                    self.containment.flush_exited_container_psi(backend);
                    backend.refresh_mid_block_baseline();
                }
            })
        });
        match reply {
            Ok((finished, line)) => {
                let wall_seconds = finished.saturating_duration_since(started).as_secs_f64();
                let dt = finished.saturating_duration_since(last_tick).as_secs_f64();
                self.containment
                    .sample_tick(self.root_pid, &mut sampler, dt);
                #[cfg(target_os = "linux")]
                self.containment.flush_exited_container_psi(backend);
                let usage = self
                    .containment
                    .finish_trial(self.root_pid, sampler, wall_seconds);
                Ok(decode_warm_done_line_with_pod(attempt_id, &line, usage))
            }
            Err(error) => {
                let usage = sampler.finish_without_cpu(started.elapsed().as_secs_f64());
                let survivors = self.force_kill_recording(Some(backend))?;
                let (termination, detail) = match error {
                    Failure::Timeout => (
                        RunTermination::TimedOut,
                        format!(
                            "warm trial `{attempt_id}` timed out after {}ms; process tree killed",
                            spec.timeout_ms
                        ),
                    ),
                    Failure::Pipe(detail) => (RunTermination::Exited { code: None }, detail),
                };
                let execution = AdapterTrialExecution {
                    lifecycle: LifecycleKind::Warm,
                    launch_unix_micros: None,
                    termination,
                    usage,
                    surviving_children: survivors,
                    output: None,
                    diagnostic: Some(self.append_stderr_tail(detail)),
                };
                Ok((execution, None))
            }
        }
    }

    /// Gracefully closes the warm session (`quit` message), detects any leaked
    /// descendants surviving graceful shutdown, terminates all residual
    /// processes cleanly via `cgroup.kill` (or OS-equivalent), and returns the
    /// leaked/surviving-child count (`0` expected on clean shutdown).
    ///
    /// # Errors
    ///
    /// Returns [`AdapterError::Io`] if a pipe worker failed.
    pub fn close(mut self) -> Result<u32, AdapterError> {
        if self.closed {
            return Ok(0);
        }
        // Snapshot live members before quit so reparented leaks remain visible
        // even on non-cgroup platforms.
        self.containment.record_live_pids(self.root_pid);

        if let Some(channel) = self.channel.take()
            && let Ok(quit) = warm_pipe::encode(&WarmMessageIn::Quit)
        {
            let _ = channel.send(quit);
        }

        let grace = if self.is_container_scaffold {
            Duration::from_secs(15)
        } else {
            Duration::from_secs(2)
        };
        let grace_deadline = Instant::now() + grace;
        while !self.pipes.has_panicked() && Instant::now() < grace_deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                self.closed = true;
                // Allow concurrently exiting well-behaved children a brief settle window
                // before flagging leaked descendants.
                let settle = Instant::now() + Duration::from_millis(80);
                let mut leaked = self.containment.count_surviving_descendants(self.root_pid);
                while leaked > 0 && Instant::now() < settle {
                    std::thread::sleep(Duration::from_millis(10));
                    leaked = self.containment.count_surviving_descendants(self.root_pid);
                }
                if leaked > 0 {
                    leaked = leaked.max(self.containment.terminate_residuals(self.root_pid));
                }
                // Descendants may inherit the pipes, so reap them before joining.
                self.pipes.join()?;
                return Ok(leaked);
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        // Root ignored graceful `quit` past the grace deadline: count live members,
        // kill the whole containment scope, and report non-zero survivors.
        let pre_kill = self
            .containment
            .count_all_live_members(self.root_pid)
            .max(1);
        let post_kill = self.force_kill()?;
        Ok(pre_kill.max(post_kill))
    }

    fn append_stderr_tail(&self, detail: String) -> String {
        append_stderr_tail_to_detail(detail, &self.stderr_tail)
    }

    fn force_kill(&mut self) -> Result<u32, AdapterError> {
        self.force_kill_recording(None)
    }

    fn force_kill_recording(
        &mut self,
        backend: Option<&dyn HostBackend>,
    ) -> Result<u32, AdapterError> {
        if self.closed {
            return Ok(0);
        }
        self.channel.take();
        self.containment.record_live_pids(self.root_pid);
        #[cfg(target_os = "linux")]
        self.containment.sample_psi_totals();
        let survivors = self
            .containment
            .terminate_all(self.root_pid, &mut self.child);
        #[cfg(target_os = "linux")]
        {
            self.containment.sample_psi_totals();
            if let Some(backend) = backend {
                self.containment.report_all_completed_psi(backend);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = backend;
        self.closed = true;
        self.stderr_tail = self.pipes.join()?;
        Ok(survivors)
    }
}

impl Drop for WarmAdapterSession {
    fn drop(&mut self) {
        if !self.closed {
            let _ = self.force_kill();
        }
    }
}

fn resolve_command_program(raw: &str, competitor: &str) -> Result<PathBuf, AdapterError> {
    resolve_executable_on_path(raw).ok_or_else(|| AdapterError::ExecutableNotFound {
        competitor: competitor.to_owned(),
        program: raw.to_owned(),
    })
}

pub(crate) fn resolve_competitor_run_command(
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

fn append_stderr_tail_to_detail(detail: String, captured: &str) -> String {
    if captured.is_empty() {
        detail
    } else {
        format!("{detail}; stderr tail: {captured}")
    }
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
                    launch_unix_micros: None,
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
                launch_unix_micros: None,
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
                launch_unix_micros: None,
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
                launch_unix_micros: None,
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
                launch_unix_micros: None,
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
    use crate::competitor::{LifecycleKind, LoadedCompetitor, ProfileMapping};
    use crate::platform::linux::{
        CgroupCpuStat, ConmonContainerTracker, LinuxTrialMemory, ProcPidCpuTicks,
        apply_warm_child_affinity, collect_proc_descendants, discover_scope_cgroup,
        format_allowed_cpus, is_pid_alive_not_zombie, kill_cgroup_unit,
        proc_ticks_delta_to_cpu_usage, read_cgroup_cpu_stat, read_cgroup_pids,
        read_cgroup_psi_totals, sample_pids_cpu_ticks,
    };
    use crate::platform::unix::{isolate_process_group, send_sigkill, send_sigkill_pgroup};
    use crate::types::{
        CpuUsage, ExecutionClass, HostError, Metric, MissingReason, OptionalCapabilityState,
        PageCacheMode, ProcessTreeUsage,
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
        memory: LinuxTrialMemory,
        cpu_before: Option<CgroupCpuStat>,
        proc_cpu_before: BTreeMap<u32, ProcPidCpuTicks>,
        proc_cpu_latest: BTreeMap<u32, ProcPidCpuTicks>,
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
            self.memory
                .into_usage(LifecycleKind::Warm, cpu, self.max_processes, wall_seconds)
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
        let mut cmd = Command::new(&resolved.program);
        cmd.args(&resolved.cli_flags)
            .current_dir(&resolved.cwd)
            .envs(&resolved.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        isolate_process_group(&mut cmd);
        let child = cmd.spawn().map_err(|source| AdapterError::Io {
            context: format!(
                "spawning warm adapter `{}` for `{competitor_name}`",
                resolved.program.display()
            ),
            source,
        })?;
        let root_pid = child.id();
        if !pinned_cores.is_empty() {
            apply_warm_child_affinity(root_pid, pinned_cores);
        }
        Ok((
            child,
            WarmContainment::ProcFallback {
                partial_reason,
                seen_pids: BTreeSet::from([root_pid]),
            },
        ))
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
                    cpu_before: cgroup_dir.as_deref().and_then(read_cgroup_cpu_stat),
                    ..WarmTrialSampler::default()
                },
                Self::ProcFallback { partial_reason, .. } => {
                    let pids = collect_proc_descendants(root_pid);
                    let ticks = sample_pids_cpu_ticks(&pids);
                    WarmTrialSampler {
                        memory: LinuxTrialMemory::proc_fallback(partial_reason.clone()),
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
                        sampler.memory.sample_cgroup_peak(cg);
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

            let group = match self {
                Self::CgroupV2 { cgroup_dir, .. } => cgroup_dir.as_deref(),
                Self::ProcFallback { .. } => None,
            };
            sampler.memory.sample(group, &pids, dt);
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
        MacOsWarmTrialTracker, collect_descendants, read_pid_rusage, read_timebase,
    };
    use crate::platform::unix::{
        is_pid_alive, isolate_process_group, send_sigkill, send_sigkill_pgroup,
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
        let resolved = prepare_warm_command(backend, competitor, profile, page_cache)?;
        let mut cmd = Command::new(&resolved.program);
        cmd.args(&resolved.cli_flags)
            .current_dir(&resolved.cwd)
            .envs(&resolved.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        isolate_process_group(&mut cmd);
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
            send_sigkill_pgroup(root_pid);
            for &pid in &self.seen_pids {
                send_sigkill(pid);
            }
        }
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
        #[expect(
            clippy::unused_self,
            clippy::unnecessary_wraps,
            reason = "cross-OS WarmContainment method signature matches Linux cgroup finalization"
        )]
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

        #[expect(
            clippy::unused_self,
            reason = "cross-OS WarmContainment method signature matches Linux cgroup sampler"
        )]
        pub(super) fn finish_trial(
            &self,
            _root_pid: u32,
            sampler: WarmTrialSampler,
            wall_seconds: f64,
        ) -> ProcessTreeUsage {
            sampler.tracker.into_usage(wall_seconds)
        }

        #[expect(
            clippy::unused_self,
            reason = "cross-OS WarmContainment method signature matches Linux/macOS PID tracking"
        )]
        pub(super) fn record_live_pids(&mut self, _root_pid: u32) {}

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

    #[cfg(target_os = "linux")]
    fn warm_memory_cgroup(dir: &std::path::Path) -> WarmContainment {
        std::fs::write(dir.join("memory.stat"), "inactive_file 500000000\n").expect("stat");
        std::fs::write(dir.join("memory.current"), "1500000000").expect("initial current");
        WarmContainment::CgroupV2 {
            unit_name: "test.scope".to_owned(),
            cgroup_dir: Some(dir.to_path_buf()),
            seen_pids: std::collections::BTreeSet::new(),
            max_cpu_psi_total: 0,
            max_io_psi_total: 0,
            conmon_containers: crate::platform::linux::ConmonContainerTracker::default(),
        }
    }

    #[cfg(target_os = "linux")]
    fn warm_memory_usage(readings: &[(&str, f64)]) -> ProcessTreeUsage {
        let scope = TempDir::new().expect("fixture cgroup");
        let dir = scope.path();
        let mut containment = warm_memory_cgroup(dir);
        let pid = std::process::id();
        std::fs::write(dir.join("cgroup.procs"), pid.to_string()).expect("pid");
        let current = dir.join("memory.current");
        let mut sampler = containment.begin_trial(pid);
        for &(value, dt) in readings {
            std::fs::write(&current, value).expect("current");
            containment.sample_tick(pid, &mut sampler, dt);
        }
        containment.finish_trial(pid, sampler, readings.iter().map(|(_, dt)| dt).sum())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn warm_memory_initial_read_alone_cannot_price_a_trial() {
        let usage = warm_memory_usage(&[("unavailable", 1.0)]);
        assert!(matches!(
            usage.ram_gb_seconds,
            crate::types::Metric::Missing(_)
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn warm_memory_inaccessible_tree_on_either_side_of_a_good_sample_is_partial() {
        use crate::types::Metric;

        let scope = TempDir::new().expect("fixture cgroup");
        let procs = scope.path().join("cgroup.procs");
        let pid = std::process::id();
        // A PID no longer available for a scheduled smaps_rollup read.
        for (first, last) in [(pid, u32::MAX), (u32::MAX, pid)] {
            let mut containment = warm_memory_cgroup(scope.path());
            std::fs::write(&procs, first.to_string()).expect("first process");
            let mut sampler = containment.begin_trial(pid);
            std::fs::write(&procs, last.to_string()).expect("last process");
            containment.sample_tick(pid, &mut sampler, 0.5);
            let usage = containment.finish_trial(pid, sampler, 0.5);
            assert!(matches!(
                usage.memory_sample.sum_pss_bytes,
                Metric::Partial { .. }
            ));
            assert_eq!(usage.ram_gb_seconds, Metric::Measured(0.5));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn warm_memory_missing_interval_survives_later_successful_reads() {
        use crate::types::Metric;

        let complete = warm_memory_usage(&[("1500000000", 0.25), ("1500000000", 0.75)]);
        assert_eq!(complete.ram_gb_seconds, Metric::Measured(1.0));
        let usage = warm_memory_usage(&[
            ("1500000000", 0.25),
            ("unavailable", 1.0),
            ("1500000000", 0.75),
        ]);
        assert!(matches!(
            usage.ram_gb_seconds,
            Metric::Partial { value: 1.0, .. }
        ));
        assert!(matches!(
            usage.memory_sample.cgroup_working_set_bytes,
            Metric::Partial { .. }
        ));
    }

    #[test]
    fn successful_output_must_disclose_whether_a_browser_was_launched() {
        let output = serde_json::json!({"ok":true, "pages_fetched":1, "items":[]});
        let error = serde_json::from_value::<AdapterTrialOutput>(output).unwrap_err();
        assert!(error.to_string().contains("browser_launched"));
    }

    #[test]
    fn adapter_trial_output_rejects_malformed_container_pod_json() {
        let raw = r#"{"ok":true,"browser_launched":false,"pages_fetched":1,"items":[],"container_pod":{"deployment_shape":123}}"#;
        let parsed = serde_json::from_str::<AdapterTrialOutput>(raw);
        assert!(
            parsed.is_err(),
            "malformed container_pod JSON must fail AdapterTrialOutput deserialization loudly, got {parsed:?}"
        );
    }

    #[test]
    fn decode_warm_done_line_rejects_malformed_container_pod_json() {
        let raw_line = r#"{"type":"done","id":"attempt-1","result":{"ok":true,"browser_launched":true,"pages_fetched":1,"items":[],"container_pod":{"pod_name":42}}}"#;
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
        let raw_line = r#"{"type":"done","id":"attempt-2","result":{"ok":true,"browser_launched":true,"pages_fetched":1,"items":[],"container_pod":{"deployment_shape":"standalone-zero-db-local","pod_name":"gf-bench-pod-1","executable":"lightpanda","image_digest":"sha256:abc123","accounted_containers":["primary"],"total_peak_sum_pss_bytes":1024,"total_ram_gb_seconds":0.25,"total_cpu_user_seconds":0.1,"total_cpu_system_seconds":0.05,"total_cpu_total_seconds":0.15,"total_processes_observed":2,"surviving_containers":0}}}"#;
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
    fn build_failure_keeps_a_bounded_tail_from_both_pipes() {
        let tmp = TempDir::new().unwrap();
        let (mut competitor, profile) = load_python_warm_script_competitor(
            tmp.path(),
            r#"import sys
sys.stdout.write("x" * 200000 + "last-stdout")
sys.stderr.write("y" * 200000 + "last-stderr")
sys.exit(1)
"#,
        );
        competitor.manifest.build_cmd = competitor.manifest.run_cmd.clone();
        let failure = build_competitor(&competitor, &profile, Duration::from_secs(30));
        let Err(AdapterError::BuildFailed { detail, .. }) = failure else {
            panic!("unexpected build result: {failure:?}");
        };
        assert!(detail.ends_with("last-stdout"));
        assert!(detail.contains("last-stderr"));
        assert!(detail.len() < 33 * 1024, "retained {} bytes", detail.len());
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

    fn warm_spec(timeout_ms: u64) -> AdapterTrialSpec {
        AdapterTrialSpec {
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
            timeout_ms,
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn cold_adapter_reports_host_launch_before_the_child_starts() {
        let tmp = TempDir::new().expect("tempdir");
        let (comp, profile) = load_python_warm_script_competitor(
            tmp.path(),
            r"import json, sys, time
started = time.time_ns() // 1000
with open(sys.argv[sys.argv.index('--spec') + 1], encoding='utf-8') as spec:
    observation = json.load(spec)['extra']['observation']
with open(observation, 'w', encoding='utf-8') as f:
    f.write(str(started))
with open(sys.argv[sys.argv.index('--out') + 1], 'w', encoding='utf-8') as out:
    json.dump({'ok': True, 'browser_launched': False, 'launch_unix_micros': 1}, out)
",
        );
        let observation = tmp.path().join("child-start.txt");
        let mut spec = warm_spec(10_000);
        spec.extra
            .insert("observation".to_owned(), serde_json::json!(observation));
        let backend = crate::session::native_backend();
        let before = crate::identity::unix_time_now().unwrap().as_micros();

        let exec = run_cold_trial(
            backend.as_ref(),
            &comp,
            &profile,
            &spec,
            PageCacheMode::Unchanged,
            &[],
        )
        .expect("cold execution");

        assert!(exec.output.as_ref().is_some_and(|output| output.ok));
        let child_start: u128 = std::fs::read_to_string(observation)
            .unwrap()
            .parse()
            .unwrap();
        let result = serde_json::to_value(exec).unwrap();
        let launch = result["launch_unix_micros"]
            .as_u64()
            .expect("host launch stamp");
        assert!((before..=child_start).contains(&u128::from(launch)));
    }

    #[test]
    fn cold_adapter_obeys_the_same_subsecond_timeout_as_warm() {
        let tmp = TempDir::new().expect("tempdir");
        let (comp, profile) =
            load_python_warm_script_competitor(tmp.path(), "import time\ntime.sleep(0.3)\n");
        let backend = crate::session::native_backend();
        let exec = run_cold_trial(
            backend.as_ref(),
            &comp,
            &profile,
            &warm_spec(50),
            PageCacheMode::Unchanged,
            &[],
        )
        .expect("cold execution");
        assert_eq!(exec.termination, RunTermination::TimedOut);
        assert!(exec.launch_unix_micros.is_some());
        assert_eq!(exec.surviving_children, 0);
    }

    fn warm_with_backpressure(timeout_ms: u64) -> AdapterTrialExecution {
        let tmp = TempDir::new().expect("tempdir");
        let (comp, profile) = load_python_warm_script_competitor(
            tmp.path(),
            r"import json, sys, time
print('backpressure-marker', file=sys.stderr, flush=True)
print(json.dumps({'type':'ready','protocol':1}), flush=True)
first = sys.stdin.buffer.read(1)
time.sleep(0.2)
req = json.loads(first + sys.stdin.buffer.readline())
print(json.dumps({'type':'done','id':req['id'],'result':{'ok':True,'browser_launched':False}}), flush=True)
sys.stdin.buffer.readline()
",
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
        .expect("ready");
        let mut spec = warm_spec(timeout_ms);
        // A request larger than the pipe buffer forces the write to wait for the consumer.
        spec.extra.insert(
            "payload".to_owned(),
            Value::String("x".repeat(2 * 1024 * 1024)),
        );
        let exec = session
            .run_trial(backend.as_ref(), "blocked", &spec)
            .expect("execution");
        assert_eq!(session.close().expect("close"), 0);
        exec
    }

    #[test]
    fn warm_wall_time_includes_the_blocked_command_write() {
        let exec = warm_with_backpressure(10_000);
        assert!(exec.launch_unix_micros.is_none());
        assert!(exec.output.is_some_and(|output| output.ok));
        assert!(
            exec.usage.wall_seconds >= 0.2,
            "wall time {:?}",
            exec.usage.wall_seconds
        );
    }

    #[test]
    fn warm_timeout_covers_the_blocked_command_write() {
        let exec = warm_with_backpressure(50);
        assert!(exec.launch_unix_micros.is_none());
        assert_eq!(exec.termination, RunTermination::TimedOut);
        assert!(exec.output.is_none());
        assert_eq!(exec.surviving_children, 0);
        assert!(
            exec.diagnostic
                .is_some_and(|tail| tail.contains("backpressure-marker"))
        );
        assert!(exec.usage.wall_seconds >= 0.05);
    }

    #[test]
    fn warm_reply_without_a_delimiter_stops_before_reading_the_rest() {
        use std::io::{BufReader, Read as _};

        let mut reader = BufReader::new(std::io::repeat(b'x').take(80 * 1024 * 1024));
        let error = read_warm_reply(&mut reader).expect_err("oversized frame");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(reader.get_ref().limit() >= 16 * 1024 * 1024);
    }

    #[test]
    fn warm_replies_are_delimited_even_when_coalesced_in_one_read() {
        let mut input = &b"{\"id\":1}\n{\"id\":2}\n"[..];
        assert_eq!(read_warm_reply(&mut input).unwrap(), "{\"id\":1}\n");
        assert_eq!(read_warm_reply(&mut input).unwrap(), "{\"id\":2}\n");
        assert_eq!(
            read_warm_reply(&mut input).unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn warm_rejects_an_unterminated_reply_and_keeps_stderr() {
        let tmp = TempDir::new().expect("tempdir");
        let (comp, profile) = load_python_warm_script_competitor(
            tmp.path(),
            r"import json, sys
print(json.dumps({'type':'ready','protocol':1}), flush=True)
req = json.loads(sys.stdin.readline())
print('truncated-reply', file=sys.stderr, flush=True)
sys.stdout.write(json.dumps({'type':'done','id':req['id'],'result':{'ok':True,'browser_launched':False}}))
",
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
        .expect("ready");
        let exec = session
            .run_trial(backend.as_ref(), "short", &warm_spec(10_000))
            .expect("execution");
        assert!(exec.output.is_none());
        assert!(
            exec.diagnostic
                .is_some_and(|detail| detail.contains("truncated-reply"))
        );
        assert_eq!(session.close().expect("close"), 0);
    }

    #[test]
    fn warm_rejects_malformed_ready_and_keeps_stderr() {
        let tmp = TempDir::new().expect("tempdir");
        let (comp, profile) = load_python_warm_script_competitor(
            tmp.path(),
            "import sys\nprint('bad-handshake', file=sys.stderr, flush=True)\nprint('invalid', flush=True)\n",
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
        .expect("invalid ready");
        assert!(err.to_string().contains("bad-handshake"), "{err}");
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
        let spec = warm_spec(10_000);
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
            "pipe failure diagnostic must include stderr tail, got: {diag}"
        );
    }

    #[cfg(target_os = "linux")]
    #[expect(
        unsafe_code,
        reason = "inspect the test thread's CPU affinity mask via libc::sched_getaffinity (STYLE.md)"
    )]
    fn read_current_thread_affinity() -> (libc::cpu_set_t, Vec<u32>) {
        // SAFETY: `cpu_set_t` is a POD integer bitset where all-zeros is a valid empty set.
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        // SAFETY: `set` is uniquely borrowed and writable for `size_of_val(&set)` bytes.
        let rc = unsafe { libc::sched_getaffinity(0, std::mem::size_of_val(&set), &raw mut set) };
        assert_eq!(
            rc,
            0,
            "sched_getaffinity(0) failed: {}",
            std::io::Error::last_os_error()
        );
        let max_cpus = usize::try_from(libc::CPU_SETSIZE).unwrap_or(0);
        let cpus = (0..max_cpus)
            .filter(|&idx| {
                // SAFETY: `set` was initialized by `sched_getaffinity` and `idx < CPU_SETSIZE`.
                unsafe { libc::CPU_ISSET(idx, &set) }
            })
            .filter_map(|idx| u32::try_from(idx).ok())
            .collect();
        (set, cpus)
    }

    #[cfg(target_os = "linux")]
    struct RestoreThreadAffinity(libc::cpu_set_t);

    #[cfg(target_os = "linux")]
    impl Drop for RestoreThreadAffinity {
        #[expect(
            unsafe_code,
            reason = "restore the test thread's CPU affinity mask on exit or panic (STYLE.md)"
        )]
        fn drop(&mut self) {
            // SAFETY: `self.0` was populated by `sched_getaffinity(0)` for this thread.
            let _ = unsafe {
                libc::sched_setaffinity(0, std::mem::size_of_val(&self.0), &raw const self.0)
            };
        }
    }

    #[cfg(target_os = "linux")]
    #[rstest::rstest]
    #[case::pid_zero(0)]
    #[case::unrepresentable_pid(u32::MAX)]
    fn best_effort_affinity_ignores_invalid_target_pids(#[case] pid: u32) {
        let (before_set, before_cpus) = read_current_thread_affinity();
        let _restore = RestoreThreadAffinity(before_set);
        let target_core = *before_cpus
            .first()
            .expect("test thread affinity mask has at least one CPU");

        crate::platform::linux::apply_warm_child_affinity(pid, &[target_core]);

        let (_, after_cpus) = read_current_thread_affinity();
        assert_eq!(
            after_cpus, before_cpus,
            "invalid target PID {pid} must not retarget the caller thread's CPU affinity"
        );
    }
}
