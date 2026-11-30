//! Structured per-gate timing telemetry (`T-A0`, ADR 0135): reads JSON Lines
//! records emitted by `ci/merge-pr.sh` for every merge gate invocation — both
//! passed and failed, including pre-lock rejections and lock waits — and
//! computes separate all-attempts and passed-only latency distributions so
//! `T1`/`T2` budgets never suffer from survivor bias.

use std::collections::BTreeMap;
use std::path::Path;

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

/// Duration and exit status of one gate step inside a merge run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StepTiming {
    pub(crate) name: String,
    pub(crate) duration_seconds: u64,
    pub(crate) exit_status: i32,
}

/// One JSON Lines timing record emitted by `ci/merge-pr.sh` on exit.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GateTimingRecord {
    pub(crate) recorded_at: Timestamp,
    pub(crate) pr: u64,
    pub(crate) head: String,
    pub(crate) gate: String,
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
            recorded_at: "2026-11-30T04:00:00Z".parse().unwrap(),
            pr,
            head: format!("deadbeef{pr:04}"),
            gate: gate.to_owned(),
            outcome,
            exit_status: i32::from(outcome == GateOutcome::Fail),
            pre_filter_seconds,
            lock_wait_seconds,
            compile_seconds: 20,
            link_seconds: 10,
            compat_check_seconds: 15,
            request_to_verdict_seconds,
            steps,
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
                    },
                    StepTiming {
                        name: "lint".to_owned(),
                        duration_seconds: 30,
                        exit_status: 0,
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
                    },
                    StepTiming {
                        name: "lint".to_owned(),
                        duration_seconds: 90,
                        exit_status: 1,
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
}
