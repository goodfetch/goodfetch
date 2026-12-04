//! Structured per-gate timing telemetry (`T-A0`, ADR 0135): reads JSON Lines
//! records emitted by `ci/merge-pr.sh` for every merge gate invocation — both
//! passed and failed, including pre-lock rejections and lock waits — and
//! computes separate all-attempts and passed-only latency distributions so
//! `T1`/`T2` budgets never suffer from survivor bias.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

/// Whether a merge gate invocation passed or failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum GateOutcome {
    Pass,
    Fail,
}

/// Execution mode of a merge gate invocation (telemetry v2, `M1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum GateExecutionMode {
    Standard,
    ObserveT2,
    Quick,
    Full,
}

/// Outcome of one merge-gate target-slot pool activation (`TC2`, spec `#4360` / `#4366`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum TargetPoolOutcome {
    Hit,
    SeedHit,
    Miss,
    Evicted,
    DegradedSingle,
}

/// Additive per-run merge-gate target-slot pool telemetry emitted in schema v2
/// JSONL records (`TC2`, spec `#4360` / `#4366`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TargetPoolTelemetry {
    pub(crate) slot_key: String,
    pub(crate) outcome: TargetPoolOutcome,
    pub(crate) mtimes_restored: u64,
    pub(crate) slots_active: u32,
    pub(crate) free_gb_before: u64,
}

/// Pressure stall indicator (`some` and optional `full` cumulative stall
/// totals in microseconds) read from a cgroup v2 `*.pressure` file (`M2`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CgroupPressure {
    #[serde(default)]
    pub(crate) some_total_usec: Option<u64>,
    #[serde(default)]
    pub(crate) full_total_usec: Option<u64>,
}

/// CPU counters read from cgroup v2 `cpu.stat` (`M2`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CgroupCpuStat {
    #[serde(default)]
    pub(crate) usage_usec: Option<u64>,
    #[serde(default)]
    pub(crate) user_usec: Option<u64>,
    #[serde(default)]
    pub(crate) system_usec: Option<u64>,
    #[serde(default)]
    pub(crate) nr_throttled: Option<u64>,
    #[serde(default)]
    pub(crate) throttled_usec: Option<u64>,
}

/// One point-in-time cgroup v2 counter snapshot captured at a step boundary
/// (`M2`, #4317). Strictly observational; never read by verdicts or reuse.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CgroupSnapshot {
    #[serde(default)]
    pub(crate) cpu: Option<CgroupCpuStat>,
    #[serde(default)]
    pub(crate) cpu_pressure: Option<CgroupPressure>,
    #[serde(default)]
    pub(crate) memory_pressure: Option<CgroupPressure>,
    #[serde(default)]
    pub(crate) io_pressure: Option<CgroupPressure>,
    #[serde(default)]
    pub(crate) memory_current_bytes: Option<u64>,
    #[serde(default)]
    pub(crate) memory_peak_bytes: Option<u64>,
}

/// Step-boundary cgroup v2 resource counters: before/after snapshots plus
/// monotonic deltas across the step (`M2`, #4317). Strictly observational.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StepCgroupCounters {
    #[serde(default)]
    pub(crate) before: Option<CgroupSnapshot>,
    #[serde(default)]
    pub(crate) after: Option<CgroupSnapshot>,
    #[serde(default)]
    pub(crate) cpu_usage_delta_usec: Option<u64>,
    #[serde(default)]
    pub(crate) cpu_user_delta_usec: Option<u64>,
    #[serde(default)]
    pub(crate) cpu_system_delta_usec: Option<u64>,
    #[serde(default)]
    pub(crate) cpu_throttled_delta_usec: Option<u64>,
    #[serde(default)]
    pub(crate) cpu_pressure_some_delta_usec: Option<u64>,
    #[serde(default)]
    pub(crate) cpu_pressure_full_delta_usec: Option<u64>,
    #[serde(default)]
    pub(crate) memory_pressure_some_delta_usec: Option<u64>,
    #[serde(default)]
    pub(crate) memory_pressure_full_delta_usec: Option<u64>,
    #[serde(default)]
    pub(crate) io_pressure_some_delta_usec: Option<u64>,
    #[serde(default)]
    pub(crate) io_pressure_full_delta_usec: Option<u64>,
    #[serde(default)]
    pub(crate) memory_peak_bytes: Option<u64>,
}

/// Resolves the gate's Linux cgroup v2 directory for observational
/// step-boundary telemetry (`M2`, #4317). When `GOODFETCH_GATE_CGROUP_DIR` is
/// set in the environment (even empty or non-existent), honors it exclusively
/// without falling back to `/proc`.
pub(crate) fn resolve_cgroup_dir() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("GOODFETCH_GATE_CGROUP_DIR") {
        if raw.is_empty() {
            return None;
        }
        let path = PathBuf::from(raw);
        return path.is_dir().then_some(path);
    }
    let text = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let rel = text.lines().find_map(|line| {
        let mut parts = line.splitn(3, ':');
        let hierarchy = parts.next()?;
        let controllers = parts.next()?;
        let path = parts.next()?;
        (hierarchy == "0" && controllers.is_empty() && !path.is_empty()).then_some(path)
    })?;
    let dir = PathBuf::from(format!("/sys/fs/cgroup{rel}"));
    dir.is_dir().then_some(dir)
}

/// Samples a single point-in-time snapshot of Linux cgroup v2 counters from
/// `dir`. Returns `None` when none of the six counter files exist.
pub(crate) fn sample_cgroup_snapshot(dir: &Path) -> Option<CgroupSnapshot> {
    if !dir.is_dir() {
        return None;
    }
    let mut any = false;
    let cpu = std::fs::read_to_string(dir.join("cpu.stat"))
        .ok()
        .and_then(|text| {
            any = true;
            let mut stat = CgroupCpuStat {
                usage_usec: None,
                user_usec: None,
                system_usec: None,
                nr_throttled: None,
                throttled_usec: None,
            };
            for line in text.lines() {
                let mut parts = line.split_whitespace();
                let (Some(k), Some(v)) = (parts.next(), parts.next()) else {
                    continue;
                };
                let Ok(num) = v.parse::<u64>() else {
                    continue;
                };
                match k {
                    "usage_usec" => stat.usage_usec = Some(num),
                    "user_usec" => stat.user_usec = Some(num),
                    "system_usec" => stat.system_usec = Some(num),
                    "nr_throttled" => stat.nr_throttled = Some(num),
                    "throttled_usec" => stat.throttled_usec = Some(num),
                    _ => {}
                }
            }
            (stat.usage_usec.is_some()
                || stat.user_usec.is_some()
                || stat.system_usec.is_some()
                || stat.nr_throttled.is_some()
                || stat.throttled_usec.is_some())
            .then_some(stat)
        });

    let read_pressure = |name: &str, any: &mut bool| -> Option<CgroupPressure> {
        let text = std::fs::read_to_string(dir.join(name)).ok()?;
        *any = true;
        let mut some_total_usec = None;
        let mut full_total_usec = None;
        for line in text.lines() {
            let total = line
                .split_whitespace()
                .find_map(|tok| tok.strip_prefix("total="))
                .and_then(|v| v.parse::<u64>().ok());
            if line.starts_with("some ") {
                some_total_usec = total;
            } else if line.starts_with("full ") {
                full_total_usec = total;
            }
        }
        (some_total_usec.is_some() || full_total_usec.is_some()).then_some(CgroupPressure {
            some_total_usec,
            full_total_usec,
        })
    };

    let cpu_pressure = read_pressure("cpu.pressure", &mut any);
    let memory_pressure = read_pressure("memory.pressure", &mut any);
    let io_pressure = read_pressure("io.pressure", &mut any);

    let read_u64 = |name: &str, any: &mut bool| -> Option<u64> {
        let text = std::fs::read_to_string(dir.join(name)).ok()?;
        *any = true;
        text.split_whitespace().next()?.parse::<u64>().ok()
    };
    let memory_current_bytes = read_u64("memory.current", &mut any);
    let memory_peak_bytes = read_u64("memory.peak", &mut any);

    any.then_some(CgroupSnapshot {
        cpu,
        cpu_pressure,
        memory_pressure,
        io_pressure,
        memory_current_bytes,
        memory_peak_bytes,
    })
}

/// Formats before/after cgroup v2 snapshots into a compact JSON object
/// matching [`StepCgroupCounters`], or literal `"null"` when both are absent.
pub(crate) fn format_step_cgroup(
    before: Option<CgroupSnapshot>,
    after: Option<CgroupSnapshot>,
) -> String {
    if before.is_none() && after.is_none() {
        return "null".to_owned();
    }
    let delta = |b: Option<u64>, a: Option<u64>| -> Option<u64> { Some(a?.saturating_sub(b?)) };
    let counters = StepCgroupCounters {
        cpu_usage_delta_usec: delta(
            before.as_ref().and_then(|s| s.cpu.as_ref()?.usage_usec),
            after.as_ref().and_then(|s| s.cpu.as_ref()?.usage_usec),
        ),
        cpu_user_delta_usec: delta(
            before.as_ref().and_then(|s| s.cpu.as_ref()?.user_usec),
            after.as_ref().and_then(|s| s.cpu.as_ref()?.user_usec),
        ),
        cpu_system_delta_usec: delta(
            before.as_ref().and_then(|s| s.cpu.as_ref()?.system_usec),
            after.as_ref().and_then(|s| s.cpu.as_ref()?.system_usec),
        ),
        cpu_throttled_delta_usec: delta(
            before.as_ref().and_then(|s| s.cpu.as_ref()?.throttled_usec),
            after.as_ref().and_then(|s| s.cpu.as_ref()?.throttled_usec),
        ),
        cpu_pressure_some_delta_usec: delta(
            before
                .as_ref()
                .and_then(|s| s.cpu_pressure.as_ref()?.some_total_usec),
            after
                .as_ref()
                .and_then(|s| s.cpu_pressure.as_ref()?.some_total_usec),
        ),
        cpu_pressure_full_delta_usec: delta(
            before
                .as_ref()
                .and_then(|s| s.cpu_pressure.as_ref()?.full_total_usec),
            after
                .as_ref()
                .and_then(|s| s.cpu_pressure.as_ref()?.full_total_usec),
        ),
        memory_pressure_some_delta_usec: delta(
            before
                .as_ref()
                .and_then(|s| s.memory_pressure.as_ref()?.some_total_usec),
            after
                .as_ref()
                .and_then(|s| s.memory_pressure.as_ref()?.some_total_usec),
        ),
        memory_pressure_full_delta_usec: delta(
            before
                .as_ref()
                .and_then(|s| s.memory_pressure.as_ref()?.full_total_usec),
            after
                .as_ref()
                .and_then(|s| s.memory_pressure.as_ref()?.full_total_usec),
        ),
        io_pressure_some_delta_usec: delta(
            before
                .as_ref()
                .and_then(|s| s.io_pressure.as_ref()?.some_total_usec),
            after
                .as_ref()
                .and_then(|s| s.io_pressure.as_ref()?.some_total_usec),
        ),
        io_pressure_full_delta_usec: delta(
            before
                .as_ref()
                .and_then(|s| s.io_pressure.as_ref()?.full_total_usec),
            after
                .as_ref()
                .and_then(|s| s.io_pressure.as_ref()?.full_total_usec),
        ),
        memory_peak_bytes: after
            .as_ref()
            .and_then(|s| s.memory_peak_bytes)
            .or_else(|| before.as_ref().and_then(|s| s.memory_peak_bytes)),
        before,
        after,
    };
    serde_json::to_string(&counters).unwrap_or_else(|_| "null".to_owned())
}

/// Duration, exit status, and optional request-relative offsets and cgroup v2
/// counters of one gate step inside a merge run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StepTiming {
    pub(crate) name: String,
    pub(crate) duration_seconds: u64,
    pub(crate) exit_status: i32,
    #[serde(default)]
    pub(crate) start_offset_seconds: Option<u64>,
    #[serde(default)]
    pub(crate) end_offset_seconds: Option<u64>,
    #[serde(default)]
    pub(crate) cgroup: Option<StepCgroupCounters>,
}

/// One additive sub-step, phase, lead-in, tail, or Cargo build timing event
/// emitted in telemetry v2 (`M1`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TimingSpan {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) category: Option<String>,
    pub(crate) duration_seconds: u64,
    pub(crate) exit_status: i32,
    #[serde(default)]
    pub(crate) start_offset_seconds: Option<u64>,
    #[serde(default)]
    pub(crate) end_offset_seconds: Option<u64>,
}

/// One JSON Lines timing record emitted by `ci/merge-pr.sh` on exit.
/// Supports both legacy v1 lines (`schema_version: None`) and additive v2
/// lines (`schema_version: Some(2)`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GateTimingRecord {
    #[serde(default)]
    pub(crate) schema_version: Option<u32>,
    pub(crate) recorded_at: Timestamp,
    pub(crate) pr: u64,
    pub(crate) head: String,
    pub(crate) gate: String,
    #[serde(default)]
    pub(crate) mode: Option<GateExecutionMode>,
    pub(crate) outcome: GateOutcome,
    pub(crate) exit_status: i32,
    pub(crate) pre_filter_seconds: u64,
    pub(crate) lock_wait_seconds: u64,
    pub(crate) compile_seconds: u64,
    pub(crate) link_seconds: u64,
    pub(crate) compat_check_seconds: u64,
    pub(crate) request_to_verdict_seconds: u64,
    #[serde(default)]
    pub(crate) steps: Vec<StepTiming>,
    #[serde(default)]
    pub(crate) substeps: Vec<TimingSpan>,
    #[serde(default)]
    pub(crate) phases: Vec<TimingSpan>,
    #[serde(default)]
    pub(crate) lead_in: Vec<TimingSpan>,
    #[serde(default)]
    pub(crate) tail: Vec<TimingSpan>,
    #[serde(default)]
    pub(crate) cargo_builds: Vec<TimingSpan>,
    #[serde(default)]
    pub(crate) target_pool: Option<TargetPoolTelemetry>,
}

#[cfg(test)]
impl GateTimingRecord {
    /// Total seconds inside `[0, request_to_verdict_seconds]` covered by the
    /// union of recorded start/end offset spans across lead-in, steps,
    /// substeps, phases, and tail.
    pub(crate) fn attributed_verdict_seconds(&self) -> u64 {
        let cap = self.request_to_verdict_seconds;
        if cap == 0 {
            return 0;
        }
        let mut intervals: Vec<(u64, u64)> = Vec::new();
        for step in &self.steps {
            if let (Some(start), Some(end)) = (step.start_offset_seconds, step.end_offset_seconds) {
                let clamped_start = start.min(cap);
                let clamped_end = end.min(cap);
                if clamped_end > clamped_start {
                    intervals.push((clamped_start, clamped_end));
                }
            }
        }
        for span in self
            .substeps
            .iter()
            .chain(&self.phases)
            .chain(&self.lead_in)
            .chain(&self.tail)
        {
            if let (Some(start), Some(end)) = (span.start_offset_seconds, span.end_offset_seconds) {
                let clamped_start = start.min(cap);
                let clamped_end = end.min(cap);
                if clamped_end > clamped_start {
                    intervals.push((clamped_start, clamped_end));
                }
            }
        }
        if intervals.is_empty() {
            return 0;
        }
        intervals.sort_unstable();
        let mut covered = 0u64;
        let (mut cur_start, mut cur_end) = intervals[0];
        for (start, end) in intervals.into_iter().skip(1) {
            if start <= cur_end {
                cur_end = cur_end.max(end);
            } else {
                covered += cur_end - cur_start;
                cur_start = start;
                cur_end = end;
            }
        }
        covered + (cur_end - cur_start)
    }
}

/// Order-statistic summary of a non-empty or empty set of second durations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Distribution {
    pub(crate) count: usize,
    pub(crate) failed: usize,
    /// Twice the median (p50), avoiding integer rounding loss on even counts.
    pub(crate) twice_p50_seconds: u64,
    pub(crate) p95_seconds: u64,
    pub(crate) max_seconds: u64,
}

impl Distribution {
    pub(crate) fn from_samples(samples: &[(u64, bool)]) -> Self {
        if samples.is_empty() {
            return Self {
                count: 0,
                failed: 0,
                twice_p50_seconds: 0,
                p95_seconds: 0,
                max_seconds: 0,
            };
        }
        let failed = samples.iter().filter(|(_, passed)| !*passed).count();
        let mut sorted: Vec<u64> = samples.iter().map(|(seconds, _)| *seconds).collect();
        sorted.sort_unstable();
        let count = sorted.len();
        let middle = count / 2;
        let twice_p50_seconds = if count % 2 == 1 {
            sorted[middle].saturating_mul(2)
        } else {
            sorted[middle].saturating_add(sorted[middle - 1])
        };
        // Nearest-rank p95 index: ceil(0.95 * n) - 1.
        let p95_index = (count * 95).div_ceil(100).saturating_sub(1).min(count - 1);
        Self {
            count,
            failed,
            twice_p50_seconds,
            p95_seconds: sorted[p95_index],
            max_seconds: sorted[count - 1],
        }
    }

    pub(crate) fn p50_seconds(&self) -> u64 {
        self.twice_p50_seconds.div_ceil(2)
    }
}

/// All-attempts and passed-only distributions computed side by side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SplitDistribution {
    pub(crate) all_attempts: Distribution,
    pub(crate) passed_only: Distribution,
}

impl SplitDistribution {
    pub(crate) fn from_samples(samples: &[(u64, bool)]) -> Self {
        let passed: Vec<(u64, bool)> = samples
            .iter()
            .copied()
            .filter(|(_, passed)| *passed)
            .collect();
        Self {
            all_attempts: Distribution::from_samples(samples),
            passed_only: Distribution::from_samples(&passed),
        }
    }
}

/// Aggregated merge-gate target-slot pool outcomes across recorded runs that
/// carried `target_pool` telemetry (`TC2`, spec `#4360` / `#4366`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TargetPoolSummary {
    pub(crate) runs: usize,
    pub(crate) hits: usize,
    pub(crate) seed_hits: usize,
    pub(crate) misses: usize,
    pub(crate) evicted: usize,
    pub(crate) degraded_single: usize,
    pub(crate) total_mtimes_restored: u64,
}

impl TargetPoolSummary {
    /// Warm hit rate (`hit` + `seed-hit`) in tenths of a percent (`600` = `60.0%`).
    pub(crate) fn hit_rate_tenths_pct(&self) -> u64 {
        let Ok(runs) = u64::try_from(self.runs) else {
            return 0;
        };
        if runs == 0 {
            return 0;
        }
        let warm = u64::try_from(self.hits + self.seed_hits).unwrap_or(u64::MAX);
        warm.saturating_mul(1_000).saturating_add(runs / 2) / runs
    }
}

/// Aggregated gate timing distributions across all recorded invocations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GateTimingSummary {
    pub(crate) request_to_verdict: SplitDistribution,
    pub(crate) lock_wait: SplitDistribution,
    pub(crate) pre_filter: SplitDistribution,
    pub(crate) compile: SplitDistribution,
    pub(crate) link: SplitDistribution,
    pub(crate) compat_check: SplitDistribution,
    pub(crate) by_gate: BTreeMap<String, SplitDistribution>,
    pub(crate) by_step: BTreeMap<String, SplitDistribution>,
    pub(crate) target_pool: TargetPoolSummary,
}

/// Reads every non-blank JSONL timing record from `path`.
pub(crate) fn read_records(path: &Path) -> Result<Vec<GateTimingRecord>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading gate timings from {}", path.display()))?;
    let mut records = Vec::new();
    for (index, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let record: GateTimingRecord = serde_json::from_str(line).with_context(|| {
            format!(
                "parsing gate timing JSONL record at {}:{}",
                path.display(),
                index + 1
            )
        })?;
        records.push(record);
    }
    Ok(records)
}

/// Returns the sibling `.v1.jsonl` legacy archive path for `path`, or `None`
/// when `path` is itself a `.v1.jsonl` archive.
pub(crate) fn archive_path_for(path: &Path) -> Option<PathBuf> {
    let file_name = path.file_name()?.to_str()?;
    if file_name.ends_with(".v1.jsonl") {
        return None;
    }
    let archive_name = if let Some(stem) = file_name.strip_suffix(".jsonl") {
        format!("{stem}.v1.jsonl")
    } else {
        format!("{file_name}.v1.jsonl")
    };
    Some(path.with_file_name(archive_name))
}

/// Reads records from `path`, prepending any archived legacy v1 records from
/// its sibling `.v1.jsonl` file when present so v2 cutover archiving preserves
/// historical distributions in `xtask budgets --timings`.
pub(crate) fn read_records_with_archive(path: &Path) -> Result<Vec<GateTimingRecord>> {
    let mut records = Vec::new();
    if let Some(archive) = archive_path_for(path)
        && archive.exists()
    {
        records.extend(read_records(&archive)?);
    }
    if path.exists() || records.is_empty() {
        records.extend(read_records(path)?);
    }
    Ok(records)
}

/// Computes side-by-side all-attempts and passed-only distributions from
/// `records`.
pub(crate) fn summarize(records: &[GateTimingRecord]) -> GateTimingSummary {
    let sample = |pick: fn(&GateTimingRecord) -> u64| -> SplitDistribution {
        let samples: Vec<(u64, bool)> = records
            .iter()
            .map(|record| (pick(record), record.outcome == GateOutcome::Pass))
            .collect();
        SplitDistribution::from_samples(&samples)
    };

    let mut by_gate_samples: BTreeMap<String, Vec<(u64, bool)>> = BTreeMap::new();
    let mut by_step_samples: BTreeMap<String, Vec<(u64, bool)>> = BTreeMap::new();
    let mut target_pool = TargetPoolSummary::default();
    for record in records {
        let passed = record.outcome == GateOutcome::Pass;
        by_gate_samples
            .entry(record.gate.clone())
            .or_default()
            .push((record.request_to_verdict_seconds, passed));
        for step in &record.steps {
            by_step_samples
                .entry(step.name.clone())
                .or_default()
                .push((step.duration_seconds, step.exit_status == 0));
        }
        if let Some(pool) = &record.target_pool {
            target_pool.runs += 1;
            target_pool.total_mtimes_restored = target_pool
                .total_mtimes_restored
                .saturating_add(pool.mtimes_restored);
            match pool.outcome {
                TargetPoolOutcome::Hit => target_pool.hits += 1,
                TargetPoolOutcome::SeedHit => target_pool.seed_hits += 1,
                TargetPoolOutcome::Miss => target_pool.misses += 1,
                TargetPoolOutcome::Evicted => target_pool.evicted += 1,
                TargetPoolOutcome::DegradedSingle => target_pool.degraded_single += 1,
            }
        }
    }

    GateTimingSummary {
        request_to_verdict: sample(|r| r.request_to_verdict_seconds),
        lock_wait: sample(|r| r.lock_wait_seconds),
        pre_filter: sample(|r| r.pre_filter_seconds),
        compile: sample(|r| r.compile_seconds),
        link: sample(|r| r.link_seconds),
        compat_check: sample(|r| r.compat_check_seconds),
        by_gate: by_gate_samples
            .into_iter()
            .map(|(gate, samples)| (gate, SplitDistribution::from_samples(&samples)))
            .collect(),
        by_step: by_step_samples
            .into_iter()
            .map(|(step, samples)| (step, SplitDistribution::from_samples(&samples)))
            .collect(),
        target_pool,
    }
}

/// Formats `summary` as concise lines showing all-attempts and passed-only
/// distributions side by side.
pub(crate) fn format_summary(
    summary: &GateTimingSummary,
    format_duration: fn(u64) -> String,
) -> Vec<String> {
    let mut lines = Vec::new();
    let emit = |lines: &mut Vec<String>, label: &str, split: &SplitDistribution| {
        lines.push(format!(
            "gate-timing {label}: all-attempts {} | passed-only {}",
            format_distribution(&split.all_attempts, format_duration),
            format_distribution(&split.passed_only, format_duration),
        ));
    };

    emit(
        &mut lines,
        "request-to-verdict",
        &summary.request_to_verdict,
    );
    emit(&mut lines, "lock-wait", &summary.lock_wait);
    emit(&mut lines, "pre-filter", &summary.pre_filter);
    emit(&mut lines, "compile", &summary.compile);
    emit(&mut lines, "link", &summary.link);
    emit(&mut lines, "compat-check", &summary.compat_check);
    for (gate, split) in &summary.by_gate {
        emit(&mut lines, &format!("gate/{gate}"), split);
    }
    for (step, split) in &summary.by_step {
        emit(&mut lines, &format!("step/{step}"), split);
    }
    if summary.target_pool.runs > 0 {
        let tp = &summary.target_pool;
        let pct = tp.hit_rate_tenths_pct();
        lines.push(format!(
            "gate-timing target-pool: {} runs, hit-rate {}.{}% (hit {}, seed-hit {}, miss {}, evicted {}, degraded-single {}, mtimes-restored {})",
            tp.runs,
            pct / 10,
            pct % 10,
            tp.hits,
            tp.seed_hits,
            tp.misses,
            tp.evicted,
            tp.degraded_single,
            tp.total_mtimes_restored,
        ));
    }
    lines
}

fn format_distribution(dist: &Distribution, format_duration: fn(u64) -> String) -> String {
    if dist.count == 0 {
        return "0 runs".to_owned();
    }
    format!(
        "p50 {} p95 {} max {} ({} runs, {} failed)",
        format_duration(dist.p50_seconds()),
        format_duration(dist.p95_seconds),
        format_duration(dist.max_seconds),
        dist.count,
        dist.failed,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(
        pr: u64,
        gate: &str,
        outcome: GateOutcome,
        lock_wait_seconds: u64,
        pre_filter_seconds: u64,
        request_to_verdict_seconds: u64,
        steps: Vec<StepTiming>,
    ) -> GateTimingRecord {
        GateTimingRecord {
            schema_version: None,
            recorded_at: "2026-11-30T04:00:00Z".parse().unwrap(),
            pr,
            head: format!("deadbeef{pr:04}"),
            gate: gate.to_owned(),
            mode: None,
            outcome,
            exit_status: i32::from(outcome == GateOutcome::Fail),
            pre_filter_seconds,
            lock_wait_seconds,
            compile_seconds: 20,
            link_seconds: 10,
            compat_check_seconds: 15,
            request_to_verdict_seconds,
            steps,
            substeps: Vec::new(),
            phases: Vec::new(),
            lead_in: Vec::new(),
            tail: Vec::new(),
            cargo_builds: Vec::new(),
            target_pool: None,
        }
    }

    #[test]
    fn failed_runs_and_lock_wait_are_preserved_in_all_attempts_and_separated_from_passed_only() {
        let records = vec![
            record(
                1,
                "quick",
                GateOutcome::Pass,
                5,
                2,
                60,
                vec![
                    StepTiming {
                        name: "cross-compile".to_owned(),
                        duration_seconds: 20,
                        exit_status: 0,
                        start_offset_seconds: None,
                        end_offset_seconds: None,
                        cgroup: None,
                    },
                    StepTiming {
                        name: "lint".to_owned(),
                        duration_seconds: 30,
                        exit_status: 0,
                        start_offset_seconds: None,
                        end_offset_seconds: None,
                        cgroup: None,
                    },
                ],
            ),
            record(
                2,
                "quick",
                GateOutcome::Fail,
                180,
                3,
                300,
                vec![
                    StepTiming {
                        name: "cross-compile".to_owned(),
                        duration_seconds: 25,
                        exit_status: 0,
                        start_offset_seconds: None,
                        end_offset_seconds: None,
                        cgroup: None,
                    },
                    StepTiming {
                        name: "lint".to_owned(),
                        duration_seconds: 90,
                        exit_status: 1,
                        start_offset_seconds: None,
                        end_offset_seconds: None,
                        cgroup: None,
                    },
                ],
            ),
            record(3, "pre-filter", GateOutcome::Fail, 0, 4, 4, Vec::new()),
        ];

        let summary = summarize(&records);

        assert_eq!(summary.request_to_verdict.all_attempts.count, 3);
        assert_eq!(summary.request_to_verdict.all_attempts.failed, 2);
        // Sorted all-attempts request-to-verdict: [4, 60, 300] -> p50 = 60, p95 = 300, max = 300.
        assert_eq!(summary.request_to_verdict.all_attempts.p50_seconds(), 60);
        assert_eq!(summary.request_to_verdict.all_attempts.p95_seconds, 300);
        assert_eq!(summary.request_to_verdict.all_attempts.max_seconds, 300);

        // Passed-only sees only PR #1 (60 s), while all-attempts preserves PR #2's 180 s lock wait.
        assert_eq!(summary.request_to_verdict.passed_only.count, 1);
        assert_eq!(summary.request_to_verdict.passed_only.failed, 0);
        assert_eq!(summary.request_to_verdict.passed_only.p50_seconds(), 60);

        assert_eq!(summary.lock_wait.all_attempts.max_seconds, 180);
        assert_eq!(summary.lock_wait.passed_only.max_seconds, 5);

        let lint = summary.by_step.get("lint").expect("lint step present");
        assert_eq!(lint.all_attempts.count, 2);
        assert_eq!(lint.all_attempts.failed, 1);
        assert_eq!(lint.all_attempts.max_seconds, 90);
        assert_eq!(lint.passed_only.count, 1);
        assert_eq!(lint.passed_only.max_seconds, 30);
    }

    #[test]
    fn all_failed_runs_still_report_all_attempts_and_zero_passed_only() {
        let records = vec![
            record(10, "quick", GateOutcome::Fail, 120, 2, 240, Vec::new()),
            record(11, "quick", GateOutcome::Fail, 60, 2, 180, Vec::new()),
        ];

        let summary = summarize(&records);

        assert_eq!(summary.request_to_verdict.all_attempts.count, 2);
        assert_eq!(summary.request_to_verdict.all_attempts.failed, 2);
        assert_eq!(summary.request_to_verdict.all_attempts.p50_seconds(), 210);
        assert_eq!(summary.request_to_verdict.passed_only.count, 0);
    }

    #[test]
    fn reads_v1_v2_and_archived_records_and_computes_attributed_coverage() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("gate-timings.v1.jsonl");
        let active = dir.path().join("gate-timings.jsonl");
        std::fs::write(
            &archive,
            r#"{"recorded_at":"2026-11-30T04:00:00Z","pr":1,"head":"aaa","gate":"quick","outcome":"pass","exit_status":0,"pre_filter_seconds":2,"lock_wait_seconds":5,"compile_seconds":20,"link_seconds":10,"compat_check_seconds":15,"request_to_verdict_seconds":60,"steps":[{"name":"lint","duration_seconds":30,"exit_status":0}]}"#,
        )
        .unwrap();
        std::fs::write(
            &active,
            r#"{"schema_version":2,"recorded_at":"2026-12-01T05:00:00Z","pr":2,"head":"bbb","gate":"t2","mode":"standard","outcome":"pass","exit_status":0,"pre_filter_seconds":3,"lock_wait_seconds":7,"compile_seconds":25,"link_seconds":15,"compat_check_seconds":10,"request_to_verdict_seconds":100,"steps":[{"name":"cross-compile","duration_seconds":40,"exit_status":0,"start_offset_seconds":10,"end_offset_seconds":50},{"name":"lint","duration_seconds":45,"exit_status":0,"start_offset_seconds":50,"end_offset_seconds":95}],"substeps":[{"name":"xtask-compat","duration_seconds":10,"exit_status":0,"start_offset_seconds":50,"end_offset_seconds":60}],"phases":[{"name":"host-check","category":"compile","duration_seconds":25,"exit_status":0,"start_offset_seconds":10,"end_offset_seconds":35}],"lead_in":[{"name":"read-pr","duration_seconds":2,"exit_status":0,"start_offset_seconds":0,"end_offset_seconds":2},{"name":"pre-filter","duration_seconds":3,"exit_status":0,"start_offset_seconds":2,"end_offset_seconds":5},{"name":"lock-wait","duration_seconds":5,"exit_status":0,"start_offset_seconds":5,"end_offset_seconds":10}],"tail":[{"name":"verify","duration_seconds":5,"exit_status":0,"start_offset_seconds":95,"end_offset_seconds":100},{"name":"merge-push","duration_seconds":4,"exit_status":0,"start_offset_seconds":100,"end_offset_seconds":104}],"cargo_builds":[{"name":"check","duration_seconds":25,"exit_status":0,"start_offset_seconds":10,"end_offset_seconds":35}]}"#,
        )
        .unwrap();

        let records = read_records_with_archive(&active).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].schema_version, None);
        assert_eq!(records[1].schema_version, Some(2));
        assert_eq!(records[1].mode, Some(GateExecutionMode::Standard));
        assert_eq!(records[1].attributed_verdict_seconds(), 100);
        // Passing the `.v1.jsonl` archive directly does not double-read it.
        assert_eq!(read_records_with_archive(&archive).unwrap().len(), 1);
    }

    #[test]
    fn reads_v2_records_with_populated_and_null_cgroup_counters() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("gate-timings.jsonl");
        std::fs::write(
            &active,
            concat!(
                r#"{"schema_version":2,"recorded_at":"2026-12-02T00:10:00Z","pr":4317,"head":"ccc","gate":"t2","mode":"standard","outcome":"pass","exit_status":0,"pre_filter_seconds":1,"lock_wait_seconds":2,"compile_seconds":10,"link_seconds":5,"compat_check_seconds":0,"request_to_verdict_seconds":20,"steps":[{"name":"lint","duration_seconds":12,"exit_status":0,"start_offset_seconds":3,"end_offset_seconds":15,"cgroup":{"before":{"cpu":{"usage_usec":1000,"user_usec":800,"system_usec":200,"nr_throttled":0,"throttled_usec":0},"cpu_pressure":{"some_total_usec":10,"full_total_usec":2},"memory_pressure":{"some_total_usec":20,"full_total_usec":5},"io_pressure":{"some_total_usec":30,"full_total_usec":8},"memory_current_bytes":1048576,"memory_peak_bytes":2097152},"after":{"cpu":{"usage_usec":4500,"user_usec":3500,"system_usec":1000,"nr_throttled":1,"throttled_usec":150},"cpu_pressure":{"some_total_usec":25,"full_total_usec":6},"memory_pressure":{"some_total_usec":45,"full_total_usec":15},"io_pressure":{"some_total_usec":80,"full_total_usec":18},"memory_current_bytes":3145728,"memory_peak_bytes":4194304},"cpu_usage_delta_usec":3500,"cpu_user_delta_usec":2700,"cpu_system_delta_usec":800,"cpu_throttled_delta_usec":150,"cpu_pressure_some_delta_usec":15,"cpu_pressure_full_delta_usec":4,"memory_pressure_some_delta_usec":25,"memory_pressure_full_delta_usec":10,"io_pressure_some_delta_usec":50,"io_pressure_full_delta_usec":10,"memory_peak_bytes":4194304}},{"name":"dco","duration_seconds":1,"exit_status":0,"start_offset_seconds":15,"end_offset_seconds":16,"cgroup":null}],"substeps":[],"phases":[],"lead_in":[],"tail":[],"cargo_builds":[]}"#,
                "\n",
            ),
        )
        .unwrap();

        let records = read_records(&active).unwrap();
        assert_eq!(records.len(), 1);
        let lint = &records[0].steps[0];
        let cg = lint.cgroup.as_ref().expect("populated cgroup counters");
        assert_eq!(cg.cpu_usage_delta_usec, Some(3500));
        assert_eq!(cg.cpu_user_delta_usec, Some(2700));
        assert_eq!(cg.cpu_system_delta_usec, Some(800));
        assert_eq!(cg.cpu_throttled_delta_usec, Some(150));
        assert_eq!(cg.cpu_pressure_some_delta_usec, Some(15));
        assert_eq!(cg.cpu_pressure_full_delta_usec, Some(4));
        assert_eq!(cg.memory_pressure_some_delta_usec, Some(25));
        assert_eq!(cg.memory_pressure_full_delta_usec, Some(10));
        assert_eq!(cg.io_pressure_some_delta_usec, Some(50));
        assert_eq!(cg.io_pressure_full_delta_usec, Some(10));
        assert_eq!(cg.memory_peak_bytes, Some(4_194_304));
        assert_eq!(
            cg.before.as_ref().unwrap().memory_current_bytes,
            Some(1_048_576)
        );
        assert_eq!(
            cg.after.as_ref().unwrap().memory_current_bytes,
            Some(3_145_728)
        );
        assert_eq!(records[0].steps[1].cgroup, None);
    }

    #[test]
    fn reads_legacy_and_target_pool_v2_records_and_summarizes_hit_rate_and_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("gate-timings.jsonl");
        std::fs::write(
            &active,
            concat!(
                // Legacy v2 without target_pool field
                r#"{"schema_version":2,"recorded_at":"2026-12-02T01:00:00Z","pr":10,"head":"aaa","gate":"quick","mode":"standard","outcome":"pass","exit_status":0,"pre_filter_seconds":1,"lock_wait_seconds":0,"compile_seconds":10,"link_seconds":5,"compat_check_seconds":0,"request_to_verdict_seconds":20,"steps":[],"substeps":[],"phases":[],"lead_in":[],"tail":[],"cargo_builds":[]}"#,
                "\n",
                // v2 with target_pool: null (e.g. pre-filter rejection)
                r#"{"schema_version":2,"recorded_at":"2026-12-02T01:05:00Z","pr":11,"head":"bbb","gate":"pre-filter","mode":"standard","outcome":"fail","exit_status":1,"pre_filter_seconds":2,"lock_wait_seconds":0,"compile_seconds":0,"link_seconds":0,"compat_check_seconds":0,"request_to_verdict_seconds":2,"steps":[],"substeps":[],"phases":[],"lead_in":[],"tail":[],"cargo_builds":[],"target_pool":null}"#,
                "\n",
                // hit
                r#"{"schema_version":2,"recorded_at":"2026-12-02T01:10:00Z","pr":12,"head":"ccc","gate":"t2","mode":"standard","outcome":"pass","exit_status":0,"pre_filter_seconds":1,"lock_wait_seconds":0,"compile_seconds":10,"link_seconds":5,"compat_check_seconds":0,"request_to_verdict_seconds":30,"steps":[],"substeps":[],"phases":[],"lead_in":[],"tail":[],"cargo_builds":[],"target_pool":{"slot_key":"pr-12","outcome":"hit","mtimes_restored":140,"slots_active":2,"free_gb_before":188}}"#,
                "\n",
                // seed-hit
                r#"{"schema_version":2,"recorded_at":"2026-12-02T01:15:00Z","pr":13,"head":"ddd","gate":"t2","mode":"standard","outcome":"pass","exit_status":0,"pre_filter_seconds":1,"lock_wait_seconds":0,"compile_seconds":15,"link_seconds":5,"compat_check_seconds":0,"request_to_verdict_seconds":40,"steps":[],"substeps":[],"phases":[],"lead_in":[],"tail":[],"cargo_builds":[],"target_pool":{"slot_key":"pr-13","outcome":"seed-hit","mtimes_restored":85,"slots_active":2,"free_gb_before":185}}"#,
                "\n",
                // miss
                r#"{"schema_version":2,"recorded_at":"2026-12-02T01:20:00Z","pr":14,"head":"eee","gate":"t2","mode":"standard","outcome":"pass","exit_status":0,"pre_filter_seconds":1,"lock_wait_seconds":0,"compile_seconds":40,"link_seconds":10,"compat_check_seconds":0,"request_to_verdict_seconds":80,"steps":[],"substeps":[],"phases":[],"lead_in":[],"tail":[],"cargo_builds":[],"target_pool":{"slot_key":"pr-14","outcome":"miss","mtimes_restored":0,"slots_active":2,"free_gb_before":180}}"#,
                "\n",
                // evicted
                r#"{"schema_version":2,"recorded_at":"2026-12-02T01:25:00Z","pr":15,"head":"fff","gate":"t2","mode":"standard","outcome":"pass","exit_status":0,"pre_filter_seconds":1,"lock_wait_seconds":0,"compile_seconds":45,"link_seconds":10,"compat_check_seconds":0,"request_to_verdict_seconds":85,"steps":[],"substeps":[],"phases":[],"lead_in":[],"tail":[],"cargo_builds":[],"target_pool":{"slot_key":"pr-15","outcome":"evicted","mtimes_restored":0,"slots_active":2,"free_gb_before":175}}"#,
                "\n",
                // degraded-single
                r#"{"schema_version":2,"recorded_at":"2026-12-02T01:30:00Z","pr":16,"head":"ggg","gate":"t2","mode":"standard","outcome":"fail","exit_status":1,"pre_filter_seconds":1,"lock_wait_seconds":0,"compile_seconds":50,"link_seconds":10,"compat_check_seconds":0,"request_to_verdict_seconds":90,"steps":[],"substeps":[],"phases":[],"lead_in":[],"tail":[],"cargo_builds":[],"target_pool":{"slot_key":"pr-16","outcome":"degraded-single","mtimes_restored":0,"slots_active":1,"free_gb_before":110}}"#,
                "\n",
            ),
        )
        .unwrap();

        let records = read_records(&active).unwrap();
        assert_eq!(records.len(), 7);
        assert_eq!(records[0].target_pool, None);
        assert_eq!(records[1].target_pool, None);
        assert_eq!(
            records[2].target_pool,
            Some(TargetPoolTelemetry {
                slot_key: "pr-12".to_owned(),
                outcome: TargetPoolOutcome::Hit,
                mtimes_restored: 140,
                slots_active: 2,
                free_gb_before: 188,
            })
        );

        let summary = summarize(&records);
        assert_eq!(summary.target_pool.runs, 5);
        assert_eq!(summary.target_pool.hits, 1);
        assert_eq!(summary.target_pool.seed_hits, 1);
        assert_eq!(summary.target_pool.misses, 1);
        assert_eq!(summary.target_pool.evicted, 1);
        assert_eq!(summary.target_pool.degraded_single, 1);
        assert_eq!(summary.target_pool.total_mtimes_restored, 225);

        let lines = format_summary(&summary, |secs| format!("{secs} s"));
        assert!(
            lines.iter().any(|line| {
                line == "gate-timing target-pool: 5 runs, hit-rate 40.0% (hit 1, seed-hit 1, miss 1, evicted 1, degraded-single 1, mtimes-restored 225)"
            }),
            "missing target-pool summary line:\n{}",
            lines.join("\n")
        );
    }
}
