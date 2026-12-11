//! Cross-platform Valgrind (Callgrind + DHAT) orchestration, output parsing,
//! median-of-3 aggregation for `adblock`-seeded bricks, transparent Linux
//! container routing off Linux, and fail-closed `--require-valgrind` semantics
//! (ADRs 0025, 0071, 0140; spec #4142, #4661).
//!
//! Size: one concern, Valgrind Callgrind/DHAT orchestration, entrypoint
//! `--toggle-collect` scoping, and simultaneous multi-PID DHAT timeline
//! aggregation kept in one cohesive module.
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench is a synchronous host harness invoking valgrind or container CLIs and reading their output files (STYLE.md)"
)]

use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tempfile::TempDir;

use crate::schema::{
    CallgrindAggregation, CallgrindMetrics, DhatMetrics, MicroError, ValgrindStatus,
};
use crate::types::HostError;

const CONTAINER_BIN_MOUNT: &str = "/work/bin";
const CONTAINER_OUT_MOUNT: &str = "/work/out";
const WORKER_VALGRIND_OUT_FILE: &str = "worker-valgrind.json";

/// Binary name of the dedicated `std::alloc::System`-allocated worker used
/// exclusively for Valgrind DHAT heap-measurement runs (spec #4660, #4717).
pub const DHAT_WORKER_BIN_NAME: &str = "goodfetch-bench-dhat-worker";

/// Default Callgrind `--toggle-collect` glob scoping Layer 1 microbenchmark
/// workers (`__worker`) strictly to the measured brick entrypoint (spec #4661, #4695).
pub const MICRO_WORKER_TOGGLE_COLLECT: &str = "*goodfetch_bench::runner::run_measured_brick*";

/// Default Callgrind `--toggle-collect` glob scoping Foxhound Layer 2 ablation
/// workers (`__ablation-worker --product foxhound`) to the measured crawl entrypoint.
pub const FOXHOUND_ABLATION_TOGGLE_COLLECT: &str =
    "*goodfetch_bench::ablation::foxhound::run_foxhound_worker*";

/// Default Callgrind `--toggle-collect` glob scoping Collie Layer 2 ablation
/// workers (`__ablation-worker --product collie`) to the measured page-load entrypoint.
/// Callgrind `--toggle-collect` glob for the Foxhound Attached engine child
/// subprocess (`+attached_ipc` row, `#4695`).
pub const FOXHOUND_ATTACHED_ENGINE_TOGGLE_COLLECT: &str =
    "*goodfetch_bench::ablation::foxhound::run_foxhound_attached_engine*";

/// Callgrind `--toggle-collect` glob for Collie ablation worker entrypoint
/// (not combined with `--trace-children=yes` on external Chromium processes,
/// which never enter this Rust symbol).
pub const COLLIE_ABLATION_TOGGLE_COLLECT: &str =
    "*goodfetch_bench::ablation::collie::run_collie_worker*";

/// Fallback Callgrind `--toggle-collect` glob for generic ablation workers.
pub const ABLATION_WORKER_TOGGLE_COLLECT: &str = "*goodfetch_bench::ablation::run_ablation_worker*";

/// Resolves the Callgrind `--toggle-collect` entrypoint glob(s) for a worker
/// invocation from its subcommand arguments (`__worker` or `__ablation-worker`).
///
/// For Foxhound ablation, includes both `run_foxhound_worker` and the
/// `+attached_ipc` child engine symbol `run_foxhound_attached_engine` so
/// `--trace-children=yes` captures child engine `Ir`. For Collie ablation,
/// returns an empty list because `--trace-children=yes` traces external
/// Chromium processes that never enter `run_collie_worker` (passing
/// `--collect-atstart=no` would zero out all child browser `Ir`).
#[must_use]
pub fn resolve_callgrind_toggle_collect(worker_args_without_out: &[String]) -> Vec<String> {
    match worker_args_without_out.first().map(String::as_str) {
        Some("__worker") => vec![MICRO_WORKER_TOGGLE_COLLECT.to_owned()],
        Some("__ablation-worker") => {
            let product = extract_cli_flag_value(worker_args_without_out, "--product");
            match product {
                Some("foxhound") => vec![
                    FOXHOUND_ABLATION_TOGGLE_COLLECT.to_owned(),
                    FOXHOUND_ATTACHED_ENGINE_TOGGLE_COLLECT.to_owned(),
                ],
                Some("collie") => Vec::new(),
                _ => vec![ABLATION_WORKER_TOGGLE_COLLECT.to_owned()],
            }
        }
        _ => Vec::new(),
    }
}

fn extract_cli_flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let prefix = format!("{flag}=");
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == flag {
            return iter.next().map(String::as_str);
        }
        if let Some(value) = arg.strip_prefix(&prefix) {
            return Some(value);
        }
    }
    None
}

/// Builds the Valgrind Callgrind CLI argument vector, passing `--collect-atstart=no`
/// and one `--toggle-collect=<pattern>` flag per non-empty entrypoint pattern so
/// startup and teardown instructions outside the measured entrypoint are excluded.
#[must_use]
pub fn build_callgrind_args(
    tool_out_path: &str,
    trace_children: bool,
    toggle_collect: &[String],
) -> Vec<String> {
    let mut cg_args = vec![
        "--tool=callgrind".to_owned(),
        "--cache-sim=no".to_owned(),
        "--branch-sim=no".to_owned(),
    ];
    let active_patterns: Vec<&str> = toggle_collect
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();
    if !active_patterns.is_empty() {
        cg_args.push("--collect-atstart=no".to_owned());
        for pattern in active_patterns {
            cg_args.push(format!("--toggle-collect={pattern}"));
        }
    }
    cg_args.push(format!("--callgrind-out-file={tool_out_path}"));
    if trace_children {
        cg_args.push("--trace-children=yes".to_owned());
    }
    cg_args
}

/// Resolves the dedicated `System`-allocated DHAT worker executable alongside
/// `worker_program`, returning `None` when no sibling binary is present
/// (never falling back to `MiMalloc` `worker_program`, #4717).
#[must_use]
pub fn resolve_dhat_worker_sibling(worker_program: &Path) -> Option<PathBuf> {
    let sibling_name = format!("{DHAT_WORKER_BIN_NAME}{}", std::env::consts::EXE_SUFFIX);
    let parent = worker_program.parent()?;
    let candidate = parent.join(sibling_name);
    candidate.is_file().then_some(candidate)
}

/// Policy controlling Valgrind Callgrind/DHAT execution on counted runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ValgrindPolicy {
    /// Run Valgrind when available (native Linux or container), otherwise record `unsupported_on_os`.
    #[default]
    Auto,
    /// Fail closed with `unsupported_on_os("valgrind")` if Valgrind is unavailable.
    Require,
    /// Skip Valgrind execution and report native structural counters only.
    Skip,
}

/// Configuration governing how Valgrind Callgrind and DHAT execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValgrindConfig {
    /// Execution policy (`Auto`, `Require`, or `Skip`).
    pub policy: ValgrindPolicy,
    /// Explicit path override for the `valgrind` binary (defaults to `"valgrind"` on PATH).
    pub valgrind_bin: Option<PathBuf>,
    /// Optional container image for transparent Linux container routing off Linux
    /// (for example `ghcr.io/goodfetch/valgrind:latest`).
    pub container_image: Option<String>,
    /// Cargo build profile label recorded in [`CallgrindMetrics::build_profile`].
    pub build_profile: String,
    /// Whether this brick relies on `adblock` hash seeding and must use median-of-3 Callgrind.
    pub adblock_seeded: bool,
    /// Whether Valgrind should pass `--trace-children=yes` and sum child process
    /// outputs (required for multi-process workloads such as Attached engine IPC
    /// and Collie Chrome runs).
    pub trace_children: bool,
}

/// Active Valgrind execution transport resolved for the current host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ValgrindTransport {
    /// Native Linux `valgrind` binary on this host.
    NativeLinux {
        /// Path or command name of `valgrind`.
        binary: PathBuf,
        /// Version string reported by `valgrind --version`.
        version: String,
    },
    /// Transparent Linux container routing via `docker` or `podman`.
    ContainerLinux {
        /// Container CLI (`docker` or `podman`).
        runtime: String,
        /// Linux image containing `valgrind`.
        image: String,
    },
}

/// Combined Callgrind + DHAT outcome for one counted brick run.
#[derive(Clone, Debug, PartialEq)]
pub struct ValgrindOutcome {
    /// Callgrind instruction count readings, when Valgrind ran.
    pub callgrind: Option<CallgrindMetrics>,
    /// DHAT heap allocation readings, when Valgrind ran.
    pub dhat: Option<DhatMetrics>,
    /// Availability or routing status disclosed in the artifact.
    pub status: ValgrindStatus,
}

/// Resolves whether Valgrind can run natively on Linux, via a Linux container
/// runtime, or is unsupported on the active OS.
///
/// # Errors
///
/// Returns [`HostError::UnsupportedOnOs`] (`unsupported_on_os("valgrind")`) when
/// `config.policy` is [`ValgrindPolicy::Require`] and neither native Valgrind
/// nor container routing is available.
pub fn resolve_transport(
    config: &ValgrindConfig,
) -> Result<Result<ValgrindTransport, ValgrindStatus>, MicroError> {
    if config.policy == ValgrindPolicy::Skip {
        return Ok(Err(ValgrindStatus::Skipped {
            reason: "skipped by --skip-valgrind".to_owned(),
        }));
    }

    let binary = config
        .valgrind_bin
        .clone()
        .unwrap_or_else(|| PathBuf::from("valgrind"));

    if cfg!(target_os = "linux")
        && let Some(version) = probe_binary_version(&binary, &["--version"])
    {
        return Ok(Ok(ValgrindTransport::NativeLinux { binary, version }));
    }

    if let Some(image) = config.container_image.as_ref() {
        for runtime in ["docker", "podman"] {
            if probe_binary_version(Path::new(runtime), &["--version"]).is_some() {
                return Ok(Ok(ValgrindTransport::ContainerLinux {
                    runtime: runtime.to_owned(),
                    image: image.clone(),
                }));
            }
        }
    }

    let os = std::env::consts::OS.to_owned();
    let reason = if cfg!(target_os = "linux") {
        format!(
            "valgrind binary `{}` was not found or failed `--version`",
            binary.display()
        )
    } else {
        "native Valgrind is Linux-only and no Linux container fallback (`--valgrind-container-image`) is available".to_owned()
    };

    if config.policy == ValgrindPolicy::Require {
        return Err(MicroError::Host(HostError::UnsupportedOnOs {
            capability: "valgrind".to_owned(),
            os,
            detail: reason,
        }));
    }

    Ok(Err(ValgrindStatus::UnsupportedOnOs { os, reason }))
}

/// Executes Callgrind (1 run, or median-of-3 when `config.adblock_seeded`) and
/// DHAT against `worker_program` + `worker_args_without_out` in the unified
/// `bench` profile.
///
/// `worker_args_without_out` must omit `--out <path>`: this function appends
/// `--out` pointing inside its mounted scratch directory (using POSIX container
/// paths under [`ValgrindTransport::ContainerLinux`]).
///
/// # Errors
///
/// Returns [`MicroError::Host`] (`UnsupportedOnOs`) if `--require-valgrind` is
/// set without an available transport or when container routing is given a
/// non-ELF worker binary, or [`MicroError::WorkerFailed`] if Valgrind exits
/// non-zero or produces unparsable output.
pub fn run_callgrind_and_dhat(
    brick_id: &str,
    worker_program: &Path,
    worker_args_without_out: &[String],
    units_completed: u64,
    config: &ValgrindConfig,
) -> Result<ValgrindOutcome, MicroError> {
    let transport = match resolve_transport(config)? {
        Ok(transport) => transport,
        Err(status) => {
            return Ok(ValgrindOutcome {
                callgrind: None,
                dhat: None,
                status,
            });
        }
    };
    let dhat_worker =
        resolve_dhat_worker_sibling(worker_program).ok_or_else(|| MicroError::WorkerFailed {
            brick: brick_id.to_owned(),
            detail: format!(
                "dedicated System-allocated DHAT worker `{DHAT_WORKER_BIN_NAME}` not found alongside `{}`; refusing to fall back to MiMalloc worker (build `--bin {DHAT_WORKER_BIN_NAME}` or pass `--dhat-worker-bin`)",
                worker_program.display()
            ),
        })?;
    run_callgrind_and_dhat_with_transport(
        brick_id,
        transport,
        worker_program,
        &dhat_worker,
        worker_args_without_out,
        units_completed,
        config,
    )
}

/// Executes Callgrind against `callgrind_worker_program` (Goodfetch's shipped
/// `MiMalloc` harness binary) and DHAT against `dhat_worker_program` (the
/// dedicated `System`-allocated worker binary, #4717).
///
/// # Errors
///
/// Returns [`MicroError::Host`] (`UnsupportedOnOs`) if `--require-valgrind` is
/// set without an available transport or when container routing is given a
/// non-ELF worker binary, or [`MicroError::WorkerFailed`] if `dhat_worker_program`
/// is missing, Valgrind exits non-zero, or output is unparsable.
pub fn run_callgrind_and_dhat_with_dhat_worker(
    brick_id: &str,
    callgrind_worker_program: &Path,
    dhat_worker_program: &Path,
    worker_args_without_out: &[String],
    units_completed: u64,
    config: &ValgrindConfig,
) -> Result<ValgrindOutcome, MicroError> {
    let transport = match resolve_transport(config)? {
        Ok(transport) => transport,
        Err(status) => {
            return Ok(ValgrindOutcome {
                callgrind: None,
                dhat: None,
                status,
            });
        }
    };
    if !dhat_worker_program.is_file() {
        return Err(MicroError::WorkerFailed {
            brick: brick_id.to_owned(),
            detail: format!(
                "dedicated System-allocated DHAT worker `{}` does not exist; refusing to fall back to MiMalloc worker",
                dhat_worker_program.display()
            ),
        });
    }
    run_callgrind_and_dhat_with_transport(
        brick_id,
        transport,
        callgrind_worker_program,
        dhat_worker_program,
        worker_args_without_out,
        units_completed,
        config,
    )
}

fn run_callgrind_and_dhat_with_transport(
    brick_id: &str,
    transport: ValgrindTransport,
    callgrind_worker_program: &Path,
    dhat_worker_program: &Path,
    worker_args_without_out: &[String],
    units_completed: u64,
    config: &ValgrindConfig,
) -> Result<ValgrindOutcome, MicroError> {
    if matches!(transport, ValgrindTransport::ContainerLinux { .. }) {
        for candidate in [callgrind_worker_program, dhat_worker_program] {
            if !is_linux_elf_binary(candidate) {
                let os = std::env::consts::OS.to_owned();
                let detail = format!(
                    "container Valgrind requires a Linux ELF worker binary, but `{}` is not an ELF executable (supply a Linux ELF binary via `--counted-worker-bin` / `--dhat-worker-bin`)",
                    candidate.display()
                );
                if config.policy == ValgrindPolicy::Require {
                    return Err(MicroError::Host(HostError::UnsupportedOnOs {
                        capability: "valgrind".to_owned(),
                        os,
                        detail,
                    }));
                }
                return Ok(ValgrindOutcome {
                    callgrind: None,
                    dhat: None,
                    status: ValgrindStatus::UnsupportedOnOs { os, reason: detail },
                });
            }
        }
    }

    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temporary directory for Valgrind Callgrind/DHAT outputs".to_owned(),
        source,
    })?;

    let callgrind = run_callgrind_samples(
        brick_id,
        &transport,
        callgrind_worker_program,
        worker_args_without_out,
        tmp.path(),
        config,
    )?;
    let dhat = run_dhat_sample(
        brick_id,
        &transport,
        dhat_worker_program,
        worker_args_without_out,
        tmp.path(),
        units_completed,
        config.trace_children,
    )?;

    let status = match transport {
        ValgrindTransport::NativeLinux { version, .. } => ValgrindStatus::NativeLinux { version },
        ValgrindTransport::ContainerLinux { runtime, image } => {
            ValgrindStatus::ContainerLinux { runtime, image }
        }
    };

    Ok(ValgrindOutcome {
        callgrind: Some(callgrind),
        dhat: Some(dhat),
        status,
    })
}

fn run_callgrind_samples(
    brick_id: &str,
    transport: &ValgrindTransport,
    worker_program: &Path,
    worker_args_without_out: &[String],
    scratch_dir: &Path,
    config: &ValgrindConfig,
) -> Result<CallgrindMetrics, MicroError> {
    let (runs, aggregation) = if config.adblock_seeded {
        (3u32, CallgrindAggregation::MedianOf3)
    } else {
        (1u32, CallgrindAggregation::Single)
    };

    let toggle_collect = resolve_callgrind_toggle_collect(worker_args_without_out);
    let mut samples = Vec::with_capacity(usize::try_from(runs).unwrap_or(1));
    for run_index in 0..runs {
        let prefix = format!("callgrind-{run_index}");
        let out_name = if config.trace_children {
            format!("{prefix}-%p.out")
        } else {
            format!("{prefix}.out")
        };
        let tool_out_path = tool_output_path(transport, scratch_dir, &out_name);
        let cg_args = build_callgrind_args(&tool_out_path, config.trace_children, &toggle_collect);
        run_valgrind_command(
            brick_id,
            transport,
            &cg_args,
            worker_program,
            worker_args_without_out,
            scratch_dir,
        )?;
        let ir = if config.trace_children {
            sum_callgrind_outputs(scratch_dir, &prefix, brick_id)?
        } else {
            let host_out_file = scratch_dir.join(&out_name);
            let raw = std::fs::read_to_string(&host_out_file).map_err(|source| MicroError::Io {
                context: format!("reading Callgrind output `{}`", host_out_file.display()),
                source,
            })?;
            parse_callgrind_summary_ir(&raw).ok_or_else(|| MicroError::WorkerFailed {
                brick: brick_id.to_owned(),
                detail: format!(
                    "failed to parse Callgrind `summary:` Ir from `{}`",
                    host_out_file.display()
                ),
            })?
        };
        samples.push(ir);
    }

    let ir = median_u64(&samples);
    Ok(CallgrindMetrics {
        ir,
        runs,
        aggregation,
        raw_ir_samples: samples,
        build_profile: config.build_profile.clone(),
        toggle_collect,
    })
}

fn sum_callgrind_outputs(
    scratch_dir: &Path,
    prefix: &str,
    brick_id: &str,
) -> Result<u64, MicroError> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(scratch_dir).map_err(|source| MicroError::Io {
        context: format!(
            "listing Callgrind multi-PID outputs in `{}`",
            scratch_dir.display()
        ),
        source,
    })? {
        let path = entry
            .map_err(|source| MicroError::Io {
                context: "iterating Callgrind output dir".to_owned(),
                source,
            })?
            .path();
        if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
            n.starts_with(prefix) && Path::new(n).extension().is_some_and(|e| e == "out")
        }) {
            files.push(path);
        }
    }
    if files.is_empty() {
        return Err(MicroError::WorkerFailed {
            brick: brick_id.to_owned(),
            detail: format!(
                "no Callgrind multi-PID outputs matching `{prefix}*.out` in `{}`",
                scratch_dir.display()
            ),
        });
    }
    let mut total_ir = 0u64;
    for path in files {
        let raw = std::fs::read_to_string(&path).map_err(|source| MicroError::Io {
            context: format!("reading Callgrind output `{}`", path.display()),
            source,
        })?;
        let ir = parse_callgrind_summary_ir(&raw).ok_or_else(|| MicroError::WorkerFailed {
            brick: brick_id.to_owned(),
            detail: format!(
                "failed to parse Callgrind `summary:` Ir from `{}`",
                path.display()
            ),
        })?;
        total_ir = total_ir.saturating_add(ir);
    }
    Ok(total_ir)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "allocation bytes per unit are floating-point ratios for reporting"
)]
fn run_dhat_sample(
    brick_id: &str,
    transport: &ValgrindTransport,
    worker_program: &Path,
    worker_args_without_out: &[String],
    scratch_dir: &Path,
    units_completed: u64,
    trace_children: bool,
) -> Result<DhatMetrics, MicroError> {
    let dhat_name = if trace_children {
        "dhat-%p.json"
    } else {
        "dhat.json"
    };
    let tool_dhat_path = tool_output_path(transport, scratch_dir, dhat_name);
    let mut dhat_args = vec![
        "--tool=dhat".to_owned(),
        format!("--dhat-out-file={tool_dhat_path}"),
    ];
    if trace_children {
        dhat_args.push("--trace-children=yes".to_owned());
    }
    run_valgrind_command(
        brick_id,
        transport,
        &dhat_args,
        worker_program,
        worker_args_without_out,
        scratch_dir,
    )?;
    let (allocs, total_bytes, peak_bytes) = if trace_children {
        sum_dhat_outputs(scratch_dir, brick_id)?
    } else {
        let host_dhat_file = scratch_dir.join(dhat_name);
        let dhat_raw =
            std::fs::read_to_string(&host_dhat_file).map_err(|source| MicroError::Io {
                context: format!("reading DHAT output `{}`", host_dhat_file.display()),
                source,
            })?;
        parse_dhat_summary(&dhat_raw).ok_or_else(|| MicroError::WorkerFailed {
            brick: brick_id.to_owned(),
            detail: format!(
                "failed to parse DHAT JSON summary from `{}`",
                host_dhat_file.display()
            ),
        })?
    };
    let divisor = units_completed.max(1) as f64;
    Ok(DhatMetrics {
        allocs,
        total_bytes,
        peak_bytes,
        bytes_per_unit: total_bytes as f64 / divisor,
    })
}

fn sum_dhat_outputs(scratch_dir: &Path, brick_id: &str) -> Result<(u64, u64, u64), MicroError> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(scratch_dir).map_err(|source| MicroError::Io {
        context: format!(
            "listing DHAT multi-PID outputs in `{}`",
            scratch_dir.display()
        ),
        source,
    })? {
        let path = entry
            .map_err(|source| MicroError::Io {
                context: "iterating DHAT output dir".to_owned(),
                source,
            })?
            .path();
        if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
            n.starts_with("dhat-") && Path::new(n).extension().is_some_and(|e| e == "json")
        }) {
            files.push(path);
        }
    }
    if files.is_empty() {
        return Err(MicroError::WorkerFailed {
            brick: brick_id.to_owned(),
            detail: format!(
                "no DHAT multi-PID outputs matching `dhat-*.json` in `{}`",
                scratch_dir.display()
            ),
        });
    }
    let mut profiles = Vec::with_capacity(files.len());
    for path in files {
        let raw = std::fs::read_to_string(&path).map_err(|source| MicroError::Io {
            context: format!("reading DHAT output `{}`", path.display()),
            source,
        })?;
        let profile = parse_dhat_process_profile(&raw).ok_or_else(|| MicroError::WorkerFailed {
            brick: brick_id.to_owned(),
            detail: format!(
                "failed to parse DHAT JSON summary from `{}`",
                path.display()
            ),
        })?;
        profiles.push(profile);
    }
    Ok(aggregate_dhat_simultaneous_peak(&profiles))
}

/// Checks whether `path` begins with the 4-byte Linux ELF magic header (`\x7fELF`).
#[must_use]
pub fn is_linux_elf_binary(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).is_ok() && magic == *b"\x7fELF"
}

fn tool_output_path(transport: &ValgrindTransport, scratch_dir: &Path, filename: &str) -> String {
    match transport {
        ValgrindTransport::NativeLinux { .. } => scratch_dir.join(filename).display().to_string(),
        ValgrindTransport::ContainerLinux { .. } => format!("{CONTAINER_OUT_MOUNT}/{filename}"),
    }
}

fn build_valgrind_invocation(
    transport: &ValgrindTransport,
    valgrind_args: &[String],
    worker_program: &Path,
    worker_args_without_out: &[String],
    scratch_dir: &Path,
) -> Result<Command, MicroError> {
    let worker_out = tool_output_path(transport, scratch_dir, WORKER_VALGRIND_OUT_FILE);
    match transport {
        ValgrindTransport::NativeLinux { binary, .. } => {
            let mut c = Command::new(binary);
            c.args(valgrind_args);
            c.arg(worker_program);
            c.args(worker_args_without_out);
            c.args(["--out", &worker_out]);
            Ok(c)
        }
        ValgrindTransport::ContainerLinux { runtime, image } => {
            let exe_name = worker_program
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .ok_or_else(|| {
                    MicroError::InvalidArgument(format!(
                        "worker program `{}` has no valid UTF-8 file name for container mount",
                        worker_program.display()
                    ))
                })?;
            let bin_parent = worker_program.parent().ok_or_else(|| {
                MicroError::InvalidArgument(format!(
                    "worker program `{}` has no parent directory for container mount",
                    worker_program.display()
                ))
            })?;
            let mut c = Command::new(runtime);
            c.args([
                "run",
                "--rm",
                "--mount",
                &format!(
                    "type=bind,source={},target={CONTAINER_BIN_MOUNT},readonly",
                    bin_parent.display()
                ),
                "--mount",
                &format!(
                    "type=bind,source={},target={CONTAINER_OUT_MOUNT}",
                    scratch_dir.display()
                ),
            ]);
            c.arg(image);
            c.arg("valgrind");
            c.args(valgrind_args);
            c.arg(format!("{CONTAINER_BIN_MOUNT}/{exe_name}"));
            c.args(worker_args_without_out);
            c.args(["--out", &worker_out]);
            Ok(c)
        }
    }
}

fn run_valgrind_command(
    brick_id: &str,
    transport: &ValgrindTransport,
    valgrind_args: &[String],
    worker_program: &Path,
    worker_args_without_out: &[String],
    scratch_dir: &Path,
) -> Result<(), MicroError> {
    let mut cmd = build_valgrind_invocation(
        transport,
        valgrind_args,
        worker_program,
        worker_args_without_out,
        scratch_dir,
    )?;

    let output = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|source| MicroError::Io {
            context: format!("spawning Valgrind for `{brick_id}`"),
            source,
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let trimmed: String = stderr.lines().take(8).collect::<Vec<_>>().join(" | ");
        return Err(MicroError::WorkerFailed {
            brick: brick_id.to_owned(),
            detail: format!("valgrind exited with {}: {trimmed}", output.status),
        });
    }
    Ok(())
}

/// Parses the total instruction count (`Ir`) from a Callgrind output file's
/// `summary:` line.
#[must_use]
pub fn parse_callgrind_summary_ir(raw: &str) -> Option<u64> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("summary:") {
            let first_token = rest.split_whitespace().next()?;
            return first_token.parse::<u64>().ok();
        }
    }
    None
}

/// Parsed single-process DHAT profile including aligned lifetime timestamps and
/// piecewise-linear live-heap timeline for simultaneous multi-PID peak aggregation
/// (spec #4661, #4695).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DhatProcessProfile {
    /// Process ID recorded by DHAT, when present.
    pub pid: Option<u32>,
    /// Total heap allocation blocks (`sum(pp.tbk)`).
    pub allocs: u64,
    /// Total cumulative bytes allocated (`sum(pp.tb)`).
    pub total_bytes: u64,
    /// Process-local global peak live bytes (`sum(pp.gb)`, fallback `max(pp.mb)`).
    pub peak_bytes: u64,
    /// Bytes still live at process exit (`sum(pp.fb)`).
    pub end_bytes: u64,
    /// Process start timestamp (`t_start` / `ts`, default `0`).
    pub t_start: u64,
    /// Timestamp of process-local global peak (`tg`).
    pub t_gmax: u64,
    /// Timestamp of process exit (`te`).
    pub t_end: u64,
    /// Sorted `(timestamp, live_bytes)` vertices describing this process's live heap
    /// over `[t_start, t_end]`. Outside this interval live bytes are `0`.
    pub timeline: Vec<(u64, u64)>,
}

impl DhatProcessProfile {
    /// Evaluates this process's live heap bytes at timestamp `t`, returning `0`
    /// outside its active lifetime `[first_t, last_t]` and linearly interpolating
    /// between adjacent timeline vertices with overflow-safe integer arithmetic.
    #[must_use]
    pub fn live_bytes_at(&self, t: u64) -> u64 {
        let Some(&(first_t, _)) = self.timeline.first() else {
            return 0;
        };
        let Some(&(last_t, _)) = self.timeline.last() else {
            return 0;
        };
        if t < first_t || t > last_t {
            return 0;
        }

        let mut exact_max: Option<u64> = None;
        let mut prev: Option<(u64, u64)> = None;
        for &(vt, vb) in &self.timeline {
            if vt == t {
                exact_max = Some(exact_max.map_or(vb, |cur| cur.max(vb)));
            } else if vt < t {
                prev = Some((vt, vb));
            } else if let Some(exact) = exact_max {
                return exact;
            } else if let Some((t0, b0)) = prev {
                return interpolate_u64(t0, b0, vt, vb, t);
            } else {
                return 0;
            }
        }
        exact_max.unwrap_or(0)
    }
}

fn interpolate_u64(t0: u64, b0: u64, t1: u64, b1: u64, t: u64) -> u64 {
    let span = u128::from(t1.saturating_sub(t0));
    if span == 0 {
        return b0.max(b1);
    }
    let dt = u128::from(t.saturating_sub(t0));
    if b1 >= b0 {
        let delta = u64::try_from((u128::from(b1 - b0) * dt) / span).unwrap_or(u64::MAX);
        b0.saturating_add(delta)
    } else {
        let delta = u64::try_from((u128::from(b0 - b1) * dt) / span).unwrap_or(u64::MAX);
        b0.saturating_sub(delta)
    }
}

fn parse_explicit_dhat_timeline(value: &serde_json::Value) -> Option<Vec<(u64, u64)>> {
    let arr = value
        .get("timeline")
        .or_else(|| value.get("samples"))
        .and_then(serde_json::Value::as_array)?;
    let mut points = Vec::with_capacity(arr.len());
    for entry in arr {
        if let Some(pair) = entry.as_array()
            && pair.len() == 2
        {
            let t = pair[0].as_u64()?;
            let b = pair[1].as_u64()?;
            points.push((t, b));
        } else {
            let obj = entry.as_object()?;
            let t = obj.get("t").and_then(serde_json::Value::as_u64)?;
            let b = obj
                .get("bytes")
                .or_else(|| obj.get("live_bytes"))
                .and_then(serde_json::Value::as_u64)?;
            points.push((t, b));
        }
    }
    if points.is_empty() {
        return None;
    }
    points.sort_by_key(|&(t, _)| t);
    Some(points)
}

fn build_dhat_timeline_from_extrema(
    t_start: u64,
    t_gmax: u64,
    t_end: u64,
    peak_bytes: u64,
    end_bytes: u64,
) -> Vec<(u64, u64)> {
    let mut points = Vec::with_capacity(3);
    if t_gmax == t_start {
        points.push((t_start, peak_bytes));
    } else {
        points.push((t_start, 0));
        points.push((t_gmax, peak_bytes));
    }
    if t_end > t_gmax {
        points.push((t_end, end_bytes));
    } else if end_bytes > peak_bytes
        && let Some(last) = points.last_mut()
    {
        last.1 = end_bytes;
    }
    points
}

/// Parses DHAT JSON output (`dhatFileVersion: 2`) into a timestamped
/// [`DhatProcessProfile`] suitable for simultaneous multi-PID peak aggregation.
#[must_use]
pub fn parse_dhat_process_profile(raw: &str) -> Option<DhatProcessProfile> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let pps = value.get("pps")?.as_array()?;
    let mut total_blocks = 0u64;
    let mut total_bytes = 0u64;
    let mut peak_bytes = 0u64;
    let mut end_bytes = 0u64;
    for pp in pps {
        total_blocks = total_blocks.saturating_add(
            pp.get("tbk")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
        );
        total_bytes = total_bytes.saturating_add(
            pp.get("tb")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
        );
        // DHAT records per-PP max bytes (`mb`); sum of `gb` (bytes at global max `t-gmax`)
        // gives the exact global peak live bytes when `gb` is present, falling back to max `mb`.
        let gb = pp
            .get("gb")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        peak_bytes = peak_bytes.saturating_add(gb);
        let fb = pp
            .get("fb")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        end_bytes = end_bytes.saturating_add(fb);
    }
    if peak_bytes == 0 {
        peak_bytes = pps
            .iter()
            .filter_map(|pp| pp.get("mb").and_then(serde_json::Value::as_u64))
            .max()
            .unwrap_or(0);
    }

    let pid = value
        .get("pid")
        .and_then(serde_json::Value::as_u64)
        .and_then(|p| u32::try_from(p).ok());
    let explicit_timeline = parse_explicit_dhat_timeline(&value);
    let t_start = value
        .get("t_start")
        .or_else(|| value.get("ts"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let parsed_gmax = value.get("tg").and_then(serde_json::Value::as_u64);
    let parsed_end = value.get("te").and_then(serde_json::Value::as_u64);

    let (t_start, t_gmax, t_end, timeline) = if let Some(tl) = explicit_timeline {
        let first_t = tl.first().map_or(t_start, |&(t, _)| t);
        let last_t = tl.last().map_or(first_t, |&(t, _)| t);
        let (peak_t, tl_peak) = tl
            .iter()
            .copied()
            .max_by_key(|&(_, b)| b)
            .unwrap_or((first_t, peak_bytes));
        peak_bytes = peak_bytes.max(tl_peak);
        (
            first_t,
            parsed_gmax.unwrap_or(peak_t),
            parsed_end.unwrap_or(last_t),
            tl,
        )
    } else {
        let t_gmax = parsed_gmax.unwrap_or(t_start).max(t_start);
        let t_end = parsed_end.unwrap_or(t_gmax).max(t_gmax);
        let tl = build_dhat_timeline_from_extrema(t_start, t_gmax, t_end, peak_bytes, end_bytes);
        (t_start, t_gmax, t_end, tl)
    };

    Some(DhatProcessProfile {
        pid,
        allocs: total_blocks,
        total_bytes,
        peak_bytes,
        end_bytes,
        t_start,
        t_gmax,
        t_end,
        timeline,
    })
}

/// Aggregates multiple per-PID DHAT profiles into `(total_allocs, total_bytes, simultaneous_peak_bytes)`.
///
/// Allocations (`allocs`) and cumulative bytes (`total_bytes`) sum across all
/// processes, whereas `simultaneous_peak_bytes` evaluates the sum of live bytes
/// at every aligned vertex timestamp across all process timelines — never naively
/// summing disjoint per-PID maxima (spec #4661, #4695).
#[must_use]
pub fn aggregate_dhat_simultaneous_peak(profiles: &[DhatProcessProfile]) -> (u64, u64, u64) {
    let mut total_allocs = 0u64;
    let mut total_bytes = 0u64;
    let mut timestamps = BTreeSet::new();
    for profile in profiles {
        total_allocs = total_allocs.saturating_add(profile.allocs);
        total_bytes = total_bytes.saturating_add(profile.total_bytes);
        for &(t, _) in &profile.timeline {
            timestamps.insert(t);
        }
    }

    let mut simultaneous_peak = 0u64;
    for t in timestamps {
        let mut live_at_t = 0u64;
        for profile in profiles {
            live_at_t = live_at_t.saturating_add(profile.live_bytes_at(t));
        }
        simultaneous_peak = simultaneous_peak.max(live_at_t);
    }

    (total_allocs, total_bytes, simultaneous_peak)
}

/// Parses DHAT JSON output (`dhatFileVersion: 2`) into `(allocs, total_bytes, peak_bytes)`.
///
/// Aggregates `tbk` (total blocks), `tb` (total bytes), and `gb` (bytes at global max `tg`,
/// falling back to max `mb`) across all program points (`pps`).
#[must_use]
pub fn parse_dhat_summary(raw: &str) -> Option<(u64, u64, u64)> {
    let profile = parse_dhat_process_profile(raw)?;
    Some((profile.allocs, profile.total_bytes, profile.peak_bytes))
}

/// Computes the exact median of a non-empty `u64` slice (for median-of-3 Callgrind).
#[must_use]
pub fn median_u64(samples: &[u64]) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        sorted[mid - 1].midpoint(sorted[mid])
    }
}

fn probe_binary_version(binary: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        Some("available".to_owned())
    } else {
        Some(line.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_callgrind_summary_and_median_of_3() {
        let sample = "# callgrind format\nevents: Ir\nsummary: 42819012\n";
        assert_eq!(parse_callgrind_summary_ir(sample), Some(42_819_012));
        assert_eq!(median_u64(&[105, 99, 102]), 102);
        assert_eq!(median_u64(&[10, 20, 30, 40]), 25);
    }

    #[test]
    fn parses_dhat_v2_json_summary() {
        let sample = r#"{
            "dhatFileVersion": 2,
            "mode": "heap",
            "pps": [
                {"tb": 4096, "tbk": 4, "mb": 2048, "gb": 1024},
                {"tb": 8192, "tbk": 8, "mb": 4096, "gb": 2048}
            ]
        }"#;
        assert_eq!(parse_dhat_summary(sample), Some((12, 12_288, 3_072)));
    }

    #[test]
    fn require_valgrind_fails_closed_when_binary_is_missing() {
        let config = ValgrindConfig {
            policy: ValgrindPolicy::Require,
            valgrind_bin: Some(PathBuf::from("/nonexistent-goodfetch-valgrind-bin")),
            container_image: None,
            build_profile: "bench".to_owned(),
            adblock_seeded: false,
            trace_children: false,
        };
        let err = resolve_transport(&config).expect_err("must fail closed");
        match err {
            MicroError::Host(HostError::UnsupportedOnOs { capability, .. }) => {
                assert_eq!(capability, "valgrind");
            }
            other => panic!("expected UnsupportedOnOs(valgrind), got {other:?}"),
        }
    }

    #[test]
    fn container_invocation_uses_fixed_posix_mounts_and_rewritten_out_path() {
        let transport = ValgrindTransport::ContainerLinux {
            runtime: "docker".to_owned(),
            image: "ghcr.io/goodfetch/valgrind:latest".to_owned(),
        };
        let scratch = Path::new("/tmp/valgrind-scratch");
        let worker = Path::new("/opt/bench/goodfetch-bench");
        let cg_out = tool_output_path(&transport, scratch, "callgrind-0.out");
        assert_eq!(cg_out, "/work/out/callgrind-0.out");

        let cmd = build_valgrind_invocation(
            &transport,
            &[
                "--tool=callgrind".to_owned(),
                format!("--callgrind-out-file={cg_out}"),
            ],
            worker,
            &[
                "__worker".to_owned(),
                "--brick".to_owned(),
                "synthetic/cpu-bound".to_owned(),
                "--mode".to_owned(),
                "counted".to_owned(),
            ],
            scratch,
        )
        .expect("build container command");
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().any(|a| a.contains("target=/work/bin,readonly")));
        assert!(args.iter().any(|a| a.contains("target=/work/out")));
        assert!(args.contains(&"/work/bin/goodfetch-bench".to_owned()));
        assert!(args.contains(&"/work/out/worker-valgrind.json".to_owned()));
    }

    #[test]
    fn detects_linux_elf_magic_bytes() {
        let dir = TempDir::new().expect("temp dir");
        let elf = dir.path().join("worker-elf");
        std::fs::write(&elf, b"\x7fELF\x02\x01\x01\x00").expect("write elf");
        assert!(is_linux_elf_binary(&elf));

        let pe = dir.path().join("worker.exe");
        std::fs::write(&pe, b"MZ\x90\x00\x03\x00").expect("write pe");
        assert!(!is_linux_elf_binary(&pe));
    }

    #[test]
    fn missing_dhat_worker_sibling_fails_closed_after_transport_resolution() {
        let dir = TempDir::new().expect("temp dir");
        let worker = dir.path().join("goodfetch-bench");
        std::fs::write(&worker, b"fake-worker").expect("write fake worker");

        assert_eq!(
            resolve_dhat_worker_sibling(&worker),
            None,
            "missing sibling must return None without falling back to MiMalloc worker"
        );

        // Skip policy still resolves transport first and returns Skipped cleanly.
        let skip_cfg = ValgrindConfig {
            policy: ValgrindPolicy::Skip,
            valgrind_bin: None,
            container_image: None,
            build_profile: "bench".to_owned(),
            adblock_seeded: false,
            trace_children: false,
        };
        let skipped = run_callgrind_and_dhat("synthetic/cpu-bound", &worker, &[], 1, &skip_cfg)
            .expect("Skip policy must succeed even without dhat worker sibling");
        assert!(matches!(skipped.status, ValgrindStatus::Skipped { .. }));

        // When transport resolves (native Linux stub valgrind), missing dhat worker must fail closed.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let stub_vg = dir.path().join("stub-valgrind.sh");
            std::fs::write(
                &stub_vg,
                "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'valgrind-3.23.0'; exit 0; fi\nexit 1\n",
            )
            .expect("write stub valgrind");
            std::fs::set_permissions(&stub_vg, std::fs::Permissions::from_mode(0o755))
                .expect("chmod stub valgrind");

            let active_cfg = ValgrindConfig {
                policy: ValgrindPolicy::Require,
                valgrind_bin: Some(stub_vg),
                container_image: None,
                build_profile: "bench".to_owned(),
                adblock_seeded: false,
                trace_children: false,
            };
            let err = run_callgrind_and_dhat("synthetic/cpu-bound", &worker, &[], 1, &active_cfg)
                .expect_err("missing sibling dhat worker must fail closed when valgrind runs");
            match err {
                MicroError::WorkerFailed { detail, .. } => {
                    assert!(
                        detail.contains(DHAT_WORKER_BIN_NAME),
                        "expected detail naming {DHAT_WORKER_BIN_NAME}, got: {detail}"
                    );
                }
                other => panic!("expected WorkerFailed, got {other:?}"),
            }

            let missing_explicit = dir.path().join("does-not-exist-dhat-worker");
            let explicit_err = run_callgrind_and_dhat_with_dhat_worker(
                "synthetic/cpu-bound",
                &worker,
                &missing_explicit,
                &[],
                1,
                &active_cfg,
            )
            .expect_err("missing explicit dhat worker must fail closed");
            assert!(matches!(explicit_err, MicroError::WorkerFailed { .. }));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn callgrind_invocation_passes_entrypoint_toggle_collect_flags() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().expect("temp dir");
        let log_file = dir.path().join("vg-args.log");
        let stub_vg = dir.path().join("stub-valgrind.sh");
        let script = format!(
            "#!/bin/sh\n\
if [ \"$1\" = \"--version\" ]; then echo 'valgrind-3.23.0'; exit 0; fi\n\
echo \"$*\" >> '{}'\n\
for arg in \"$@\"; do\n\
  case \"$arg\" in\n\
    --callgrind-out-file=*) printf 'events: Ir\\nsummary: 98765\\n' > \"${{arg#*=}}\" ;;\n\
    --dhat-out-file=*) printf '{{\"dhatFileVersion\":2,\"mode\":\"heap\",\"tg\":100,\"te\":200,\"pps\":[{{\"tb\":1024,\"tbk\":2,\"mb\":512,\"gb\":512,\"fb\":0}}]}}\\n' > \"${{arg#*=}}\" ;;\n\
  esac\n\
done\n\
exit 0\n",
            log_file.display()
        );
        std::fs::write(&stub_vg, script).expect("write stub valgrind");
        std::fs::set_permissions(&stub_vg, std::fs::Permissions::from_mode(0o755))
            .expect("chmod stub valgrind");

        let worker = dir.path().join("goodfetch-bench");
        let dhat_worker = dir.path().join(DHAT_WORKER_BIN_NAME);
        std::fs::write(&worker, b"fake-worker").expect("write worker");
        std::fs::write(&dhat_worker, b"fake-dhat-worker").expect("write dhat worker");

        let cfg = ValgrindConfig {
            policy: ValgrindPolicy::Require,
            valgrind_bin: Some(stub_vg),
            container_image: None,
            build_profile: "bench".to_owned(),
            adblock_seeded: false,
            trace_children: false,
        };
        let worker_args = vec![
            "__worker".to_owned(),
            "--brick".to_owned(),
            "synthetic/cpu-bound".to_owned(),
            "--mode".to_owned(),
            "counted".to_owned(),
        ];
        let outcome = run_callgrind_and_dhat_with_dhat_worker(
            "synthetic/cpu-bound",
            &worker,
            &dhat_worker,
            &worker_args,
            1,
            &cfg,
        )
        .expect("stub valgrind run");
        let cg = outcome.callgrind.as_ref().expect("callgrind");
        assert_eq!(cg.ir, 98_765);
        assert_eq!(
            cg.toggle_collect,
            vec![MICRO_WORKER_TOGGLE_COLLECT.to_owned()]
        );

        let log = std::fs::read_to_string(&log_file).expect("read stub log");
        let cg_line = log.lines().next().expect("callgrind line");
        assert!(
            cg_line.contains("--collect-atstart=no"),
            "Callgrind must disable startup collection via --collect-atstart=no, got: {cg_line}"
        );
        assert!(
            cg_line.contains("--toggle-collect=*goodfetch_bench::runner::run_measured_brick*"),
            "Callgrind must scope collection to measured brick entrypoint, got: {cg_line}"
        );
    }

    #[test]
    fn resolves_toggle_collect_patterns_for_micro_and_ablation_entrypoints() {
        let micro = resolve_callgrind_toggle_collect(&[
            "__worker".to_owned(),
            "--brick".to_owned(),
            "parse-extract/dom-query-tree".to_owned(),
        ]);
        assert_eq!(micro, vec![MICRO_WORKER_TOGGLE_COLLECT.to_owned()]);

        let foxhound = resolve_callgrind_toggle_collect(&[
            "__ablation-worker".to_owned(),
            "--product".to_owned(),
            "foxhound".to_owned(),
            "--row".to_owned(),
            "attached_ipc".to_owned(),
        ]);
        assert_eq!(
            foxhound,
            vec![
                FOXHOUND_ABLATION_TOGGLE_COLLECT.to_owned(),
                FOXHOUND_ATTACHED_ENGINE_TOGGLE_COLLECT.to_owned(),
            ]
        );

        let collie = resolve_callgrind_toggle_collect(&[
            "__ablation-worker".to_owned(),
            "--product=collie".to_owned(),
            "--row".to_owned(),
            "row0".to_owned(),
        ]);
        assert!(
            collie.is_empty(),
            "Collie ablation traces external Chromium children and must not pass --collect-atstart=no: {collie:?}"
        );

        let args = build_callgrind_args("/tmp/cg.out", true, &foxhound);
        assert!(args.contains(&"--collect-atstart=no".to_owned()));
        assert!(args.contains(&format!(
            "--toggle-collect={FOXHOUND_ABLATION_TOGGLE_COLLECT}"
        )));
        assert!(args.contains(&format!(
            "--toggle-collect={FOXHOUND_ATTACHED_ENGINE_TOGGLE_COLLECT}"
        )));
        assert!(args.contains(&"--trace-children=yes".to_owned()));
        assert!(args.contains(&"--callgrind-out-file=/tmp/cg.out".to_owned()));

        let collie_args = build_callgrind_args("/tmp/collie-cg-%p.out", true, &collie);
        assert!(
            !collie_args.iter().any(|a| a == "--collect-atstart=no"),
            "Collie Callgrind args must not disable child collection at start: {collie_args:?}"
        );
        assert!(
            !collie_args
                .iter()
                .any(|a| a.starts_with("--toggle-collect=")),
            "Collie Callgrind args must not emit --toggle-collect for external Chromium children: {collie_args:?}"
        );
        assert!(collie_args.contains(&"--trace-children=yes".to_owned()));
        assert!(collie_args.contains(&"--callgrind-out-file=/tmp/collie-cg-%p.out".to_owned()));
    }

    #[test]
    fn multi_pid_dhat_computes_simultaneous_peak_rather_than_summing_disjoint_maxima() {
        let dir = TempDir::new().expect("temp dir");
        // PID 101 peaks at t=100 (10_000 B) and exits at t=200 (0 B).
        std::fs::write(
            dir.path().join("dhat-101.json"),
            r#"{
                "dhatFileVersion": 2,
                "mode": "heap",
                "pid": 101,
                "t_start": 0,
                "tg": 100,
                "te": 200,
                "pps": [{"tb": 20000, "tbk": 10, "mb": 10000, "gb": 10000, "fb": 0}]
            }"#,
        )
        .expect("write dhat-101");
        // PID 102 starts at t=300 (after PID 101 exited), peaks at t=500 (8_000 B), exits at t=600.
        std::fs::write(
            dir.path().join("dhat-102.json"),
            r#"{
                "dhatFileVersion": 2,
                "mode": "heap",
                "pid": 102,
                "t_start": 300,
                "tg": 500,
                "te": 600,
                "pps": [{"tb": 16000, "tbk": 8, "mb": 8000, "gb": 8000, "fb": 0}]
            }"#,
        )
        .expect("write dhat-102");

        let (allocs, total_bytes, peak_bytes) =
            sum_dhat_outputs(dir.path(), "test/multi-pid").expect("aggregate multi-pid dhat");
        assert_eq!(allocs, 18, "allocations remain additive across processes");
        assert_eq!(
            total_bytes, 36_000,
            "total bytes remain additive across processes"
        );
        assert_eq!(
            peak_bytes, 10_000,
            "disjoint process lifetimes must report max(10_000, 8_000)=10_000, not naive sum 18_000"
        );
    }

    #[test]
    fn multi_pid_dhat_handles_staggered_overlap_simultaneous_and_explicit_timelines() {
        // 1. Overlapping lifetimes with staggered peaks (both start at t=0, stock DHAT fields only).
        // PID 1: (0,0) -> (100, 10_000) -> (200, 0)
        // PID 2: (0,0) -> (500, 8_000) -> (600, 0)
        // At t=100: PID 1 = 10_000, PID 2 = 1_600 -> 11_600 (< disjoint sum 18_000).
        let p1 = parse_dhat_process_profile(
            r#"{"dhatFileVersion":2,"mode":"heap","tg":100,"te":200,"pps":[{"tb":10000,"tbk":5,"mb":10000,"gb":10000,"fb":0}]}"#,
        )
        .expect("p1");
        let p2 = parse_dhat_process_profile(
            r#"{"dhatFileVersion":2,"mode":"heap","tg":500,"te":600,"pps":[{"tb":8000,"tbk":4,"mb":8000,"gb":8000,"fb":0}]}"#,
        )
        .expect("p2");
        let (allocs, total_bytes, peak) = aggregate_dhat_simultaneous_peak(&[p1, p2]);
        assert_eq!((allocs, total_bytes, peak), (9, 18_000, 11_600));

        // 2. Truly simultaneous peaks at t=100 -> full sum 18_000.
        let s1 = parse_dhat_process_profile(
            r#"{"dhatFileVersion":2,"mode":"heap","tg":100,"te":300,"pps":[{"tb":10000,"tbk":2,"mb":10000,"gb":10000,"fb":2000}]}"#,
        )
        .expect("s1");
        let s2 = parse_dhat_process_profile(
            r#"{"dhatFileVersion":2,"mode":"heap","tg":100,"te":300,"pps":[{"tb":8000,"tbk":3,"mb":8000,"gb":8000,"fb":1000}]}"#,
        )
        .expect("s2");
        assert_eq!(aggregate_dhat_simultaneous_peak(&[s1, s2]).2, 18_000);

        // 3. Long-lived daemon holding peak + short-lived worker peaking mid-flight -> 18_000.
        let daemon = parse_dhat_process_profile(
            r#"{"dhatFileVersion":2,"mode":"heap","tg":100,"te":1000,"pps":[{"tb":10000,"tbk":1,"mb":10000,"gb":10000,"fb":10000}]}"#,
        )
        .expect("daemon");
        let worker = parse_dhat_process_profile(
            r#"{"dhatFileVersion":2,"mode":"heap","t_start":400,"tg":500,"te":600,"pps":[{"tb":8000,"tbk":1,"mb":8000,"gb":8000,"fb":0}]}"#,
        )
        .expect("worker");
        assert_eq!(
            aggregate_dhat_simultaneous_peak(&[daemon, worker]).2,
            18_000
        );

        // 4. Explicit timeline samples align peaks accurately.
        let tl1 = parse_dhat_process_profile(
            r#"{"dhatFileVersion":2,"mode":"heap","timeline":[[0,0],[50,12000],[100,2000],[200,2000]],"pps":[{"tb":12000,"tbk":3,"mb":12000,"gb":12000,"fb":2000}]}"#,
        )
        .expect("tl1");
        let tl2 = parse_dhat_process_profile(
            r#"{"dhatFileVersion":2,"mode":"heap","samples":[{"t":0,"bytes":0},{"t":50,"bytes":1000},{"t":150,"bytes":9000},{"t":200,"bytes":0}],"pps":[{"tb":9000,"tbk":2,"mb":9000,"gb":9000,"fb":0}]}"#,
        )
        .expect("tl2");
        // At t=50: 12000 + 1000 = 13000; at t=150: 2000 + 9000 = 11000; naive sum would be 21000.
        assert_eq!(aggregate_dhat_simultaneous_peak(&[tl1, tl2]).2, 13_000);
    }
}
