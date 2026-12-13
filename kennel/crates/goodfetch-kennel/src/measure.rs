//! Fail-closed macOS Kennel measurement CLI core (Spec #4669 / #4683).
//!
//! Replaces the legacy `kennel/scripts/measure.sh` shell script with a typed,
//! fail-closed Rust harness emitting Spec #4659-compatible `Metric<T>`,
//! `HostIdentityHard` (with `host_hard_hash`), and `HostIdentitySoft` JSON.
//!
//! Size: one cohesive `goodfetch-kennel-measure` measurement coordinator
//! pairing its probe backend seam, fixture replay, CLI parser, redraw trace
//! sink, and unit tests.

pub mod macos;
pub mod parsers;
pub mod schema;

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use self::macos::ProbeError;
use self::parsers::{
    BUSY_CRAWL_CPU_TARGET_PERCENT, BusyCrawlEvaluation, LaunchBenchSummary, MachTimebase,
    MacmonSummary, ParseError, ProcessWindowSummary, RedrawIpcEvent, RedrawIpcKind,
    RedrawIpcSummary, RusageSample, aggregate_rusage_samples, evaluate_busy_crawl,
    parse_macmon_ndjson, parse_os_signpost_ndjson, parse_os_signpost_ndjson_with_timebase,
    parse_redraw_ipc_ndjson,
};
use self::schema::{HostIdentityHard, HostIdentitySoft, Metric, MissingReason};

/// Opt-in append-only NDJSON trace sink for details-window redraw and Daemon
/// IPC frame-pacing events (`GOODFETCH_KENNEL_REDRAW_LOG`).
///
/// Zero-cost when not constructed (`Option<RedrawTraceWriter>::None`).
#[expect(
    clippy::disallowed_types,
    reason = "standalone opt-in Kennel measurement trace sink; poisoned lock stops writing rather than recovering state (ADR 0148)"
)]
#[derive(Clone, Debug)]
pub struct RedrawTraceWriter {
    writer: Arc<std::sync::Mutex<BufWriter<File>>>,
}

impl RedrawTraceWriter {
    /// Opens or creates an append-only NDJSON trace file at `path`.
    #[expect(
        clippy::disallowed_methods,
        reason = "opt-in Kennel measurement trace file opened explicitly by the app when GOODFETCH_KENNEL_REDRAW_LOG is set"
    )]
    #[expect(
        clippy::disallowed_types,
        reason = "standalone opt-in Kennel measurement trace sink; poisoned lock stops writing rather than recovering state (ADR 0148)"
    )]
    pub fn open(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            writer: Arc::new(std::sync::Mutex::new(BufWriter::new(file))),
        })
    }

    /// Records one details-window frame draw duration in nanoseconds.
    pub fn record_redraw(&self, duration: Duration, refresh_hz: Option<u32>) {
        self.write_event(RedrawIpcKind::Redraw, duration, refresh_hz);
    }

    /// Records one Daemon-to-Kennel IPC report handling / roundtrip duration.
    pub fn record_ipc_roundtrip(&self, duration: Duration) {
        self.write_event(RedrawIpcKind::IpcRoundtrip, duration, None);
    }

    fn write_event(&self, kind: RedrawIpcKind, duration: Duration, refresh_hz: Option<u32>) {
        let event = RedrawIpcEvent {
            timestamp_ns: trace_monotonic_ns(),
            kind,
            duration_ns: u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX),
            refresh_hz,
        };
        let Ok(line) = serde_json::to_string(&event) else {
            return;
        };
        if let Ok(mut guard) = self.writer.lock() {
            let _ = writeln!(guard, "{line}");
            let _ = guard.flush();
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "opt-in redraw/IPC instrumentation timestamps monotonic frame instants via Instant"
)]
fn trace_monotonic_ns() -> u64 {
    static TRACE_EPOCH: OnceLock<Instant> = OnceLock::new();
    let elapsed = TRACE_EPOCH.get_or_init(Instant::now).elapsed();
    u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
}

/// Schema version tag emitted on every Kennel measurement JSON report.
pub const REPORT_SCHEMA_VERSION: u32 = 1;

/// Exit code when CLI arguments or input files are invalid.
pub const EXIT_USAGE: u8 = 1;
/// Exit code when a required probe fails due to OS permission denial or probe failure.
pub const EXIT_PROBE_DENIED_OR_FAILED: u8 = 2;
/// Exit code when a required probe collects zero (or insufficient) samples.
pub const EXIT_ZERO_SAMPLES: u8 = 3;
/// Exit code when live macOS probes are invoked on a non-macOS host.
pub const EXIT_UNSUPPORTED_PLATFORM: u8 = 4;

/// Measurement profile / scenario mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MeasureMode {
    /// Standard multi-sample Kennel tray/window telemetry (`phys_footprint`, CPU, `idlew`, `macmon`).
    #[default]
    Standard,
    /// Busy-crawl `FSEvents` CPU check (`< 0.5%`, ADR 0141 / #2079).
    BusyCrawl,
    /// Full rehearsal capturing process window, `macmon`, `os_signpost`, and `120 Hz` redraw/IPC.
    Rehearsal,
}

/// Overall report status (fail-closed: `Failed` always exits non-zero).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportStatus {
    /// Every required probe succeeded with valid samples.
    Ok,
    /// One or more required probes failed (denied, zero samples, unsupported, or parse error).
    Failed,
}

/// Configuration for one measurement run.
#[derive(Clone, Debug, PartialEq)]
pub struct MeasureConfig {
    /// Measurement mode.
    pub mode: MeasureMode,
    /// Target PIDs (if empty, live mode discovers running `goodfetch-kennel` PIDs).
    pub pids: Vec<u32>,
    /// Number of `proc_pid_rusage` samples per PID (minimum 2).
    pub samples: usize,
    /// Interval between consecutive samples in milliseconds.
    pub interval_ms: u64,
    /// Whether `macmon` power/thermal probing is required (fails closed if denied or empty).
    pub require_macmon: bool,
    /// Optional `os_signpost` NDJSON file path (or live `log show` window if `signpost_last` set).
    pub signpost_log: Option<PathBuf>,
    /// Optional macOS `log show --last <window>` duration string (e.g. `5m`).
    pub signpost_last: Option<String>,
    /// Optional details-window redraw/IPC NDJSON trace file path.
    pub redraw_log: Option<PathBuf>,
    /// Optional synthetic probe fixture JSON file for deterministic cross-platform testing.
    pub fixture: Option<PathBuf>,
    /// Optional path to write the JSON report instead of stdout.
    pub output_path: Option<PathBuf>,
    /// Busy-crawl CPU ceiling percentage (default `0.5%`).
    pub busy_crawl_target_percent: f64,
    /// Reproduction command recorded in [`HostIdentitySoft`].
    pub reproduction_command: String,
}

impl Default for MeasureConfig {
    fn default() -> Self {
        Self {
            mode: MeasureMode::Standard,
            pids: Vec::new(),
            samples: 13,
            interval_ms: 5_000,
            require_macmon: true,
            signpost_log: None,
            signpost_last: None,
            redraw_log: None,
            fixture: None,
            output_path: None,
            busy_crawl_target_percent: BUSY_CRAWL_CPU_TARGET_PERCENT,
            reproduction_command: "goodfetch-kennel-measure".to_owned(),
        }
    }
}

/// Per-process tagged Kennel measurement block.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcessMeasurement {
    /// Process ID sampled.
    pub pid: u32,
    /// Tagged `proc_pid_rusage` window summary (mean/peak `phys_footprint`, CPU %, `idlew/s`).
    pub rusage: Metric<ProcessWindowSummary>,
    /// Tagged `phys_footprint` mean bytes shortcut (Spec #4659 `Metric<u64>`).
    pub phys_footprint_mean_bytes: Metric<u64>,
    /// Tagged `phys_footprint` peak bytes shortcut.
    pub phys_footprint_peak_bytes: Metric<u64>,
    /// Tagged `idlew` idle wakeups/sec shortcut.
    pub idlew_per_sec: Metric<f64>,
    /// Tagged mean CPU utilization percentage shortcut.
    pub cpu_percent_mean: Metric<f64>,
    /// Optional busy-crawl target evaluation (`< 0.5%`, #2079).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_crawl: Option<BusyCrawlEvaluation>,
}

/// Top-level JSON report emitted by `goodfetch-kennel-measure`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeasureReport {
    /// Report schema version (`1`).
    pub schema_version: u32,
    /// Measurement mode executed.
    pub mode: MeasureMode,
    /// Fail-closed status (`ok` or `failed`).
    pub status: ReportStatus,
    /// Spec #4659 immutable host identity.
    pub host_identity_hard: HostIdentityHard,
    /// Deterministic SHA-256 hash of `host_identity_hard` (`sha256:<64-hex>`).
    pub host_hard_hash: String,
    /// Spec #4659 transient soft host identity.
    pub host_identity_soft: HostIdentitySoft,
    /// Per-process `proc_pid_rusage` (`phys_footprint`, CPU, `idlew`) metrics.
    pub processes: Vec<ProcessMeasurement>,
    /// `macmon` power and thermal annotation summary.
    pub macmon: Metric<MacmonSummary>,
    /// `os_signpost` cold/warm empty/returning launch-to-tray summary.
    pub os_signpost: Metric<LaunchBenchSummary>,
    /// `120 Hz` `ProMotion` `HTR` redraw and IPC frame-pacing summary.
    pub redraw_ipc: Metric<RedrawIpcSummary>,
    /// Human-readable fail-closed error diagnostics (empty iff `status == ok`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

/// Synthetic probe fixture format used to drive the CLI end-to-end on any OS
/// (including negative fail-closed tests for permission denied and zero samples).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProbeFixture {
    /// Optional custom `HostIdentityHard` override.
    #[serde(default)]
    pub host_identity_hard: Option<HostIdentityHard>,
    /// Optional custom `HostIdentitySoft` override.
    #[serde(default)]
    pub host_identity_soft: Option<HostIdentitySoft>,
    /// Per-PID rusage outcomes (`ok`, `denied`, `zero_samples`, `not_found`).
    pub processes: Vec<FixtureProcessProbe>,
    /// `macmon` probe outcome.
    #[serde(default)]
    pub macmon: FixtureStreamProbe,
    /// Optional `os_signpost` NDJSON stream outcome.
    #[serde(default)]
    pub os_signpost: FixtureStreamProbe,
    /// Optional `120 Hz` redraw/IPC NDJSON stream outcome.
    #[serde(default)]
    pub redraw_ipc: FixtureStreamProbe,
}

/// One process entry inside [`ProbeFixture`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum FixtureProcessProbe {
    /// Collected multi-sample `proc_pid_rusage` series.
    Samples {
        /// Process ID.
        pid: u32,
        /// Multi-sample rusage snapshots.
        samples: Vec<RusageSample>,
    },
    /// Probe was denied by OS permissions / Hardened Runtime (`EPERM`).
    Denied {
        /// Process ID.
        pid: u32,
        /// Diagnostic detail.
        detail: String,
    },
    /// Probe returned zero samples.
    ZeroSamples {
        /// Process ID.
        pid: u32,
    },
    /// Target process exited or was not found.
    NotFound {
        /// Process ID.
        pid: u32,
        /// Diagnostic detail.
        detail: String,
    },
}

/// Stream probe outcome inside [`ProbeFixture`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum FixtureStreamProbe {
    /// Probe was not configured for this run.
    #[default]
    NotApplicable,
    /// Raw NDJSON output returned by the probe tool.
    Ndjson {
        /// Raw newline-delimited JSON text.
        raw: String,
    },
    /// Probe was denied by OS permissions.
    Denied {
        /// Diagnostic detail.
        detail: String,
    },
    /// Probe returned zero samples.
    ZeroSamples,
    /// Probe tool failed or was unavailable.
    Unavailable {
        /// Diagnostic detail.
        detail: String,
    },
}

/// Backend seam abstracting live macOS probes from deterministic test fixtures.
pub trait ProbeBackend {
    /// Captures host identity metadata.
    fn host_identity(&self, reproduction_command: String) -> (HostIdentityHard, HostIdentitySoft);
    /// Discovers running Kennel PIDs when `--pid` is not specified.
    fn discover_pids(&self) -> Result<Vec<u32>, ProbeError>;
    /// Samples `proc_pid_rusage` repeatedly for `pid`.
    fn collect_rusage(
        &self,
        pid: u32,
        samples: usize,
        interval_ms: u64,
    ) -> Result<Vec<RusageSample>, ProbeError>;
    /// Collects `macmon` power/thermal summary.
    fn collect_macmon(&self, samples: usize, interval_ms: u64)
    -> Result<MacmonSummary, ProbeError>;
    /// Collects `os_signpost` NDJSON if configured.
    fn collect_os_signpost(&self, last_window: Option<&str>) -> Option<Result<String, ProbeError>>;
    /// Collects redraw/IPC NDJSON if configured.
    fn collect_redraw_ipc(&self) -> Option<Result<String, ProbeError>>;
}

/// Live platform backend calling `macos` probes (fails closed on non-macOS).
#[derive(Debug, Default)]
pub struct LiveBackend;

impl ProbeBackend for LiveBackend {
    fn host_identity(&self, reproduction_command: String) -> (HostIdentityHard, HostIdentitySoft) {
        macos::capture_host_identity(reproduction_command)
    }

    fn discover_pids(&self) -> Result<Vec<u32>, ProbeError> {
        macos::discover_kennel_pids()
    }

    fn collect_rusage(
        &self,
        pid: u32,
        samples: usize,
        interval_ms: u64,
    ) -> Result<Vec<RusageSample>, ProbeError> {
        if samples == 0 {
            return Err(ProbeError::ZeroSamples {
                probe: "proc_pid_rusage".to_owned(),
            });
        }
        let mut collected = Vec::with_capacity(samples);
        for idx in 0..samples {
            collected.push(macos::sample_pid_rusage(pid)?);
            if idx + 1 < samples && interval_ms > 0 {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "standalone synchronous measurement CLI sleeps between multi-sample probe intervals"
                )]
                std::thread::sleep(Duration::from_millis(interval_ms));
            }
        }
        Ok(collected)
    }

    fn collect_macmon(
        &self,
        samples: usize,
        interval_ms: u64,
    ) -> Result<MacmonSummary, ProbeError> {
        macos::collect_macmon_samples(samples, interval_ms)
    }

    fn collect_os_signpost(&self, last_window: Option<&str>) -> Option<Result<String, ProbeError>> {
        last_window.map(macos::collect_os_signpost_ndjson)
    }

    fn collect_redraw_ipc(&self) -> Option<Result<String, ProbeError>> {
        None
    }
}

/// Fixture-backed implementation of [`ProbeBackend`] for cross-platform testing.
#[derive(Debug)]
pub struct FixtureBackend {
    fixture: ProbeFixture,
}

impl FixtureBackend {
    /// Wraps a parsed [`ProbeFixture`].
    pub const fn new(fixture: ProbeFixture) -> Self {
        Self { fixture }
    }
}

impl ProbeBackend for FixtureBackend {
    fn host_identity(&self, reproduction_command: String) -> (HostIdentityHard, HostIdentitySoft) {
        let (default_hard, default_soft) = macos::capture_host_identity(reproduction_command);
        (
            self.fixture
                .host_identity_hard
                .clone()
                .unwrap_or(default_hard),
            self.fixture
                .host_identity_soft
                .clone()
                .unwrap_or(default_soft),
        )
    }

    fn discover_pids(&self) -> Result<Vec<u32>, ProbeError> {
        let pids: Vec<u32> = self
            .fixture
            .processes
            .iter()
            .map(|p| match p {
                FixtureProcessProbe::Samples { pid, .. }
                | FixtureProcessProbe::Denied { pid, .. }
                | FixtureProcessProbe::ZeroSamples { pid }
                | FixtureProcessProbe::NotFound { pid, .. } => *pid,
            })
            .collect();
        if pids.is_empty() {
            Err(ProbeError::ZeroSamples {
                probe: "proc_pid_rusage".to_owned(),
            })
        } else {
            Ok(pids)
        }
    }

    fn collect_rusage(
        &self,
        pid: u32,
        _samples: usize,
        _interval_ms: u64,
    ) -> Result<Vec<RusageSample>, ProbeError> {
        for entry in &self.fixture.processes {
            match entry {
                FixtureProcessProbe::Samples {
                    pid: entry_pid,
                    samples,
                } if *entry_pid == pid => {
                    if samples.is_empty() {
                        return Err(ProbeError::ZeroSamples {
                            probe: "proc_pid_rusage".to_owned(),
                        });
                    }
                    return Ok(samples.clone());
                }
                FixtureProcessProbe::Denied {
                    pid: entry_pid,
                    detail,
                } if *entry_pid == pid => {
                    return Err(ProbeError::PermissionDenied {
                        probe: "proc_pid_rusage".to_owned(),
                        detail: detail.clone(),
                    });
                }
                FixtureProcessProbe::ZeroSamples { pid: entry_pid } if *entry_pid == pid => {
                    return Err(ProbeError::ZeroSamples {
                        probe: "proc_pid_rusage".to_owned(),
                    });
                }
                FixtureProcessProbe::NotFound {
                    pid: entry_pid,
                    detail,
                } if *entry_pid == pid => {
                    return Err(ProbeError::ProcessNotFound {
                        probe: "proc_pid_rusage".to_owned(),
                        detail: detail.clone(),
                    });
                }
                _ => {}
            }
        }
        Err(ProbeError::ProcessNotFound {
            probe: "proc_pid_rusage".to_owned(),
            detail: format!("pid {pid} not present in fixture"),
        })
    }

    fn collect_macmon(
        &self,
        _samples: usize,
        _interval_ms: u64,
    ) -> Result<MacmonSummary, ProbeError> {
        match &self.fixture.macmon {
            FixtureStreamProbe::Ndjson { raw } => {
                parse_macmon_ndjson(raw).map_err(parse_error_to_probe_error)
            }
            FixtureStreamProbe::Denied { detail } => Err(ProbeError::PermissionDenied {
                probe: "macmon".to_owned(),
                detail: detail.clone(),
            }),
            FixtureStreamProbe::ZeroSamples => Err(ProbeError::ZeroSamples {
                probe: "macmon".to_owned(),
            }),
            FixtureStreamProbe::Unavailable { detail } => Err(ProbeError::ToolFailed {
                probe: "macmon".to_owned(),
                detail: detail.clone(),
            }),
            FixtureStreamProbe::NotApplicable => Err(ProbeError::ToolFailed {
                probe: "macmon".to_owned(),
                detail: "macmon not applicable in fixture".to_owned(),
            }),
        }
    }

    fn collect_os_signpost(
        &self,
        _last_window: Option<&str>,
    ) -> Option<Result<String, ProbeError>> {
        fixture_stream_to_option("os_signpost", &self.fixture.os_signpost)
    }

    fn collect_redraw_ipc(&self) -> Option<Result<String, ProbeError>> {
        fixture_stream_to_option("redraw_ipc", &self.fixture.redraw_ipc)
    }
}

fn fixture_stream_to_option(
    probe: &str,
    stream: &FixtureStreamProbe,
) -> Option<Result<String, ProbeError>> {
    match stream {
        FixtureStreamProbe::NotApplicable => None,
        FixtureStreamProbe::Ndjson { raw } => Some(Ok(raw.clone())),
        FixtureStreamProbe::Denied { detail } => Some(Err(ProbeError::PermissionDenied {
            probe: probe.to_owned(),
            detail: detail.clone(),
        })),
        FixtureStreamProbe::ZeroSamples => Some(Err(ProbeError::ZeroSamples {
            probe: probe.to_owned(),
        })),
        FixtureStreamProbe::Unavailable { detail } => Some(Err(ProbeError::ToolFailed {
            probe: probe.to_owned(),
            detail: detail.clone(),
        })),
    }
}

fn parse_error_to_probe_error(err: ParseError) -> ProbeError {
    match err {
        ParseError::ZeroSamples { probe } => ProbeError::ZeroSamples { probe },
        other => ProbeError::ToolFailed {
            probe: "parser".to_owned(),
            detail: other.to_string(),
        },
    }
}

/// Result of running one measurement pass, pairing the JSON report with the
/// fail-closed process exit code.
#[derive(Clone, Debug)]
pub struct MeasureOutcome {
    /// Complete structured report (always emitted, even on failure).
    pub report: MeasureReport,
    /// Fail-closed exit code (`0` iff `report.status == ReportStatus::Ok`).
    pub exit_code: u8,
}

/// Runs the measurement pipeline against `backend` and returns a fail-closed [`MeasureOutcome`].
#[expect(
    clippy::too_many_lines,
    reason = "orchestrates the four probe pipelines and consolidates fail-closed exit status in one place"
)]
pub fn run_measurement(config: &MeasureConfig, backend: &dyn ProbeBackend) -> MeasureOutcome {
    let (host_identity_hard, host_identity_soft) =
        backend.host_identity(config.reproduction_command.clone());
    let host_hard_hash = host_identity_hard.host_hard_hash();

    let mut errors = Vec::new();
    let mut exit_code: u8 = 0;

    let mut record_probe_failure = |err: &ProbeError| {
        errors.push(err.to_string());
        let code = match err {
            ProbeError::UnsupportedPlatform { .. } => EXIT_UNSUPPORTED_PLATFORM,
            ProbeError::ZeroSamples { .. } => EXIT_ZERO_SAMPLES,
            ProbeError::PermissionDenied { .. }
            | ProbeError::ProcessNotFound { .. }
            | ProbeError::ToolFailed { .. } => EXIT_PROBE_DENIED_OR_FAILED,
        };
        if exit_code == 0 {
            exit_code = code;
        }
    };

    let pids = if config.pids.is_empty() {
        match backend.discover_pids() {
            Ok(found) => found,
            Err(err) => {
                record_probe_failure(&err);
                Vec::new()
            }
        }
    } else {
        config.pids.clone()
    };

    let mut processes = Vec::with_capacity(pids.len());
    for pid in pids {
        match backend.collect_rusage(pid, config.samples, config.interval_ms) {
            Ok(samples) => match aggregate_rusage_samples(pid, &samples) {
                Ok(summary) => {
                    let busy_crawl = if config.mode == MeasureMode::BusyCrawl {
                        Some(evaluate_busy_crawl(
                            &summary,
                            config.busy_crawl_target_percent,
                        ))
                    } else {
                        None
                    };
                    processes.push(ProcessMeasurement {
                        pid,
                        phys_footprint_mean_bytes: Metric::measured(
                            summary.phys_footprint_mean_bytes,
                        ),
                        phys_footprint_peak_bytes: Metric::measured(
                            summary.phys_footprint_peak_bytes,
                        ),
                        idlew_per_sec: Metric::measured(summary.idlew_per_sec),
                        cpu_percent_mean: Metric::measured(summary.cpu_percent_mean),
                        rusage: Metric::measured(summary),
                        busy_crawl,
                    });
                }
                Err(parse_err) => {
                    let probe_err = parse_error_to_probe_error(parse_err);
                    record_probe_failure(&probe_err);
                    processes.push(failed_process_measurement(pid, &probe_err));
                }
            },
            Err(err) => {
                record_probe_failure(&err);
                processes.push(failed_process_measurement(pid, &err));
            }
        }
    }

    let macmon = if config.require_macmon {
        match backend.collect_macmon(config.samples.min(5), config.interval_ms) {
            Ok(summary) => Metric::measured(summary),
            Err(err) => {
                record_probe_failure(&err);
                probe_error_to_metric(&err)
            }
        }
    } else {
        Metric::NotApplicable
    };

    let mut os_signpost = collect_signpost_metric(config, backend, &mut record_probe_failure);
    let mut redraw_ipc = collect_redraw_metric(config, backend, &mut record_probe_failure);

    if config.mode == MeasureMode::Rehearsal {
        if matches!(os_signpost, Metric::NotApplicable) {
            let err = ProbeError::ToolFailed {
                probe: "os_signpost".to_owned(),
                detail: "rehearsal mode requires os_signpost launch telemetry (--signpost-log or --signpost-last)"
                    .to_owned(),
            };
            record_probe_failure(&err);
            os_signpost = probe_error_to_metric(&err);
        }
        if matches!(redraw_ipc, Metric::NotApplicable) {
            let err = ProbeError::ToolFailed {
                probe: "redraw_ipc".to_owned(),
                detail: "rehearsal mode requires redraw_ipc frame-pacing telemetry (--redraw-log)"
                    .to_owned(),
            };
            record_probe_failure(&err);
            redraw_ipc = probe_error_to_metric(&err);
        }
    }

    if processes.is_empty() && exit_code == 0 {
        errors.push("zero target processes measured".to_owned());
        exit_code = EXIT_ZERO_SAMPLES;
    }

    let status = if exit_code == 0 {
        ReportStatus::Ok
    } else {
        ReportStatus::Failed
    };

    MeasureOutcome {
        report: MeasureReport {
            schema_version: REPORT_SCHEMA_VERSION,
            mode: config.mode,
            status,
            host_identity_hard,
            host_hard_hash,
            host_identity_soft,
            processes,
            macmon,
            os_signpost,
            redraw_ipc,
            errors,
        },
        exit_code,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "standalone synchronous measurement CLI reads local NDJSON log files passed on the command line"
)]
fn collect_signpost_metric(
    config: &MeasureConfig,
    backend: &dyn ProbeBackend,
    record_failure: &mut impl FnMut(&ProbeError),
) -> Metric<LaunchBenchSummary> {
    if let Some(path) = &config.signpost_log {
        match std::fs::read_to_string(path) {
            Ok(raw) => match parse_os_signpost_ndjson(&raw) {
                Ok(summary) => Metric::measured(summary),
                Err(err) => {
                    let probe_err = parse_error_to_probe_error(err);
                    record_failure(&probe_err);
                    probe_error_to_metric(&probe_err)
                }
            },
            Err(err) => {
                let probe_err = ProbeError::ToolFailed {
                    probe: "os_signpost".to_owned(),
                    detail: format!("reading {}: {err}", path.display()),
                };
                record_failure(&probe_err);
                probe_error_to_metric(&probe_err)
            }
        }
    } else if let Some(result) = backend.collect_os_signpost(config.signpost_last.as_deref()) {
        match result {
            Ok(raw) => {
                let timebase = if config.signpost_last.is_some() {
                    match macos::host_mach_timebase() {
                        Ok(tb) => tb,
                        Err(err) => {
                            record_failure(&err);
                            return probe_error_to_metric(&err);
                        }
                    }
                } else {
                    MachTimebase::NANOSECONDS
                };
                match parse_os_signpost_ndjson_with_timebase(&raw, timebase) {
                    Ok(summary) => Metric::measured(summary),
                    Err(err) => {
                        let probe_err = parse_error_to_probe_error(err);
                        record_failure(&probe_err);
                        probe_error_to_metric(&probe_err)
                    }
                }
            }
            Err(err) => {
                record_failure(&err);
                probe_error_to_metric(&err)
            }
        }
    } else {
        Metric::NotApplicable
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "standalone synchronous measurement CLI reads local NDJSON redraw/IPC log files"
)]
fn collect_redraw_metric(
    config: &MeasureConfig,
    backend: &dyn ProbeBackend,
    record_failure: &mut impl FnMut(&ProbeError),
) -> Metric<RedrawIpcSummary> {
    if let Some(path) = &config.redraw_log {
        match std::fs::read_to_string(path) {
            Ok(raw) => match parse_redraw_ipc_ndjson(&raw) {
                Ok(summary) => Metric::measured(summary),
                Err(err) => {
                    let probe_err = parse_error_to_probe_error(err);
                    record_failure(&probe_err);
                    probe_error_to_metric(&probe_err)
                }
            },
            Err(err) => {
                let probe_err = ProbeError::ToolFailed {
                    probe: "redraw_ipc".to_owned(),
                    detail: format!("reading {}: {err}", path.display()),
                };
                record_failure(&probe_err);
                probe_error_to_metric(&probe_err)
            }
        }
    } else if let Some(result) = backend.collect_redraw_ipc() {
        match result {
            Ok(raw) => match parse_redraw_ipc_ndjson(&raw) {
                Ok(summary) => Metric::measured(summary),
                Err(err) => {
                    let probe_err = parse_error_to_probe_error(err);
                    record_failure(&probe_err);
                    probe_error_to_metric(&probe_err)
                }
            },
            Err(err) => {
                record_failure(&err);
                probe_error_to_metric(&err)
            }
        }
    } else {
        Metric::NotApplicable
    }
}

fn failed_process_measurement(pid: u32, err: &ProbeError) -> ProcessMeasurement {
    ProcessMeasurement {
        pid,
        rusage: probe_error_to_metric(err),
        phys_footprint_mean_bytes: probe_error_to_metric(err),
        phys_footprint_peak_bytes: probe_error_to_metric(err),
        idlew_per_sec: probe_error_to_metric(err),
        cpu_percent_mean: probe_error_to_metric(err),
        busy_crawl: None,
    }
}

fn probe_error_to_metric<T>(err: &ProbeError) -> Metric<T> {
    match err {
        ProbeError::PermissionDenied { .. } => Metric::Denied,
        ProbeError::ProcessNotFound { .. } => {
            Metric::Missing(MissingReason::ProcessExitedBeforeSample)
        }
        ProbeError::ZeroSamples { .. } => Metric::Missing(MissingReason::NoSamplesCollected),
        ProbeError::UnsupportedPlatform { .. } => Metric::Unsupported,
        ProbeError::ToolFailed { detail, .. } => {
            Metric::Missing(MissingReason::SourceUnavailable {
                detail: detail.clone(),
            })
        }
    }
}

/// CLI argument parsing error.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum CliError {
    /// `--help` was requested.
    #[error("help requested")]
    Help,
    /// Invalid or missing CLI argument.
    #[error("{0}")]
    InvalidArgument(String),
}

/// Parses CLI arguments (`args` excluding argv[0]) into a [`MeasureConfig`].
pub fn parse_cli_args(args: &[String]) -> Result<MeasureConfig, CliError> {
    let mut config = MeasureConfig {
        reproduction_command: if args.is_empty() {
            "goodfetch-kennel-measure".to_owned()
        } else {
            format!("goodfetch-kennel-measure {}", args.join(" "))
        },
        ..MeasureConfig::default()
    };

    let mut idx = 0;
    while idx < args.len() {
        let arg = args[idx].as_str();
        match arg {
            "-h" | "--help" => return Err(CliError::Help),
            "--pid" => {
                idx += 1;
                let value = next_arg(args, idx, "--pid")?;
                let pid = value
                    .parse::<u32>()
                    .map_err(|_| CliError::InvalidArgument(format!("invalid --pid `{value}`")))?;
                config.pids.push(pid);
            }
            "--samples" => {
                idx += 1;
                let value = next_arg(args, idx, "--samples")?;
                config.samples = value.parse::<usize>().map_err(|_| {
                    CliError::InvalidArgument(format!("invalid --samples `{value}`"))
                })?;
            }
            "--interval-ms" => {
                idx += 1;
                let value = next_arg(args, idx, "--interval-ms")?;
                config.interval_ms = value.parse::<u64>().map_err(|_| {
                    CliError::InvalidArgument(format!("invalid --interval-ms `{value}`"))
                })?;
            }
            "--mode" => {
                idx += 1;
                let value = next_arg(args, idx, "--mode")?;
                config.mode = match value {
                    "standard" => MeasureMode::Standard,
                    "busy-crawl" => MeasureMode::BusyCrawl,
                    "rehearsal" => MeasureMode::Rehearsal,
                    _ => {
                        return Err(CliError::InvalidArgument(format!(
                            "invalid --mode `{value}` (expected standard, busy-crawl, or rehearsal)"
                        )));
                    }
                };
            }
            "--skip-macmon" => config.require_macmon = false,
            "--require-macmon" => config.require_macmon = true,
            "--signpost-log" => {
                idx += 1;
                config.signpost_log = Some(PathBuf::from(next_arg(args, idx, "--signpost-log")?));
            }
            "--signpost-last" => {
                idx += 1;
                config.signpost_last = Some(next_arg(args, idx, "--signpost-last")?.to_owned());
            }
            "--redraw-log" => {
                idx += 1;
                config.redraw_log = Some(PathBuf::from(next_arg(args, idx, "--redraw-log")?));
            }
            "--fixture" => {
                idx += 1;
                config.fixture = Some(PathBuf::from(next_arg(args, idx, "--fixture")?));
            }
            "--out" => {
                idx += 1;
                config.output_path = Some(PathBuf::from(next_arg(args, idx, "--out")?));
            }
            "--crawl-target-percent" => {
                idx += 1;
                let value = next_arg(args, idx, "--crawl-target-percent")?;
                config.busy_crawl_target_percent = value.parse::<f64>().map_err(|_| {
                    CliError::InvalidArgument(format!("invalid --crawl-target-percent `{value}`"))
                })?;
            }
            other => {
                return Err(CliError::InvalidArgument(format!(
                    "unknown argument `{other}`"
                )));
            }
        }
        idx += 1;
    }

    Ok(config)
}

fn next_arg<'a>(args: &'a [String], idx: usize, flag: &str) -> Result<&'a str, CliError> {
    args.get(idx)
        .map(String::as_str)
        .ok_or_else(|| CliError::InvalidArgument(format!("missing value for {flag}")))
}

/// Executes the CLI end-to-end, writing JSON output to `stdout_writer` (or `--out`)
/// and diagnostics to `stderr_writer`.
#[expect(
    clippy::disallowed_methods,
    reason = "standalone synchronous measurement CLI reads fixture files and writes optional output files"
)]
pub fn execute_cli(
    args: &[String],
    stdout_writer: &mut impl std::io::Write,
    stderr_writer: &mut impl std::io::Write,
) -> ExitCode {
    let config = match parse_cli_args(args) {
        Ok(config) => config,
        Err(CliError::Help) => {
            let _ = writeln!(
                stdout_writer,
                "Usage: goodfetch-kennel-measure [--mode standard|busy-crawl|rehearsal] [--pid PID]... [--samples N] [--interval-ms MS] [--skip-macmon] [--signpost-log PATH | --signpost-last WINDOW] [--redraw-log PATH] [--fixture PATH] [--out PATH]"
            );
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            let _ = writeln!(stderr_writer, "error: {err}");
            return ExitCode::from(EXIT_USAGE);
        }
    };

    let outcome = if let Some(fixture_path) = &config.fixture {
        let raw = match std::fs::read_to_string(fixture_path) {
            Ok(raw) => raw,
            Err(err) => {
                let _ = writeln!(
                    stderr_writer,
                    "error: reading fixture {}: {err}",
                    fixture_path.display()
                );
                return ExitCode::from(EXIT_USAGE);
            }
        };
        let fixture: ProbeFixture = match serde_json::from_str(&raw) {
            Ok(fixture) => fixture,
            Err(err) => {
                let _ = writeln!(
                    stderr_writer,
                    "error: parsing fixture {}: {err}",
                    fixture_path.display()
                );
                return ExitCode::from(EXIT_USAGE);
            }
        };
        let backend = FixtureBackend::new(fixture);
        run_measurement(&config, &backend)
    } else {
        let backend = LiveBackend;
        run_measurement(&config, &backend)
    };

    let json = match serde_json::to_string_pretty(&outcome.report) {
        Ok(json) => json,
        Err(err) => {
            let _ = writeln!(stderr_writer, "error: serializing report: {err}");
            return ExitCode::from(EXIT_USAGE);
        }
    };

    if let Some(out_path) = &config.output_path {
        if let Err(err) = std::fs::write(out_path, format!("{json}\n")) {
            let _ = writeln!(
                stderr_writer,
                "error: writing report {}: {err}",
                out_path.display()
            );
            return ExitCode::from(EXIT_USAGE);
        }
    } else if let Err(err) = writeln!(stdout_writer, "{json}") {
        let _ = writeln!(stderr_writer, "error: writing report to stdout: {err}");
        return ExitCode::from(EXIT_USAGE);
    }

    for diagnostic in &outcome.report.errors {
        let _ = writeln!(stderr_writer, "measure error: {diagnostic}");
    }

    ExitCode::from(outcome.exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redraw_trace_writer_round_trips_through_redraw_ipc_parser() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("redraw.ndjson");
        let writer = RedrawTraceWriter::open(&path).expect("open redraw trace");
        writer.record_redraw(Duration::from_micros(4_000), Some(120));
        writer.record_redraw(Duration::from_micros(9_500), Some(120));
        writer.record_ipc_roundtrip(Duration::from_micros(1_200));

        #[expect(
            clippy::disallowed_methods,
            reason = "unit test reads temporary trace file written by RedrawTraceWriter"
        )]
        let raw = std::fs::read_to_string(&path).expect("read trace");
        let summary = parse_redraw_ipc_ndjson(&raw).expect("parse trace");
        assert_eq!(summary.redraw_count, 2);
        assert_eq!(summary.htr_missed_frames, 1);
        let ipc = summary.ipc_roundtrip_ms.expect("ipc summary");
        assert_eq!(ipc.count, 1);
        assert!((ipc.p50_ms - 1.2).abs() < 1e-6);
    }
}
