//! Pure parsers and multi-sample aggregators for macOS Kennel telemetry:
//! - `proc_pid_rusage` (`phys_footprint`, CPU %, `idlew` idle wakeups/sec),
//! - `macmon` power and thermal annotations,
//! - `os_signpost` cold/warm launch-to-tray intervals (empty vs returning profiles),
//! - `120 Hz` `ProMotion` `HTR` redraw and IPC frame-pacing timelines,
//! - `FSEvents` busy-crawl CPU compliance (`< 0.5%`, ADR 0141 / #2079).
//!
//! Every aggregator fails closed on zero samples or malformed inputs and never
//! divides by zero.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Frame budget for Apple `ProMotion` `120 Hz` (`1000 / 120 = 8.333... ms`).
pub const PROMOTION_120HZ_BUDGET_NS: u64 = 8_333_333;

/// ADR 0141 target for Kennel CPU usage during a live crawl (`< 0.5%`, #2079).
pub const BUSY_CRAWL_CPU_TARGET_PERCENT: f64 = 0.5;

/// Failure while parsing or aggregating Kennel measurement samples.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ParseError {
    /// Zero samples were provided where at least one (or two for deltas) is required.
    #[error("zero samples collected for {probe}")]
    ZeroSamples {
        /// Probe or stream name.
        probe: String,
    },
    /// At least two monotonically increasing timestamped samples are needed to compute rates.
    #[error("insufficient samples for {probe}: need at least {required}, got {actual}")]
    InsufficientSamples {
        /// Probe or stream name.
        probe: String,
        /// Minimum samples required.
        required: usize,
        /// Samples received.
        actual: usize,
    },
    /// Timestamps did not advance across the sampling window.
    #[error("non-advancing sampling window for {probe}")]
    NonAdvancingWindow {
        /// Probe or stream name.
        probe: String,
    },
    /// External JSON/NDJSON payload could not be parsed.
    #[error("invalid {probe} payload on line {line}: {detail}")]
    InvalidPayload {
        /// Probe or stream name.
        probe: String,
        /// 1-based line number.
        line: usize,
        /// Underlying parse error.
        detail: String,
    },
}

/// One `proc_pid_rusage` (`rusage_info_v4`) point-in-time snapshot of a Kennel process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RusageSample {
    /// Monotonic sample timestamp in nanoseconds.
    pub timestamp_ns: u64,
    /// `ri_phys_footprint` in bytes (macOS authoritative memory metric).
    pub phys_footprint_bytes: u64,
    /// Cumulative user CPU time (`ri_user_time`) in nanoseconds.
    pub user_time_ns: u64,
    /// Cumulative system CPU time (`ri_system_time`) in nanoseconds.
    pub system_time_ns: u64,
    /// Cumulative package idle wakeups (`ri_pkg_idle_wkups`).
    pub pkg_idle_wakeups: u64,
    /// Cumulative interrupt wakeups (`ri_interrupt_wkups`).
    pub interrupt_wakeups: u64,
}

/// Aggregated multi-sample `proc_pid_rusage` summary for one Kennel process.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcessWindowSummary {
    /// Target process ID.
    pub pid: u32,
    /// Number of valid samples collected (`>= 2`).
    pub sample_count: usize,
    /// Total elapsed wall time across the sampling window in nanoseconds (`> 0`).
    pub window_duration_ns: u64,
    /// Mean `phys_footprint` across samples in bytes.
    pub phys_footprint_mean_bytes: u64,
    /// Peak `phys_footprint` across samples in bytes.
    pub phys_footprint_peak_bytes: u64,
    /// Final settled `phys_footprint` in bytes.
    pub phys_footprint_last_bytes: u64,
    /// Mean CPU utilization percentage over the window (`(d_user + d_sys) / d_wall * 100.0`).
    pub cpu_percent_mean: f64,
    /// Peak per-interval CPU utilization percentage.
    pub cpu_percent_peak: f64,
    /// Package idle wakeups per second (`idlew/s`).
    pub idlew_per_sec: f64,
    /// Total delta package idle wakeups observed across the window.
    pub idlew_total_delta: u64,
    /// Interrupt wakeups per second.
    pub interrupt_wakeups_per_sec: f64,
}

/// Aggregates a multi-sample `proc_pid_rusage` series, failing closed on zero
/// samples, fewer than two snapshots, or zero elapsed wall time.
#[expect(
    clippy::cast_precision_loss,
    reason = "nanosecond deltas and sample counts for telemetry windows stay well below 2^52"
)]
pub fn aggregate_rusage_samples(
    pid: u32,
    samples: &[RusageSample],
) -> Result<ProcessWindowSummary, ParseError> {
    if samples.is_empty() {
        return Err(ParseError::ZeroSamples {
            probe: "proc_pid_rusage".to_owned(),
        });
    }
    if samples.len() < 2 {
        return Err(ParseError::InsufficientSamples {
            probe: "proc_pid_rusage".to_owned(),
            required: 2,
            actual: samples.len(),
        });
    }
    let first = &samples[0];
    let last = &samples[samples.len() - 1];
    let window_duration_ns = last.timestamp_ns.saturating_sub(first.timestamp_ns);
    if window_duration_ns == 0 {
        return Err(ParseError::NonAdvancingWindow {
            probe: "proc_pid_rusage".to_owned(),
        });
    }

    let mut sum_footprint: u128 = 0;
    let mut peak_footprint: u64 = 0;
    for sample in samples {
        sum_footprint = sum_footprint.saturating_add(u128::from(sample.phys_footprint_bytes));
        peak_footprint = peak_footprint.max(sample.phys_footprint_bytes);
    }
    let sample_count_u128 = u128::try_from(samples.len()).unwrap_or(1);
    let phys_footprint_mean_bytes =
        u64::try_from(sum_footprint / sample_count_u128).unwrap_or(u64::MAX);

    let total_cpu_ns = last
        .user_time_ns
        .saturating_sub(first.user_time_ns)
        .saturating_add(last.system_time_ns.saturating_sub(first.system_time_ns));
    let cpu_percent_mean = (total_cpu_ns as f64 / window_duration_ns as f64) * 100.0;

    let mut cpu_percent_peak = 0.0_f64;
    for pair in samples.windows(2) {
        let dt = pair[1].timestamp_ns.saturating_sub(pair[0].timestamp_ns);
        if dt > 0 {
            let dcpu = pair[1]
                .user_time_ns
                .saturating_sub(pair[0].user_time_ns)
                .saturating_add(
                    pair[1]
                        .system_time_ns
                        .saturating_sub(pair[0].system_time_ns),
                );
            let pct = (dcpu as f64 / dt as f64) * 100.0;
            if pct > cpu_percent_peak {
                cpu_percent_peak = pct;
            }
        }
    }

    let window_secs = window_duration_ns as f64 / 1_000_000_000.0;
    let idlew_total_delta = last.pkg_idle_wakeups.saturating_sub(first.pkg_idle_wakeups);
    let idlew_per_sec = idlew_total_delta as f64 / window_secs;
    let interrupt_delta = last
        .interrupt_wakeups
        .saturating_sub(first.interrupt_wakeups);
    let interrupt_wakeups_per_sec = interrupt_delta as f64 / window_secs;

    Ok(ProcessWindowSummary {
        pid,
        sample_count: samples.len(),
        window_duration_ns,
        phys_footprint_mean_bytes,
        phys_footprint_peak_bytes: peak_footprint,
        phys_footprint_last_bytes: last.phys_footprint_bytes,
        cpu_percent_mean,
        cpu_percent_peak,
        idlew_per_sec,
        idlew_total_delta,
        interrupt_wakeups_per_sec,
    })
}

/// One parsed `macmon pipe` JSON power and thermal sample.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MacmonSample {
    /// CPU cluster power in watts.
    #[serde(default)]
    pub cpu_power: Option<f64>,
    /// GPU power in watts.
    #[serde(default)]
    pub gpu_power: Option<f64>,
    /// Combined `SoC` power (`all_power`) in watts.
    #[serde(default)]
    pub all_power: Option<f64>,
    /// Total system power (`sys_power`) in watts.
    #[serde(default)]
    pub sys_power: Option<f64>,
    /// Temperature sub-object emitted by `macmon pipe`.
    #[serde(default)]
    pub temp: Option<MacmonTemp>,
    /// Optional thermal pressure state string (`nominal`, `fair`, `serious`, `critical`).
    #[serde(default)]
    pub thermal_pressure: Option<String>,
}

/// Temperature block from `macmon pipe` JSON output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MacmonTemp {
    /// Average CPU die temperature in Celsius.
    #[serde(default)]
    pub cpu_temp_avg: Option<f64>,
    /// Average GPU die temperature in Celsius.
    #[serde(default)]
    pub gpu_temp_avg: Option<f64>,
}

/// Aggregated `macmon` power and thermal annotation summary.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MacmonSummary {
    /// Number of `macmon` samples aggregated (`>= 1`).
    pub sample_count: usize,
    /// Mean CPU power in watts, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_power_mean_watts: Option<f64>,
    /// Mean GPU power in watts, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_power_mean_watts: Option<f64>,
    /// Mean combined `SoC` power in watts, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soc_power_mean_watts: Option<f64>,
    /// Mean system power in watts, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sys_power_mean_watts: Option<f64>,
    /// Mean CPU temperature in Celsius, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_temp_mean_c: Option<f64>,
    /// Peak CPU temperature in Celsius, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_temp_peak_c: Option<f64>,
    /// Worst observed thermal pressure label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thermal_pressure: Option<String>,
}

/// Parses newline-delimited JSON output from `macmon pipe` and aggregates power
/// and thermal readings. Fails closed on zero samples or malformed JSON.
pub fn parse_macmon_ndjson(raw: &str) -> Result<MacmonSummary, ParseError> {
    let mut samples = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let sample: MacmonSample =
            serde_json::from_str(trimmed).map_err(|err| ParseError::InvalidPayload {
                probe: "macmon".to_owned(),
                line: idx + 1,
                detail: err.to_string(),
            })?;
        samples.push(sample);
    }
    aggregate_macmon_samples(&samples)
}

/// Aggregates parsed [`MacmonSample`] records.
pub fn aggregate_macmon_samples(samples: &[MacmonSample]) -> Result<MacmonSummary, ParseError> {
    if samples.is_empty() {
        return Err(ParseError::ZeroSamples {
            probe: "macmon".to_owned(),
        });
    }
    let cpu_power_mean_watts = mean_opt(samples.iter().filter_map(|s| s.cpu_power));
    let gpu_power_mean_watts = mean_opt(samples.iter().filter_map(|s| s.gpu_power));
    let soc_power_mean_watts = mean_opt(samples.iter().filter_map(|s| s.all_power));
    let sys_power_mean_watts = mean_opt(samples.iter().filter_map(|s| s.sys_power));
    let cpu_temps: Vec<f64> = samples
        .iter()
        .filter_map(|s| s.temp.as_ref().and_then(|t| t.cpu_temp_avg))
        .filter(|v| v.is_finite())
        .collect();
    let cpu_temp_mean_c = mean_opt(cpu_temps.iter().copied());
    let cpu_temp_peak_c = cpu_temps.into_iter().reduce(f64::max);
    let thermal_pressure = samples
        .iter()
        .filter_map(|s| s.thermal_pressure.as_deref())
        .max_by_key(|level| thermal_rank(level))
        .map(str::to_owned);

    Ok(MacmonSummary {
        sample_count: samples.len(),
        cpu_power_mean_watts,
        gpu_power_mean_watts,
        soc_power_mean_watts,
        sys_power_mean_watts,
        cpu_temp_mean_c,
        cpu_temp_peak_c,
        thermal_pressure,
    })
}

fn thermal_rank(label: &str) -> u8 {
    match label.to_ascii_lowercase().as_str() {
        "nominal" => 1,
        "fair" => 2,
        "serious" => 3,
        "critical" => 4,
        _ => 0,
    }
}

/// Cold versus warm launch category for `os_signpost` launch-to-tray benchmarks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchKind {
    /// First launch after cache eviction or fresh boot.
    Cold,
    /// Subsequent launch with hot executable/framework caches.
    Warm,
}

/// Empty versus returning user-profile category for launch-to-tray benchmarks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileKind {
    /// Fresh Goodfetch home with zero prior runs or settings.
    Empty,
    /// Existing Goodfetch home with settings, run history, and active/past Daemons.
    Returning,
}

/// One parsed `os_signpost` launch-to-tray interval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignpostInterval {
    /// Signpost identifier (for example `launch_to_tray`).
    pub name: String,
    /// Cold or warm launch classification.
    pub launch_kind: LaunchKind,
    /// Empty or returning profile classification.
    pub profile_kind: ProfileKind,
    /// Elapsed interval duration in nanoseconds.
    pub duration_ns: u64,
}

/// Statistical summary of a latency distribution in milliseconds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LatencyDistributionMs {
    /// Sample count (`>= 1`).
    pub count: usize,
    /// Minimum observed latency in milliseconds.
    pub min_ms: f64,
    /// Median (p50) latency in milliseconds.
    pub p50_ms: f64,
    /// 95th percentile latency in milliseconds.
    pub p95_ms: f64,
    /// 99th percentile latency in milliseconds.
    pub p99_ms: f64,
    /// Maximum observed latency in milliseconds.
    pub max_ms: f64,
    /// Arithmetic mean latency in milliseconds.
    pub mean_ms: f64,
}

/// Summarized `os_signpost` launch-to-tray matrix across cold/warm and empty/returning profiles.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LaunchBenchSummary {
    /// Total signpost intervals parsed (`>= 1`).
    pub total_intervals: usize,
    /// Per `(launch_kind, profile_kind)` distribution keyed by `"cold_empty"`,
    /// `"cold_returning"`, `"warm_empty"`, `"warm_returning"`.
    pub cells: BTreeMap<String, LatencyDistributionMs>,
}

/// Mach absolute-time tick-to-nanosecond scaling ratio (`ticks * numerator / denominator`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachTimebase {
    /// Numerator from `mach_timebase_info`.
    pub numerator: u32,
    /// Denominator from `mach_timebase_info` (must be non-zero).
    pub denominator: u32,
}

impl MachTimebase {
    /// Identity `1/1` ratio (already nanoseconds, e.g. `x86_64` macOS or synthetic fixtures).
    pub const NANOSECONDS: Self = Self {
        numerator: 1,
        denominator: 1,
    };

    /// Standard Apple Silicon `24 MHz` Mach timebase (`125 / 3` ns per tick).
    pub const APPLE_SILICON: Self = Self {
        numerator: 125,
        denominator: 3,
    };

    /// Converts Mach absolute-time ticks to nanoseconds, failing closed when
    /// `denominator == 0` or `numerator == 0`.
    pub fn scale_ticks(self, ticks: u64) -> Result<u64, ParseError> {
        if self.denominator == 0 || self.numerator == 0 {
            return Err(ParseError::InvalidPayload {
                probe: "mach_timebase".to_owned(),
                line: 0,
                detail: format!(
                    "invalid mach timebase ratio {}/{}",
                    self.numerator, self.denominator
                ),
            });
        }
        let scaled = u128::from(ticks) * u128::from(self.numerator) / u128::from(self.denominator);
        Ok(u64::try_from(scaled).unwrap_or(u64::MAX))
    }
}

#[derive(Deserialize)]
struct RawSignpostEvent {
    #[serde(default)]
    subsystem: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(alias = "signpostName", alias = "name")]
    signpost_name: String,
    #[serde(default, alias = "signpostType")]
    signpost_type: Option<String>,
    #[serde(default, alias = "eventType")]
    event_type: Option<String>,
    #[serde(alias = "signpostID", alias = "signpost_id", default)]
    signpost_id: u64,
    #[serde(default, alias = "machTimestampNs")]
    timestamp_ns: Option<u64>,
    #[serde(default, alias = "machTimestamp", alias = "mach_timestamp")]
    mach_timestamp: Option<u64>,
    #[serde(default, alias = "eventMessage", alias = "formatString")]
    event_message: Option<String>,
    #[serde(default)]
    launch_kind: Option<LaunchKind>,
    #[serde(default)]
    profile_kind: Option<ProfileKind>,
}

fn parse_metadata_from_message(message: &str) -> (Option<LaunchKind>, Option<ProfileKind>) {
    let mut launch = None;
    let mut profile = None;
    for token in message.split(|ch: char| ch.is_whitespace() || ch == ',' || ch == ';') {
        if let Some((key, val)) = token.split_once('=') {
            match key.to_ascii_lowercase().as_str() {
                "launch_kind" | "launch" => match val.to_ascii_lowercase().as_str() {
                    "cold" => launch = Some(LaunchKind::Cold),
                    "warm" => launch = Some(LaunchKind::Warm),
                    _ => {}
                },
                "profile_kind" | "profile" => match val.to_ascii_lowercase().as_str() {
                    "empty" => profile = Some(ProfileKind::Empty),
                    "returning" => profile = Some(ProfileKind::Returning),
                    _ => {}
                },
                _ => {}
            }
        }
    }
    (launch, profile)
}

/// Parses NDJSON `os_signpost` begin/end events (from `log show --style ndjson
/// --signpost` or fixture files) using the identity `1/1` timebase for raw
/// `machTimestamp` fields. Fails closed when zero complete intervals are matched.
pub fn parse_os_signpost_ndjson(raw: &str) -> Result<LaunchBenchSummary, ParseError> {
    parse_os_signpost_ndjson_with_timebase(raw, MachTimebase::NANOSECONDS)
}

/// Parses NDJSON `os_signpost` begin/end events (from real macOS `log show
/// --style ndjson --signpost` or fixture files), scaling `machTimestamp` ticks
/// via `timebase`. Fails closed on invalid timebase, malformed lines, or zero
/// complete intervals.
pub fn parse_os_signpost_ndjson_with_timebase(
    raw: &str,
    timebase: MachTimebase,
) -> Result<LaunchBenchSummary, ParseError> {
    if timebase.denominator == 0 || timebase.numerator == 0 {
        return Err(ParseError::InvalidPayload {
            probe: "os_signpost".to_owned(),
            line: 0,
            detail: format!(
                "invalid mach timebase ratio {}/{}",
                timebase.numerator, timebase.denominator
            ),
        });
    }
    let mut open: BTreeMap<(String, u64), (u64, LaunchKind, ProfileKind)> = BTreeMap::new();
    let mut intervals = Vec::new();

    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let event: RawSignpostEvent =
            serde_json::from_str(trimmed).map_err(|err| ParseError::InvalidPayload {
                probe: "os_signpost".to_owned(),
                line: idx + 1,
                detail: err.to_string(),
            })?;
        if let Some(subsystem) = event.subsystem.as_deref()
            && subsystem != "dev.goodfetch.kennel"
        {
            continue;
        }
        if let Some(category) = event.category.as_deref()
            && category != "launch"
        {
            continue;
        }
        let timestamp_ns = if let Some(ns) = event.timestamp_ns {
            ns
        } else if let Some(ticks) = event.mach_timestamp {
            timebase.scale_ticks(ticks)?
        } else {
            return Err(ParseError::InvalidPayload {
                probe: "os_signpost".to_owned(),
                line: idx + 1,
                detail: "missing `timestamp_ns`, `machTimestampNs`, or `machTimestamp`".to_owned(),
            });
        };
        let phase = event
            .signpost_type
            .as_deref()
            .or(event.event_type.as_deref())
            .unwrap_or("");
        let (msg_launch, msg_profile) = event
            .event_message
            .as_deref()
            .map_or((None, None), parse_metadata_from_message);
        let parsed_launch = event.launch_kind.or(msg_launch);
        let parsed_profile = event.profile_kind.or(msg_profile);
        let key = (event.signpost_name.clone(), event.signpost_id);
        match phase.to_ascii_lowercase().as_str() {
            "begin" | "interval_begin" | "intervalbegin" => {
                let launch_kind = parsed_launch.unwrap_or(LaunchKind::Cold);
                let profile_kind = parsed_profile.unwrap_or(ProfileKind::Empty);
                open.insert(key, (timestamp_ns, launch_kind, profile_kind));
            }
            "end" | "interval_end" | "intervalend" => {
                if let Some((start_ns, launch_kind, profile_kind)) = open.remove(&key) {
                    let duration_ns = timestamp_ns.saturating_sub(start_ns);
                    intervals.push(SignpostInterval {
                        name: event.signpost_name,
                        launch_kind: parsed_launch.unwrap_or(launch_kind),
                        profile_kind: parsed_profile.unwrap_or(profile_kind),
                        duration_ns,
                    });
                }
            }
            _ => {}
        }
    }

    summarize_launch_intervals(&intervals)
}

/// Summarizes paired [`SignpostInterval`] durations by launch and profile cell.
pub fn summarize_launch_intervals(
    intervals: &[SignpostInterval],
) -> Result<LaunchBenchSummary, ParseError> {
    if intervals.is_empty() {
        return Err(ParseError::ZeroSamples {
            probe: "os_signpost".to_owned(),
        });
    }
    let mut grouped: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for interval in intervals {
        let launch = match interval.launch_kind {
            LaunchKind::Cold => "cold",
            LaunchKind::Warm => "warm",
        };
        let profile = match interval.profile_kind {
            ProfileKind::Empty => "empty",
            ProfileKind::Returning => "returning",
        };
        grouped
            .entry(format!("{launch}_{profile}"))
            .or_default()
            .push(interval.duration_ns);
    }

    let mut cells = BTreeMap::new();
    for (cell, durations) in grouped {
        cells.insert(cell, summarize_ns_distribution(&durations)?);
    }

    Ok(LaunchBenchSummary {
        total_intervals: intervals.len(),
        cells,
    })
}

/// One redraw or IPC frame-pacing event captured from the details window (`eframe`/`glow`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedrawIpcEvent {
    /// Monotonic event timestamp in nanoseconds.
    pub timestamp_ns: u64,
    /// Kind of event (`redraw` or `ipc_roundtrip`).
    pub kind: RedrawIpcKind,
    /// Duration of the redraw or IPC roundtrip in nanoseconds.
    pub duration_ns: u64,
    /// Optional target refresh rate in Hz (defaults to `120` for `ProMotion` `HTR`).
    #[serde(default)]
    pub refresh_hz: Option<u32>,
}

/// Event kind inside the details-window redraw and IPC trace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedrawIpcKind {
    /// Details-window frame draw (`eframe`/`glow`).
    Redraw,
    /// Daemon-to-Kennel IPC state update / command roundtrip.
    IpcRoundtrip,
}

/// Summarized `120 Hz` `ProMotion` `HTR` redraw and IPC frame-pacing metrics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RedrawIpcSummary {
    /// Target frame budget in milliseconds (`8.333... ms` at `120 Hz`).
    pub frame_budget_ms: f64,
    /// Number of redraw frames observed.
    pub redraw_count: usize,
    /// Number of redraw frames exceeding the `120 Hz` `ProMotion` `HTR` budget (`8.333 ms`).
    pub htr_missed_frames: usize,
    /// Percentage of redraw frames meeting the `120 Hz` budget (`0.0..=100.0`).
    pub htr_on_time_percent: f64,
    /// Observed redraw rate in Hz across the event span, when span > 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redraw_rate_hz: Option<f64>,
    /// Distribution of redraw render durations in milliseconds.
    pub redraw_duration_ms: LatencyDistributionMs,
    /// Distribution of inter-frame redraw intervals in milliseconds, when >= 2 redraws exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_interval_ms: Option<LatencyDistributionMs>,
    /// Distribution of Daemon-to-Kennel IPC round-trip latencies in milliseconds, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipc_roundtrip_ms: Option<LatencyDistributionMs>,
}

/// Parses NDJSON details-window redraw and IPC events and evaluates `120 Hz`
/// `ProMotion` `HTR` frame pacing. Fails closed on zero redraw events.
pub fn parse_redraw_ipc_ndjson(raw: &str) -> Result<RedrawIpcSummary, ParseError> {
    let mut events = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let event: RedrawIpcEvent =
            serde_json::from_str(trimmed).map_err(|err| ParseError::InvalidPayload {
                probe: "redraw_ipc".to_owned(),
                line: idx + 1,
                detail: err.to_string(),
            })?;
        events.push(event);
    }
    summarize_redraw_ipc(&events)
}

/// Aggregates parsed [`RedrawIpcEvent`] entries against the `120 Hz` `ProMotion` budget.
#[expect(
    clippy::cast_precision_loss,
    reason = "frame counts and nanosecond spans stay well below 2^52"
)]
pub fn summarize_redraw_ipc(events: &[RedrawIpcEvent]) -> Result<RedrawIpcSummary, ParseError> {
    let mut redraw_durations = Vec::new();
    let mut redraw_timestamps = Vec::new();
    let mut ipc_durations = Vec::new();
    let mut budget_ns = PROMOTION_120HZ_BUDGET_NS;

    for event in events {
        if let Some(hz) = event.refresh_hz
            && hz > 0
        {
            budget_ns = 1_000_000_000 / u64::from(hz);
        }
        match event.kind {
            RedrawIpcKind::Redraw => {
                redraw_durations.push(event.duration_ns);
                redraw_timestamps.push(event.timestamp_ns);
            }
            RedrawIpcKind::IpcRoundtrip => {
                ipc_durations.push(event.duration_ns);
            }
        }
    }

    if redraw_durations.is_empty() {
        return Err(ParseError::ZeroSamples {
            probe: "redraw_ipc".to_owned(),
        });
    }

    redraw_timestamps.sort_unstable();
    let intervals: Vec<u64> = redraw_timestamps
        .windows(2)
        .map(|w| w[1].saturating_sub(w[0]))
        .collect();
    let redraw_rate_hz = if redraw_timestamps.len() >= 2 {
        let span_ns =
            redraw_timestamps[redraw_timestamps.len() - 1].saturating_sub(redraw_timestamps[0]);
        if span_ns > 0 {
            Some((redraw_timestamps.len() - 1) as f64 / (span_ns as f64 / 1_000_000_000.0))
        } else {
            None
        }
    } else {
        None
    };

    let htr_missed_frames = redraw_durations
        .iter()
        .filter(|&&duration| duration > budget_ns)
        .count();
    let on_time = redraw_durations.len().saturating_sub(htr_missed_frames);
    let htr_on_time_percent = (on_time as f64 / redraw_durations.len() as f64) * 100.0;

    let redraw_duration_ms = summarize_ns_distribution(&redraw_durations)?;
    let frame_interval_ms = if intervals.is_empty() {
        None
    } else {
        Some(summarize_ns_distribution(&intervals)?)
    };
    let ipc_roundtrip_ms = if ipc_durations.is_empty() {
        None
    } else {
        Some(summarize_ns_distribution(&ipc_durations)?)
    };

    Ok(RedrawIpcSummary {
        frame_budget_ms: budget_ns as f64 / 1_000_000.0,
        redraw_count: redraw_durations.len(),
        htr_missed_frames,
        htr_on_time_percent,
        redraw_rate_hz,
        redraw_duration_ms,
        frame_interval_ms,
        ipc_roundtrip_ms,
    })
}

/// `FSEvents` busy-crawl CPU evaluation summary (#2079 / ADR 0141).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BusyCrawlEvaluation {
    /// Target CPU percentage ceiling (default `0.5%`).
    pub target_cpu_percent: f64,
    /// Observed mean CPU percentage across the busy-crawl window.
    pub observed_cpu_percent: f64,
    /// Whether `observed_cpu_percent < target_cpu_percent`.
    pub within_target: bool,
}

/// Evaluates whether a process window stays strictly below the ADR 0141 busy-crawl CPU target.
pub fn evaluate_busy_crawl(
    process: &ProcessWindowSummary,
    target_cpu_percent: f64,
) -> BusyCrawlEvaluation {
    BusyCrawlEvaluation {
        target_cpu_percent,
        observed_cpu_percent: process.cpu_percent_mean,
        within_target: process.cpu_percent_mean.is_finite()
            && process.cpu_percent_mean < target_cpu_percent,
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "nanosecond latencies and counts stay well below 2^52"
)]
fn summarize_ns_distribution(values_ns: &[u64]) -> Result<LatencyDistributionMs, ParseError> {
    if values_ns.is_empty() {
        return Err(ParseError::ZeroSamples {
            probe: "distribution".to_owned(),
        });
    }
    let mut sorted = values_ns.to_vec();
    sorted.sort_unstable();
    let sum: u128 = sorted.iter().map(|&v| u128::from(v)).sum();
    let mean_ns = sum as f64 / sorted.len() as f64;
    let to_ms = |ns: u64| ns as f64 / 1_000_000.0;
    Ok(LatencyDistributionMs {
        count: sorted.len(),
        min_ms: to_ms(sorted[0]),
        p50_ms: to_ms(percentile_nearest_rank(&sorted, 50)),
        p95_ms: to_ms(percentile_nearest_rank(&sorted, 95)),
        p99_ms: to_ms(percentile_nearest_rank(&sorted, 99)),
        max_ms: to_ms(sorted[sorted.len() - 1]),
        mean_ms: mean_ns / 1_000_000.0,
    })
}

fn percentile_nearest_rank(sorted: &[u64], pct: usize) -> u64 {
    let n = sorted.len();
    let rank = (pct.saturating_mul(n)).div_ceil(100).clamp(1, n);
    sorted[rank - 1]
}

#[expect(
    clippy::cast_precision_loss,
    reason = "sample counts for telemetry summaries are small"
)]
fn mean_opt(iter: impl Iterator<Item = f64>) -> Option<f64> {
    let mut sum = 0.0_f64;
    let mut count = 0usize;
    for value in iter {
        if value.is_finite() {
            sum += value;
            count += 1;
        }
    }
    if count == 0 {
        None
    } else {
        Some(sum / count as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rusage_aggregation_fails_closed_on_zero_or_single_sample() {
        assert_eq!(
            aggregate_rusage_samples(42, &[]),
            Err(ParseError::ZeroSamples {
                probe: "proc_pid_rusage".to_owned()
            })
        );
        let single = vec![RusageSample {
            timestamp_ns: 1_000_000_000,
            phys_footprint_bytes: 13_000_000,
            user_time_ns: 100,
            system_time_ns: 50,
            pkg_idle_wakeups: 10,
            interrupt_wakeups: 20,
        }];
        assert_eq!(
            aggregate_rusage_samples(42, &single),
            Err(ParseError::InsufficientSamples {
                probe: "proc_pid_rusage".to_owned(),
                required: 2,
                actual: 1,
            })
        );
    }

    #[test]
    fn rusage_aggregation_computes_phys_footprint_cpu_and_idlew() {
        let samples = vec![
            RusageSample {
                timestamp_ns: 0,
                phys_footprint_bytes: 12_000_000,
                user_time_ns: 0,
                system_time_ns: 0,
                pkg_idle_wakeups: 100,
                interrupt_wakeups: 200,
            },
            RusageSample {
                timestamp_ns: 5_000_000_000,
                phys_footprint_bytes: 14_000_000,
                user_time_ns: 15_000_000,
                system_time_ns: 5_000_000,
                pkg_idle_wakeups: 125,
                interrupt_wakeups: 250,
            },
            RusageSample {
                timestamp_ns: 10_000_000_000,
                phys_footprint_bytes: 13_000_000,
                user_time_ns: 20_000_000,
                system_time_ns: 10_000_000,
                pkg_idle_wakeups: 150,
                interrupt_wakeups: 300,
            },
        ];
        let summary = aggregate_rusage_samples(9001, &samples).expect("valid summary");
        assert_eq!(summary.pid, 9001);
        assert_eq!(summary.sample_count, 3);
        assert_eq!(summary.phys_footprint_mean_bytes, 13_000_000);
        assert_eq!(summary.phys_footprint_peak_bytes, 14_000_000);
        assert_eq!(summary.phys_footprint_last_bytes, 13_000_000);
        // 30ms total CPU over 10s wall = 0.30%
        assert!((summary.cpu_percent_mean - 0.30).abs() < 1e-6);
        // Peak interval: first 5s had 20ms CPU = 0.40%
        assert!((summary.cpu_percent_peak - 0.40).abs() < 1e-6);
        // 50 idle wakeups over 10s = 5.0/s
        assert!((summary.idlew_per_sec - 5.0).abs() < 1e-6);
        assert_eq!(summary.idlew_total_delta, 50);

        let crawl_eval = evaluate_busy_crawl(&summary, BUSY_CRAWL_CPU_TARGET_PERCENT);
        assert!(crawl_eval.within_target);
    }

    #[test]
    fn macmon_parser_aggregates_power_and_thermal_and_rejects_empty() {
        assert!(parse_macmon_ndjson("  \n\n").is_err());
        let raw = r#"
{"cpu_power": 1.2, "gpu_power": 0.4, "all_power": 2.0, "sys_power": 8.0, "temp": {"cpu_temp_avg": 42.0, "gpu_temp_avg": 38.0}, "thermal_pressure": "nominal"}
{"cpu_power": 1.6, "gpu_power": 0.6, "all_power": 2.6, "sys_power": 9.0, "temp": {"cpu_temp_avg": 46.0, "gpu_temp_avg": 40.0}, "thermal_pressure": "fair"}
"#;
        let summary = parse_macmon_ndjson(raw).expect("valid macmon");
        assert_eq!(summary.sample_count, 2);
        assert!((summary.cpu_power_mean_watts.expect("cpu") - 1.4).abs() < 1e-6);
        assert!((summary.cpu_temp_peak_c.expect("peak") - 46.0).abs() < 1e-6);
        assert_eq!(summary.thermal_pressure.as_deref(), Some("fair"));
    }

    #[test]
    fn os_signpost_parser_pairs_cold_warm_empty_returning_intervals() {
        let raw = r#"
{"subsystem":"dev.goodfetch.kennel","category":"launch","signpostName":"launch_to_tray","signpostType":"begin","signpostID":1,"timestamp_ns":100000000,"launch_kind":"cold","profile_kind":"empty"}
{"subsystem":"dev.goodfetch.kennel","category":"launch","signpostName":"launch_to_tray","signpostType":"end","signpostID":1,"timestamp_ns":280000000,"launch_kind":"cold","profile_kind":"empty"}
{"subsystem":"dev.goodfetch.kennel","category":"launch","signpostName":"launch_to_tray","signpostType":"begin","signpostID":2,"timestamp_ns":300000000,"launch_kind":"warm","profile_kind":"returning"}
{"subsystem":"dev.goodfetch.kennel","category":"launch","signpostName":"launch_to_tray","signpostType":"end","signpostID":2,"timestamp_ns":390000000,"launch_kind":"warm","profile_kind":"returning"}
"#;
        let summary = parse_os_signpost_ndjson(raw).expect("valid signposts");
        assert_eq!(summary.total_intervals, 2);
        assert!((summary.cells["cold_empty"].p50_ms - 180.0).abs() < 1e-6);
        assert!((summary.cells["warm_returning"].p50_ms - 90.0).abs() < 1e-6);
    }

    #[test]
    fn os_signpost_parser_handles_real_macos_log_show_ndjson_with_mach_timebase() {
        // Apple Silicon 24 MHz clock: 125/3 ns per tick -> 2,400,000 ticks = 100.0 ms.
        let raw = r#"
{"subsystem":"dev.goodfetch.kennel","category":"launch","eventType":"signpostEvent","signpostType":"intervalBegin","signpostName":"launch_to_tray","signpostID":7,"machTimestamp":10000000,"eventMessage":"launch_kind=cold profile_kind=empty"}
{"subsystem":"dev.goodfetch.kennel","category":"launch","eventType":"signpostEvent","signpostType":"intervalEnd","signpostName":"launch_to_tray","signpostID":7,"machTimestamp":12400000,"eventMessage":"launch_kind=cold profile_kind=empty"}
{"subsystem":"dev.goodfetch.kennel","category":"launch","eventType":"INTERVALBEGIN","signpostName":"launch_to_tray","signpostID":8,"machTimestamp":20000000,"eventMessage":"launch_kind=warm profile_kind=returning"}
{"subsystem":"dev.goodfetch.kennel","category":"launch","eventType":"IntervalEnd","signpostName":"launch_to_tray","signpostID":8,"machTimestamp":21200000,"eventMessage":"launch_kind=warm profile_kind=returning"}
"#;
        let summary = parse_os_signpost_ndjson_with_timebase(raw, MachTimebase::APPLE_SILICON)
            .expect("macos");
        assert_eq!(summary.total_intervals, 2);
        assert!((summary.cells["cold_empty"].p50_ms - 100.0).abs() < 1e-6);
        assert!((summary.cells["warm_returning"].p50_ms - 50.0).abs() < 1e-6);

        // Zero denominator fails closed.
        let invalid = MachTimebase {
            numerator: 1,
            denominator: 0,
        };
        assert!(parse_os_signpost_ndjson_with_timebase(raw, invalid).is_err());
        assert!(invalid.scale_ticks(42).is_err());
    }

    #[test]
    fn redraw_ipc_parser_detects_120hz_promotion_htr_budget_breaches() {
        let raw = r#"
{"timestamp_ns":1000000000,"kind":"redraw","duration_ns":4200000,"refresh_hz":120}
{"timestamp_ns":1008333333,"kind":"redraw","duration_ns":6500000,"refresh_hz":120}
{"timestamp_ns":1016666666,"kind":"redraw","duration_ns":9800000,"refresh_hz":120}
{"timestamp_ns":1025000000,"kind":"redraw","duration_ns":3900000,"refresh_hz":120}
{"timestamp_ns":1002000000,"kind":"ipc_roundtrip","duration_ns":1100000}
{"timestamp_ns":1012000000,"kind":"ipc_roundtrip","duration_ns":1500000}
"#;
        let summary = parse_redraw_ipc_ndjson(raw).expect("valid redraw_ipc");
        assert_eq!(summary.redraw_count, 4);
        assert_eq!(summary.htr_missed_frames, 1);
        assert!((summary.htr_on_time_percent - 75.0).abs() < 1e-6);
        assert!((summary.frame_budget_ms - 8.333_333).abs() < 1e-4);
        let ipc = summary.ipc_roundtrip_ms.expect("ipc");
        assert_eq!(ipc.count, 2);
        assert!((ipc.max_ms - 1.5).abs() < 1e-6);
    }
}
