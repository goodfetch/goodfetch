//! Cross-platform Valgrind (Callgrind + DHAT) orchestration, output parsing,
//! median-of-3 aggregation for `adblock`-seeded bricks, transparent Linux
//! container routing off Linux, and fail-closed `--require-valgrind` semantics
//! (ADRs 0025, 0071, 0140; spec #4142).
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench is a synchronous host harness invoking valgrind or container CLIs and reading their output files (STYLE.md)"
)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tempfile::TempDir;

use crate::schema::{
    CallgrindAggregation, CallgrindMetrics, DhatMetrics, MicroError, ValgrindStatus,
};
use crate::types::HostError;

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
/// `config.require_valgrind` is `true` and neither native Valgrind nor container
/// routing is available.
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
/// DHAT against `worker_program` + `worker_args` in the unified `bench` profile.
///
/// # Errors
///
/// Returns [`MicroError::Host`] (`UnsupportedOnOs`) if `--require-valgrind` is
/// set without an available transport, or [`MicroError::WorkerFailed`] if
/// Valgrind exits non-zero or produces unparseable output.
#[expect(
    clippy::cast_precision_loss,
    reason = "allocation bytes per unit are floating-point ratios for reporting"
)]
pub fn run_callgrind_and_dhat(
    brick_id: &str,
    worker_program: &Path,
    worker_args: &[String],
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

    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temporary directory for Valgrind Callgrind/DHAT outputs".to_owned(),
        source,
    })?;

    let (runs, aggregation) = if config.adblock_seeded {
        (3u32, CallgrindAggregation::MedianOf3)
    } else {
        (1u32, CallgrindAggregation::Single)
    };

    let mut samples = Vec::with_capacity(usize::try_from(runs).unwrap_or(1));
    for run_index in 0..runs {
        let out_file = tmp.path().join(format!("callgrind-{run_index}.out"));
        let cg_args = vec![
            "--tool=callgrind".to_owned(),
            "--cache-sim=no".to_owned(),
            "--branch-sim=no".to_owned(),
            format!("--callgrind-out-file={}", out_file.display()),
        ];
        run_valgrind_command(
            brick_id,
            &transport,
            &cg_args,
            worker_program,
            worker_args,
            tmp.path(),
        )?;
        let raw = std::fs::read_to_string(&out_file).map_err(|source| MicroError::Io {
            context: format!("reading Callgrind output `{}`", out_file.display()),
            source,
        })?;
        let ir = parse_callgrind_summary_ir(&raw).ok_or_else(|| MicroError::WorkerFailed {
            brick: brick_id.to_owned(),
            detail: format!(
                "failed to parse Callgrind `summary:` Ir from `{}`",
                out_file.display()
            ),
        })?;
        samples.push(ir);
    }

    let ir = median_u64(&samples);
    let callgrind = CallgrindMetrics {
        ir,
        runs,
        aggregation,
        raw_ir_samples: samples,
        build_profile: config.build_profile.clone(),
    };

    let dhat_file = tmp.path().join("dhat.json");
    let dhat_args = vec![
        "--tool=dhat".to_owned(),
        format!("--dhat-out-file={}", dhat_file.display()),
    ];
    run_valgrind_command(
        brick_id,
        &transport,
        &dhat_args,
        worker_program,
        worker_args,
        tmp.path(),
    )?;
    let dhat_raw = std::fs::read_to_string(&dhat_file).map_err(|source| MicroError::Io {
        context: format!("reading DHAT output `{}`", dhat_file.display()),
        source,
    })?;
    let (allocs, total_bytes, peak_bytes) =
        parse_dhat_summary(&dhat_raw).ok_or_else(|| MicroError::WorkerFailed {
            brick: brick_id.to_owned(),
            detail: format!(
                "failed to parse DHAT JSON summary from `{}`",
                dhat_file.display()
            ),
        })?;
    let divisor = units_completed.max(1) as f64;
    let dhat = DhatMetrics {
        allocs,
        total_bytes,
        peak_bytes,
        bytes_per_unit: total_bytes as f64 / divisor,
    };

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

fn run_valgrind_command(
    brick_id: &str,
    transport: &ValgrindTransport,
    valgrind_args: &[String],
    worker_program: &Path,
    worker_args: &[String],
    scratch_dir: &Path,
) -> Result<(), MicroError> {
    let mut cmd = match transport {
        ValgrindTransport::NativeLinux { binary, .. } => {
            let mut c = Command::new(binary);
            c.args(valgrind_args);
            c.arg(worker_program);
            c.args(worker_args);
            c
        }
        ValgrindTransport::ContainerLinux { runtime, image } => {
            let mut c = Command::new(runtime);
            c.args(["run", "--rm"]);
            if let Some(parent) = worker_program.parent() {
                c.args([
                    "-v",
                    &format!("{}:{}:ro", parent.display(), parent.display()),
                ]);
            }
            c.args([
                "-v",
                &format!("{}:{}", scratch_dir.display(), scratch_dir.display()),
            ]);
            c.arg(image);
            c.arg("valgrind");
            c.args(valgrind_args);
            c.arg(worker_program);
            c.args(worker_args);
            c
        }
    };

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

/// Parses DHAT JSON output (`dhatFileVersion: 2`) into `(allocs, total_bytes, peak_bytes)`.
///
/// Aggregates `tbk` (total blocks), `tb` (total bytes), and `mb` (max bytes)
/// across all program points (`pps`), or reads pre-aggregated top-level totals
/// when present.
#[must_use]
pub fn parse_dhat_summary(raw: &str) -> Option<(u64, u64, u64)> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let pps = value.get("pps")?.as_array()?;
    let mut total_blocks = 0u64;
    let mut total_bytes = 0u64;
    let mut peak_bytes = 0u64;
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
    }
    if peak_bytes == 0 {
        peak_bytes = pps
            .iter()
            .filter_map(|pp| pp.get("mb").and_then(serde_json::Value::as_u64))
            .max()
            .unwrap_or(0);
    }
    Some((total_blocks, total_bytes, peak_bytes))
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
        };
        let err = resolve_transport(&config).expect_err("must fail closed");
        match err {
            MicroError::Host(HostError::UnsupportedOnOs { capability, .. }) => {
                assert_eq!(capability, "valgrind");
            }
            other => panic!("expected UnsupportedOnOs(valgrind), got {other:?}"),
        }
    }
}
