//! Rootless container runtime detection, launch command construction, and
//! ADR 0127 failure translation for Bridge Sinks (ADRs 0026, 0033 and 0127).
//!
//! All text matching on container runtime output (Podman or Docker CLI) lives
//! inside this module's translation point against literals kept beside
//! [`RuntimeFailure`]. Everywhere else matches on typed variants.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;

use goodfetch_engine::CallError;
use goodfetch_engine::mask::{Masks, Scope};
use goodfetch_engine::plugin_host::process::{PipedProcess, PluginProcess};
use goodfetch_protocol::plugin::{CONFINEMENT_UNAVAILABLE, ConfinementUnavailableDetails};
use goodfetch_protocol::security::SandboxEnvironment;
use serde_json::Value;
use tokio::process::Command;

use crate::plugin_sink;

/// Known container runtime stderr/stdout substrings indicating an unreachable
/// daemon or socket.
const UNREACHABLE_MARKERS: &[&str] = &[
    "cannot connect to the docker daemon",
    "cannot connect to podman",
    "is the docker daemon running",
    "connection refused",
    "dial unix",
    "permission denied while trying to connect",
    "unable to connect to podman",
];

/// Known container runtime stderr/stdout substrings indicating the requested
/// image digest is absent or cannot be pulled.
const IMAGE_ABSENT_MARKERS: &[&str] = &[
    "image not known",
    "no such image",
    "manifest unknown",
    "unable to find image",
    "pull access denied",
    "repository does not exist",
    "requested access to the resource is denied",
    "error initializing source",
];

/// Known container runtime stderr/stdout substrings indicating a container
/// start failure (OCI runtime / mount / seccomp / create error).
const START_FAILURE_MARKERS: &[&str] = &[
    "oci runtime",
    "error creating container",
    "error starting container",
    "executable file not found",
    "invalid mount config",
    "no such file or directory",
    "failed to create shim",
    "crun:",
    "runc:",
];

/// Known container runtime stderr/stdout substrings indicating a rootful
/// runtime refusal.
const ROOTFUL_MARKERS: &[&str] = &[
    "rootless=false",
    "running as root on the host",
    "rootful container runtime",
];

/// Known container stderr markers indicating the container process itself
/// started and exited with an application error.
const CONTAINER_EXIT_MARKERS: &[&str] = &["traceback", "error", "exited", "panic"];

/// Opaque failure text from the container runtime (ADR 0127): kept privately
/// for diagnostics and redacted on both [`fmt::Display`] and [`fmt::Debug`],
/// with no accessor returning `&str` or `String`.
#[derive(Clone)]
pub struct PartyText {
    raw: String,
    masks: Masks,
}

impl PartyText {
    /// Wraps raw container runtime text, redacting any Secrets recorded in
    /// `masks` whenever formatted.
    #[must_use]
    pub fn new(raw: impl Into<String>, masks: Masks) -> Self {
        Self {
            raw: raw.into(),
            masks,
        }
    }

    fn redacted(&self) -> String {
        self.masks.apply(&self.raw, Scope::Kept).into_owned()
    }
}

impl PartialEq for PartyText {
    fn eq(&self, other: &Self) -> bool {
        self.redacted() == other.redacted()
    }
}

impl Eq for PartyText {}

impl fmt::Display for PartyText {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.redacted())
    }
}

impl fmt::Debug for PartyText {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("PartyText")
            .field(&self.redacted())
            .finish()
    }
}

/// Typed failures produced by the Bridge Sink container launcher (ADR 0127).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RuntimeFailure {
    /// No container runtime executable (`podman` or `docker`) was found.
    #[error("no container runtime was found on the host: {0}")]
    RuntimeAbsent(PartyText),
    /// A container runtime was found, but its service/socket is unreachable.
    #[error("container runtime is unreachable: {0}")]
    RuntimeUnreachable(PartyText),
    /// Only a rootful container runtime is available; Bridge Sinks require a
    /// rootless runtime on Linux or a VM-backed desktop/machine runtime on
    /// macOS and Windows (ADR 0033).
    #[error("container runtime `{runtime}` runs as root on the host: {detail}")]
    RootfulRuntime {
        /// Which runtime was detected as rootful.
        runtime: &'static str,
        /// Redacted runtime detail.
        detail: PartyText,
    },
    /// The digest-pinned container image is not present or cannot be pulled.
    #[error("Bridge Sink container image `{image}` is absent: {detail}")]
    ImageAbsent {
        /// The digest-pinned image reference.
        image: String,
        /// Redacted runtime detail.
        detail: PartyText,
    },
    /// The container runtime failed to create or start the container.
    #[error("Bridge Sink container failed to start: {0}")]
    StartFailure(PartyText),
    /// The container started and exited with an error status.
    #[error("Bridge Sink container exited with status {status:?}: {detail}")]
    ContainerExit {
        /// Exit code when available.
        status: Option<i32>,
        /// Redacted stderr output.
        detail: PartyText,
    },
    /// Any container runtime failure outside the known table: kept for
    /// diagnosis, logged at `warn`, and mapped to `sink_unavailable`
    /// (ADR 0127).
    #[error("unrecognized container runtime failure: {0}")]
    Unrecognized(PartyText),
}

impl RuntimeFailure {
    /// Logs a `warn` diagnostic when this failure fell outside the known
    /// runtime failure table (ADR 0127).
    pub(crate) fn log_if_unrecognized(&self, sink_name: &str) {
        if let Self::Unrecognized(detail) = self {
            tracing::warn!(
                sink = %sink_name,
                %detail,
                "Bridge Sink container runtime returned an unrecognized failure"
            );
        }
    }

    /// Maps this typed runtime failure to its catalog [`CallError`] (ADR 0127):
    /// `RootfulRuntime` maps to `confinement_unavailable`; every other variant
    /// maps to `sink_unavailable`, logging `Unrecognized` at `warn`.
    #[must_use]
    pub fn into_call_error(&self, sink_name: &str) -> CallError {
        self.log_if_unrecognized(sink_name);
        match self {
            Self::RootfulRuntime { runtime, .. } => CallError::new(
                &CONFINEMENT_UNAVAILABLE,
                format!(
                    "Bridge Sink `{sink_name}` cannot run under rootful `{runtime}`: a rootless container runtime is required."
                ),
                &ConfinementUnavailableDetails {
                    environment: SandboxEnvironment::Unknown,
                    fix: "install or switch to a rootless container runtime (rootless Podman or rootless Docker on Linux; Docker Desktop or Podman machine on macOS and Windows)".to_owned(),
                },
            ),
            Self::Unrecognized(_)
            | Self::RuntimeAbsent(_)
            | Self::RuntimeUnreachable(_)
            | Self::ImageAbsent { .. }
            | Self::StartFailure(_)
            | Self::ContainerExit { .. } => plugin_sink::unavailable(sink_name),
        }
    }
}

/// Which container runtime CLI backs the launcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeKind {
    /// Rootless Podman (or Podman machine on macOS/Windows).
    Podman,
    /// Rootless Docker (or Docker Desktop on macOS/Windows).
    Docker,
}

impl RuntimeKind {
    /// Executable base name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Podman => "podman",
            Self::Docker => "docker",
        }
    }
}

/// Target host OS classification for rootless runtime verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostOs {
    /// Linux: requires rootless Podman or rootless Docker.
    Linux,
    /// macOS or Windows: requires Docker Desktop or Podman machine (VM-backed).
    DesktopVm,
}

impl HostOs {
    /// Current compile-time host OS class.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "linux") {
            Self::Linux
        } else {
            Self::DesktopVm
        }
    }
}

/// A verified non-root container runtime candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerRuntime {
    /// Whether this runtime speaks Podman or Docker CLI conventions.
    pub kind: RuntimeKind,
    /// Executable path or name invoked behind `plugin_host`'s start interface.
    pub program: PathBuf,
}

/// One candidate runtime executable probed during detection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RuntimeCandidate {
    /// Podman or Docker semantics.
    pub kind: RuntimeKind,
    /// Program name or path.
    pub program: PathBuf,
}

/// Default runtime detection order: Podman first, then Docker.
#[must_use]
pub(crate) fn default_candidates() -> Vec<RuntimeCandidate> {
    vec![
        RuntimeCandidate {
            kind: RuntimeKind::Podman,
            program: PathBuf::from("podman"),
        },
        RuntimeCandidate {
            kind: RuntimeKind::Docker,
            program: PathBuf::from("docker"),
        },
    ]
}

/// Read-only bind mount requested for a Bridge Sink container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReadOnlyMount {
    /// Host file path.
    pub source: PathBuf,
    /// Absolute path inside the container.
    pub destination: String,
}

/// Parameters for launching one confined Bridge Sink container invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ContainerInvocation {
    /// Digest-pinned image reference (`<image>@sha256:<64 hex>`).
    pub(crate) image: String,
    /// Read-only file mounts (configuration file and optional catalog file).
    pub(crate) mounts: Vec<ReadOnlyMount>,
    /// Arguments passed to the container entrypoint/command.
    pub(crate) container_args: Vec<String>,
    /// When `true`, passes `--pull=never` (ADR 0043 `egress.offline`).
    pub(crate) offline: bool,
}

/// Builds the confined CLI arguments for `podman run` or `docker run`
/// (ADRs 0026 and 0033):
/// - `--read-only`: read-only root filesystem;
/// - `--cap-drop=ALL`: every Linux capability dropped;
/// - `--security-opt=no-new-privileges`: no privilege escalation;
/// - runtime's default seccomp profile (never `seccomp=unconfined`);
/// - outgoing network only, with zero published ports and never `--network=host`;
/// - configuration file(s) of released values mounted read-only.
#[must_use]
pub(crate) fn build_run_args(invocation: &ContainerInvocation) -> Vec<String> {
    let mut args = vec![
        "run".to_owned(),
        "--rm".to_owned(),
        "-i".to_owned(),
        "--read-only".to_owned(),
        "--cap-drop=ALL".to_owned(),
        "--security-opt=no-new-privileges".to_owned(),
    ];
    if invocation.offline {
        args.push("--pull=never".to_owned());
    }
    for mount in &invocation.mounts {
        args.push("--mount".to_owned());
        args.push(format!(
            "type=bind,source={},destination={},readonly",
            mount.source.display(),
            mount.destination,
        ));
    }
    args.push(invocation.image.clone());
    args.extend(invocation.container_args.iter().cloned());
    args
}

/// Detects the first rootless container runtime among `candidates`, running
/// `<program> info --format json` behind `plugin_host`'s start interface
/// ([`PluginProcess::run_command`]).
///
/// If a candidate is rootful, detection keeps checking later candidates and
/// refuses with [`RuntimeFailure::RootfulRuntime`] (`confinement_unavailable`)
/// if no rootless runtime is available.
///
/// # Errors
///
/// Typed [`RuntimeFailure`] translated from the candidate probes.
///
/// # Cancel safety
///
/// Dropping the future terminates the in-flight `<runtime> info` probe
/// (`kill_on_drop`) with no persistent side effects.
pub(crate) async fn detect_runtime(
    candidates: &[RuntimeCandidate],
    host_os: HostOs,
    masks: &Masks,
) -> Result<ContainerRuntime, RuntimeFailure> {
    let mut rootful: Option<RuntimeFailure> = None;
    let mut unreachable: Option<RuntimeFailure> = None;
    let mut other_failure: Option<RuntimeFailure> = None;

    for candidate in candidates {
        let mut command = Command::new(&candidate.program);
        command.args(["info", "--format", "json"]);
        match PluginProcess::run_command(command).await {
            Err(error) => {
                let failure = translate_spawn_error(&error, masks);
                match failure {
                    RuntimeFailure::RuntimeAbsent(_) => {}
                    RuntimeFailure::RuntimeUnreachable(_) => {
                        unreachable.get_or_insert(failure);
                    }
                    other => {
                        other_failure.get_or_insert(other);
                    }
                }
            }
            Ok(output) => {
                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let combined = combine_output(&stdout, &stderr);
                    let failure = translate_info_error(candidate.kind, &combined, masks);
                    match failure {
                        RuntimeFailure::RootfulRuntime { .. } => {
                            rootful.get_or_insert(failure);
                        }
                        RuntimeFailure::RuntimeUnreachable(_) => {
                            unreachable.get_or_insert(failure);
                        }
                        other => {
                            other_failure.get_or_insert(other);
                        }
                    }
                    continue;
                }
                let stdout = String::from_utf8_lossy(&output.stdout);
                match verify_rootless_info(candidate.kind, host_os, &stdout, masks) {
                    Ok(()) => {
                        return Ok(ContainerRuntime {
                            kind: candidate.kind,
                            program: candidate.program.clone(),
                        });
                    }
                    Err(failure @ RuntimeFailure::RootfulRuntime { .. }) => {
                        rootful.get_or_insert(failure);
                    }
                    Err(failure) => {
                        other_failure.get_or_insert(failure);
                    }
                }
            }
        }
    }

    if let Some(failure) = rootful {
        return Err(failure);
    }
    if let Some(failure) = unreachable {
        return Err(failure);
    }
    if let Some(failure) = other_failure {
        return Err(failure);
    }
    Err(RuntimeFailure::RuntimeAbsent(PartyText::new(
        "neither podman nor docker was found on PATH",
        masks.clone(),
    )))
}

/// Starts a confined Bridge Sink container behind `plugin_host`'s start
/// interface ([`PluginProcess::start_command`]).
///
/// # Errors
///
/// [`RuntimeFailure`] if the runtime executable cannot be started.
pub(crate) fn start_container(
    runtime: &ContainerRuntime,
    invocation: &ContainerInvocation,
    folder: &Path,
    masks: &Masks,
) -> Result<(PluginProcess, PipedProcess), RuntimeFailure> {
    let args = build_run_args(invocation);
    let mut command = Command::new(&runtime.program);
    command.args(&args);
    PluginProcess::start_command(command, folder.to_path_buf(), runtime.program.clone())
        .map_err(|error| translate_spawn_error(&error, masks))
}

/// Parses `<runtime> info --format json` output and verifies that the runtime
/// does not run as root on the host (ADR 0033).
///
/// # Errors
///
/// [`RuntimeFailure::RootfulRuntime`] when the runtime runs as root on the
/// host, or [`RuntimeFailure::Unrecognized`] when the JSON cannot be read.
pub(crate) fn verify_rootless_info(
    kind: RuntimeKind,
    host_os: HostOs,
    info_json: &str,
    masks: &Masks,
) -> Result<(), RuntimeFailure> {
    let value: Value = serde_json::from_str(info_json).map_err(|error| {
        RuntimeFailure::Unrecognized(PartyText::new(
            format!("{} info returned invalid JSON: {error}", kind.name()),
            masks.clone(),
        ))
    })?;
    let is_safe = match (kind, host_os) {
        (RuntimeKind::Podman, HostOs::Linux) => podman_is_rootless(&value),
        (RuntimeKind::Podman, HostOs::DesktopVm) => {
            podman_is_rootless(&value) || podman_is_machine(&value)
        }
        (RuntimeKind::Docker, HostOs::Linux) => docker_is_rootless(&value),
        (RuntimeKind::Docker, HostOs::DesktopVm) => {
            docker_is_rootless(&value) || docker_is_desktop(&value)
        }
    };
    if is_safe {
        Ok(())
    } else {
        Err(RuntimeFailure::RootfulRuntime {
            runtime: kind.name(),
            detail: PartyText::new(
                format!("{} info reports a rootful runtime on the host", kind.name()),
                masks.clone(),
            ),
        })
    }
}

fn podman_is_rootless(value: &Value) -> bool {
    value
        .pointer("/host/security/rootless")
        .and_then(Value::as_bool)
        == Some(true)
}

fn podman_is_machine(value: &Value) -> bool {
    value
        .pointer("/host/remoteSocket/exists")
        .and_then(Value::as_bool)
        == Some(true)
}

fn docker_is_rootless(value: &Value) -> bool {
    if value.get("Rootless").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    value
        .get("SecurityOptions")
        .and_then(Value::as_array)
        .is_some_and(|options| {
            options.iter().any(|entry| {
                entry.as_str().is_some_and(|text| {
                    text.eq_ignore_ascii_case("rootless")
                        || text.to_ascii_lowercase().contains("name=rootless")
                })
            })
        })
}

fn docker_is_desktop(value: &Value) -> bool {
    let os_is_desktop = value
        .get("OperatingSystem")
        .and_then(Value::as_str)
        .is_some_and(|os| os.to_ascii_lowercase().contains("docker desktop"));
    let name_is_desktop = value
        .get("Name")
        .and_then(Value::as_str)
        .is_some_and(|name| name.eq_ignore_ascii_case("docker-desktop"));
    os_is_desktop || name_is_desktop
}

/// Translates an `io::Error` from spawning the container runtime executable
/// into a typed [`RuntimeFailure`].
#[must_use]
pub(crate) fn translate_spawn_error(error: &io::Error, masks: &Masks) -> RuntimeFailure {
    let detail = PartyText::new(error.to_string(), masks.clone());
    match error.kind() {
        io::ErrorKind::NotFound => RuntimeFailure::RuntimeAbsent(detail),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ConnectionRefused => {
            RuntimeFailure::RuntimeUnreachable(detail)
        }
        _ => RuntimeFailure::StartFailure(detail),
    }
}

/// Translates a non-zero `<runtime> info` failure into a typed
/// [`RuntimeFailure`].
#[must_use]
pub(crate) fn translate_info_error(kind: RuntimeKind, text: &str, masks: &Masks) -> RuntimeFailure {
    let lower = text.to_ascii_lowercase();
    let detail = PartyText::new(text.trim(), masks.clone());
    if matches_any(&lower, ROOTFUL_MARKERS) {
        return RuntimeFailure::RootfulRuntime {
            runtime: kind.name(),
            detail,
        };
    }
    if matches_any(&lower, UNREACHABLE_MARKERS) {
        return RuntimeFailure::RuntimeUnreachable(detail);
    }
    RuntimeFailure::Unrecognized(detail)
}

/// Translates a non-zero `<runtime> run` exit into a typed [`RuntimeFailure`]
/// (ADR 0127 translation point).
#[must_use]
pub(crate) fn translate_run_exit(
    kind: RuntimeKind,
    image: &str,
    status: ExitStatus,
    stderr: &str,
    masks: &Masks,
) -> RuntimeFailure {
    translate_run_exit_code(kind, image, status.code(), stderr, masks)
}

/// Pure translation point over exit code and stderr text (tested directly by
/// the ADR 0127 translation table).
#[must_use]
pub(crate) fn translate_run_exit_code(
    kind: RuntimeKind,
    image: &str,
    code: Option<i32>,
    stderr: &str,
    masks: &Masks,
) -> RuntimeFailure {
    let lower = stderr.to_ascii_lowercase();
    let detail = PartyText::new(stderr.trim(), masks.clone());

    if matches_any(&lower, ROOTFUL_MARKERS) {
        return RuntimeFailure::RootfulRuntime {
            runtime: kind.name(),
            detail,
        };
    }
    if matches_any(&lower, UNREACHABLE_MARKERS) {
        return RuntimeFailure::RuntimeUnreachable(detail);
    }
    if matches_any(&lower, IMAGE_ABSENT_MARKERS) {
        return RuntimeFailure::ImageAbsent {
            image: image.to_owned(),
            detail,
        };
    }
    if matches_any(&lower, START_FAILURE_MARKERS) || matches!(code, Some(125..=127)) {
        return RuntimeFailure::StartFailure(detail);
    }
    if let Some(exit_code) = code
        && exit_code != 0
        && (lower.is_empty() || matches_any(&lower, CONTAINER_EXIT_MARKERS))
    {
        return RuntimeFailure::ContainerExit {
            status: Some(exit_code),
            detail,
        };
    }
    RuntimeFailure::Unrecognized(detail)
}

fn matches_any(lower: &str, markers: &[&str]) -> bool {
    markers.iter().any(|marker| lower.contains(marker))
}

fn combine_output(stdout: &str, stderr: &str) -> String {
    match (stdout.trim(), stderr.trim()) {
        ("", err) => err.to_owned(),
        (out, "") => out.to_owned(),
        (out, err) => format!("{err}\n{out}"),
    }
}
