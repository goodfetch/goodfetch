//! Paired `Goodfetch Chromium` vs same-revision `Control build` performance
//! delta evaluation (ADR 0074, owner decision `D6`, Spec #4669 / #4687).
//!
//! Evaluates three complementary benchmark families across paired interleaved
//! runs:
//! 1. `Crossbench` (`BSD-3-Clause`): Speedometer 3.1, `JetStream` 3, and
//!    `MotionMark` 1.3 across `>= 12` interleaved pairs using exact paired
//!    sign-flip permutation tests against the fixed `±2%` `D1` TOST margin.
//! 2. `Browsertime` / `Playwright` paired page loads: `LCP` (ms) and
//!    `LoAF >= 50 ms` (ms).
//! 3. Multi-process `sum(PSS)` (KiB) at `1`, `8`, and `16` open browser pages.
//!
//! Runs in `informational` mode by default during Area 8 bring-up and exposes
//! `--mode blocking` for owner promotion before `1.0` (`#4688`).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous: reads fixture JSON, license-allowlist.toml, and writes reports (STYLE.md)"
)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::check::{self, Finding};
use crate::environment::Environment;
use crate::license_allowlist::{self, Only, Use};
use crate::output;

/// Minimum interleaved pairs required for every `Crossbench` suite (Spec #4669).
pub(crate) const MIN_CROSSBENCH_PAIRS: usize = 12;

/// Default fixed `D1` TOST equivalence margin (`±2%`).
pub(crate) const DEFAULT_TOST_MARGIN_PCT: f64 = 2.0;

/// Two-sided significance level for exact sign-flip superiority check.
const DEFAULT_ALPHA: f64 = 0.05;

/// One-sided tail alpha for 90% TOST equivalence interval (`1 - 2 * 0.05 = 90%`).
const TOST_TAIL_ALPHA: f64 = 0.05;

/// Maximum paired block count for exact `2^n` meet-in-the-middle enumeration.
const EXACT_SIGN_FLIP_MAX_BLOCKS: usize = 20;

/// Gate enforcement mode for Goodfetch Chromium vs Control build perf delta.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GateMode {
    /// Area 8 bring-up default: reports regressions cleanly and exits `0`.
    #[default]
    Informational,
    /// Release-gate promotion mode (`#4688` / `D6`): fails closed (`exit 1`)
    /// when any suite regresses beyond the TOST margin.
    Blocking,
}

#[derive(Args)]
pub(crate) struct Arguments {
    /// JSON file carrying paired `Crossbench`, `Browsertime`/`Playwright`, and
    /// `1`/`8`/`16`-page `sum(PSS)` measurements.
    #[arg(long)]
    pub(crate) input: PathBuf,
    /// Informational (default during Area 8 bring-up) vs blocking release gate.
    #[arg(long, value_enum, default_value_t = GateMode::Informational)]
    pub(crate) mode: GateMode,
    /// Fixed `D1` TOST equivalence margin in percent (default `2.0` for `±2%`).
    #[arg(long, default_value_t = DEFAULT_TOST_MARGIN_PCT)]
    pub(crate) tost_margin_pct: f64,
    /// Optional path to write the structured JSON evaluation report.
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
    /// Optional path to write a JUnit XML report for the `chromium-build` tier.
    #[arg(long)]
    pub(crate) junit: Option<PathBuf>,
}

/// Published Standing verdict matching Spec #4659 (`goodfetch-bench::stats::StandingVerdict`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StandingVerdict {
    Ahead,
    Behind,
    Equivalent,
    Inconclusive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MetricDirection {
    /// Higher score is better (Speedometer, `JetStream`, `MotionMark`).
    HigherIsBetter,
    /// Lower latency / memory is better (LCP, `LoAF` >= 50 ms, `sum(PSS)`).
    LowerIsBetter,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ToolLicenseRecord {
    pub(crate) name: String,
    pub(crate) license_spdx: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PairedSample {
    pub(crate) pair_index: usize,
    pub(crate) control: f64,
    pub(crate) goodfetch: f64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CrossbenchInput {
    pub(crate) speedometer_3_1: Vec<PairedSample>,
    pub(crate) jetstream_3: Vec<PairedSample>,
    pub(crate) motionmark_1_3: Vec<PairedSample>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PageLoadInput {
    pub(crate) lcp_ms: Vec<PairedSample>,
    pub(crate) loaf_ge_50ms_ms: Vec<PairedSample>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::struct_field_names,
    reason = "JSON schema explicitly names the 1-, 8-, and 16-page multi-process PSS buckets"
)]
pub(crate) struct MultiPagePssInput {
    pub(crate) pages_1: Vec<PairedSample>,
    pub(crate) pages_8: Vec<PairedSample>,
    pub(crate) pages_16: Vec<PairedSample>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PerfDeltaInput {
    #[serde(default = "default_tool_licenses")]
    pub(crate) tools: Vec<ToolLicenseRecord>,
    pub(crate) crossbench: CrossbenchInput,
    pub(crate) page_loads: PageLoadInput,
    pub(crate) multi_page_pss_kib: MultiPagePssInput,
}

fn default_tool_licenses() -> Vec<ToolLicenseRecord> {
    vec![
        ToolLicenseRecord {
            name: "crossbench".to_owned(),
            license_spdx: "BSD-3-Clause".to_owned(),
        },
        ToolLicenseRecord {
            name: "browsertime".to_owned(),
            license_spdx: "MIT".to_owned(),
        },
        ToolLicenseRecord {
            name: "playwright".to_owned(),
            license_spdx: "Apache-2.0".to_owned(),
        },
    ]
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SuiteEvaluation {
    pub(crate) id: String,
    pub(crate) family: String,
    pub(crate) pairs: usize,
    /// Oriented Hodges-Lehmann delta in percent (`< 0` = Goodfetch Chromium regressed).
    pub(crate) delta_pct: f64,
    /// Exact 90% sign-flip TOST confidence interval in percent `(low, high)`.
    pub(crate) tost90_pct: (f64, f64),
    /// Exact two-sided paired sign-flip permutation p-value.
    pub(crate) p_value: f64,
    pub(crate) standing: StandingVerdict,
    pub(crate) regression_flagged: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PerfDeltaReport {
    pub(crate) schema_version: u32,
    pub(crate) mode: GateMode,
    pub(crate) tost_margin_pct: f64,
    pub(crate) regressions_count: usize,
    pub(crate) tools: Vec<ToolLicenseRecord>,
    pub(crate) suites: Vec<SuiteEvaluation>,
}

pub(crate) fn run(arguments: &Arguments, environment: &Environment) -> Result<ExitCode> {
    let report = evaluate_file(
        &environment.root,
        &environment.path(&arguments.input),
        arguments.mode,
        arguments.tost_margin_pct,
    )?;

    let rendered =
        serde_json::to_string_pretty(&report).context("serializing perf-delta report")?;
    if let Some(out) = &arguments.out {
        let out_path = environment.path(out);
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(&out_path, format!("{rendered}\n"))
            .with_context(|| format!("writing {}", out_path.display()))?;
    }

    let findings = regression_findings(&report);
    output::line(&format!(
        "perf_delta_mode={} regressions={} margin_pct={:.2}",
        match report.mode {
            GateMode::Informational => "informational",
            GateMode::Blocking => "blocking",
        },
        report.regressions_count,
        report.tost_margin_pct
    ));
    for suite in &report.suites {
        output::line(&format!(
            "  {}: pairs={} delta={:+.2}% tost90=[{:+.2}%, {:+.2}%] p={:.4} standing={:?}",
            suite.id,
            suite.pairs,
            suite.delta_pct,
            suite.tost90_pct.0,
            suite.tost90_pct.1,
            suite.p_value,
            suite.standing
        ));
    }

    if let Some(junit_path) = &arguments.junit {
        let failure = if report.mode == GateMode::Blocking && !findings.is_empty() {
            Some(
                findings
                    .iter()
                    .map(|f| format!("{} ({}): {}", f.kind, f.subject, f.message))
                    .collect::<Vec<_>>()
                    .join("; "),
            )
        } else {
            None
        };
        write_perf_junit(
            &environment.path(junit_path),
            "chromium-control-perf-delta",
            failure.as_deref(),
        )?;
    }

    match report.mode {
        GateMode::Informational => Ok(ExitCode::SUCCESS),
        GateMode::Blocking => Ok(check::report(&findings)),
    }
}

pub(crate) fn evaluate_file(
    root: &Path,
    input_path: &Path,
    mode: GateMode,
    tost_margin_pct: f64,
) -> Result<PerfDeltaReport> {
    if !tost_margin_pct.is_finite() || tost_margin_pct <= 0.0 || tost_margin_pct >= 50.0 {
        bail!("--tost-margin-pct must be finite and in (0, 50), got {tost_margin_pct}");
    }
    let raw = std::fs::read_to_string(input_path)
        .with_context(|| format!("reading {}", input_path.display()))?;
    let input: PerfDeltaInput =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", input_path.display()))?;

    verify_tool_licenses(root, &input.tools)?;

    let rope_delta = (1.0 + tost_margin_pct / 100.0).ln();
    let suites = vec![
        evaluate_suite(
            "crossbench/speedometer_3_1",
            "crossbench",
            &input.crossbench.speedometer_3_1,
            MIN_CROSSBENCH_PAIRS,
            MetricDirection::HigherIsBetter,
            rope_delta,
        )?,
        evaluate_suite(
            "crossbench/jetstream_3",
            "crossbench",
            &input.crossbench.jetstream_3,
            MIN_CROSSBENCH_PAIRS,
            MetricDirection::HigherIsBetter,
            rope_delta,
        )?,
        evaluate_suite(
            "crossbench/motionmark_1_3",
            "crossbench",
            &input.crossbench.motionmark_1_3,
            MIN_CROSSBENCH_PAIRS,
            MetricDirection::HigherIsBetter,
            rope_delta,
        )?,
        evaluate_suite(
            "page_loads/lcp_ms",
            "browsertime_playwright",
            &input.page_loads.lcp_ms,
            1,
            MetricDirection::LowerIsBetter,
            rope_delta,
        )?,
        evaluate_suite(
            "page_loads/loaf_ge_50ms_ms",
            "browsertime_playwright",
            &input.page_loads.loaf_ge_50ms_ms,
            1,
            MetricDirection::LowerIsBetter,
            rope_delta,
        )?,
        evaluate_suite(
            "multi_page_pss_kib/pages_1",
            "multi_page_pss",
            &input.multi_page_pss_kib.pages_1,
            1,
            MetricDirection::LowerIsBetter,
            rope_delta,
        )?,
        evaluate_suite(
            "multi_page_pss_kib/pages_8",
            "multi_page_pss",
            &input.multi_page_pss_kib.pages_8,
            1,
            MetricDirection::LowerIsBetter,
            rope_delta,
        )?,
        evaluate_suite(
            "multi_page_pss_kib/pages_16",
            "multi_page_pss",
            &input.multi_page_pss_kib.pages_16,
            1,
            MetricDirection::LowerIsBetter,
            rope_delta,
        )?,
    ];

    let regressions_count = suites.iter().filter(|s| s.regression_flagged).count();
    Ok(PerfDeltaReport {
        schema_version: 1,
        mode,
        tost_margin_pct,
        regressions_count,
        tools: input.tools,
        suites,
    })
}

pub(crate) fn regression_findings(report: &PerfDeltaReport) -> Vec<Finding> {
    report
        .suites
        .iter()
        .filter(|suite| suite.regression_flagged)
        .map(|suite| {
            Finding::new(
                "chromium-perf-regression",
                &suite.id,
                format!(
                    "Goodfetch Chromium regressed by {:+.2}% (90% TOST CI [{:+.2}%, {:+.2}%], p={:.4}) beyond ±{:.2}% D1 TOST margin",
                    suite.delta_pct,
                    suite.tost90_pct.0,
                    suite.tost90_pct.1,
                    suite.p_value,
                    report.tost_margin_pct
                ),
            )
        })
        .collect()
}

/// Verifies every external benchmark tool (`Crossbench`, `Browsertime`,
/// `Playwright`, etc.) carries an SPDX license permitted by the repository's
/// `license-allowlist.toml` (ADR 0018).
pub(crate) fn verify_tool_licenses(root: &Path, tools: &[ToolLicenseRecord]) -> Result<()> {
    if tools.is_empty() {
        bail!("external tool license list must not be empty");
    }
    let allowlist = license_allowlist::read(root)?;
    let permitted: HashSet<&str> = allowlist
        .iter()
        .filter(|entry| entry.only.is_none() || entry.only == Some(Only::Use(Use::UnmodifiedFiles)))
        .map(|entry| entry.id.as_str())
        .collect();

    for tool in tools {
        if !permitted.contains(tool.license_spdx.as_str()) {
            bail!(
                "external tool `{}` license `{}` is not permitted by `{}`",
                tool.name,
                tool.license_spdx,
                license_allowlist::PATH
            );
        }
    }
    Ok(())
}

fn evaluate_suite(
    id: &str,
    family: &str,
    samples: &[PairedSample],
    min_pairs: usize,
    direction: MetricDirection,
    rope_delta: f64,
) -> Result<SuiteEvaluation> {
    if samples.len() < min_pairs {
        bail!(
            "suite `{id}` has {} paired sample(s), fewer than required minimum {min_pairs}",
            samples.len()
        );
    }
    let mut seen_indices = HashSet::with_capacity(samples.len());
    let mut diffs = Vec::with_capacity(samples.len());
    for sample in samples {
        if !seen_indices.insert(sample.pair_index) {
            bail!(
                "suite `{id}` has duplicate pair_index {}",
                sample.pair_index
            );
        }
        if !sample.control.is_finite() || !sample.goodfetch.is_finite() {
            bail!(
                "suite `{id}` pair {} has non-finite value (control={}, goodfetch={})",
                sample.pair_index,
                sample.control,
                sample.goodfetch
            );
        }
        if sample.control <= 0.0 || sample.goodfetch <= 0.0 {
            bail!(
                "suite `{id}` pair {} has non-positive value (control={}, goodfetch={})",
                sample.pair_index,
                sample.control,
                sample.goodfetch
            );
        }
        // Orient log-ratio so `< 0` always means Goodfetch Chromium regressed vs Control.
        let log_ratio = match direction {
            MetricDirection::HigherIsBetter => (sample.goodfetch / sample.control).ln(),
            MetricDirection::LowerIsBetter => (sample.control / sample.goodfetch).ln(),
        };
        diffs.push(log_ratio);
    }

    let hl = hodges_lehmann(&diffs);
    let p_value = exact_sign_flip_p(&diffs);
    let (lo90, hi90) = exact_sign_flip_ci(&diffs, TOST_TAIL_ALPHA);

    let standing = if lo90 >= -rope_delta && hi90 <= rope_delta {
        StandingVerdict::Equivalent
    } else if hi90 < -rope_delta && p_value < DEFAULT_ALPHA {
        StandingVerdict::Behind
    } else if lo90 > rope_delta && p_value < DEFAULT_ALPHA {
        StandingVerdict::Ahead
    } else {
        StandingVerdict::Inconclusive
    };

    Ok(SuiteEvaluation {
        id: id.to_owned(),
        family: family.to_owned(),
        pairs: diffs.len(),
        delta_pct: log_to_pct(hl),
        tost90_pct: (log_to_pct(lo90), log_to_pct(hi90)),
        p_value,
        standing,
        regression_flagged: standing == StandingVerdict::Behind,
    })
}

fn log_to_pct(log_ratio: f64) -> f64 {
    (log_ratio.exp() - 1.0) * 100.0
}

fn hodges_lehmann(diffs: &[f64]) -> f64 {
    let n = diffs.len();
    let mut walsh = Vec::with_capacity(n * (n + 1) / 2);
    for (i, &a) in diffs.iter().enumerate() {
        for &b in &diffs[i..] {
            walsh.push(f64::midpoint(a, b));
        }
    }
    walsh.sort_by(f64::total_cmp);
    let mid = walsh.len() / 2;
    if walsh.len().is_multiple_of(2) {
        f64::midpoint(walsh[mid - 1], walsh[mid])
    } else {
        walsh[mid]
    }
}

fn all_signed_sums(values: &[f64]) -> Vec<f64> {
    let mut sums = Vec::with_capacity(1usize << values.len());
    sums.push(0.0);
    for &v in values {
        let current_len = sums.len();
        for idx in 0..current_len {
            let base = sums[idx];
            sums[idx] = base - v;
            sums.push(base + v);
        }
    }
    sums.sort_by(f64::total_cmp);
    sums
}

/// Exact two-sided paired sign-flip permutation p-value (`2^n` exhaustive
/// meet-in-the-middle for `n <= 20`, matching `goodfetch-bench::stats`).
#[expect(
    clippy::cast_precision_loss,
    reason = "exact 2^n permutation counts (<= 2^20) fit cleanly in f64"
)]
pub(crate) fn exact_sign_flip_p(diffs: &[f64]) -> f64 {
    let n = diffs.len().min(EXACT_SIGN_FLIP_MAX_BLOCKS);
    let slice = &diffs[..n];
    let t_obs = slice.iter().copied().sum::<f64>().abs();
    let abs_scale = slice.iter().map(|d| d.abs()).sum::<f64>();
    let eps = 64.0 * f64::EPSILON * abs_scale.max(1.0);
    if t_obs <= eps {
        return 1.0;
    }
    let threshold = (t_obs - eps).max(0.0);
    let count_ge = count_signed_sums_ge(slice, threshold);
    let total = 1u64 << n;
    let extreme = count_ge.saturating_mul(2).clamp(2, total);
    extreme as f64 / total as f64
}

/// Exact paired sign-flip test-inversion confidence interval at one-sided
/// `tail_alpha` (`0.05` => 90% TOST CI, `0.025` => 95% CI).
#[expect(
    clippy::cast_precision_loss,
    reason = "exact 2^n permutation counts (<= 2^20) fit cleanly in f64"
)]
pub(crate) fn exact_sign_flip_ci(diffs: &[f64], tail_alpha: f64) -> (f64, f64) {
    let n = diffs.len().min(EXACT_SIGN_FLIP_MAX_BLOCKS);
    let slice = &diffs[..n];
    let min_d = slice.iter().copied().fold(f64::INFINITY, f64::min);
    let max_d = slice.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let total = (1u64 << n) as f64;
    let mut shifted = vec![0.0; n];

    // Lower bound: smallest theta such that P(T(d - theta) >= obs(d - theta)) >= tail_alpha.
    let mut lo_l = min_d - 1.0;
    let mut lo_r = max_d + 1.0;
    for _ in 0..60 {
        let mid = f64::midpoint(lo_l, lo_r);
        for (dst, &d) in shifted.iter_mut().zip(slice) {
            *dst = d - mid;
        }
        let obs: f64 = shifted.iter().copied().sum();
        let eps = 64.0 * f64::EPSILON * shifted.iter().map(|x| x.abs()).sum::<f64>().max(1.0);
        let p_upper = count_signed_sums_ge(&shifted, obs - eps) as f64 / total;
        if p_upper >= tail_alpha {
            lo_r = mid;
        } else {
            lo_l = mid;
        }
    }

    // Upper bound: largest theta such that P(T(theta - d) >= obs(theta - d)) >= tail_alpha.
    let mut hi_l = min_d - 1.0;
    let mut hi_r = max_d + 1.0;
    for _ in 0..60 {
        let mid = f64::midpoint(hi_l, hi_r);
        for (dst, &d) in shifted.iter_mut().zip(slice) {
            *dst = mid - d;
        }
        let obs: f64 = shifted.iter().copied().sum();
        let eps = 64.0 * f64::EPSILON * shifted.iter().map(|x| x.abs()).sum::<f64>().max(1.0);
        let p_lower = count_signed_sums_ge(&shifted, obs - eps) as f64 / total;
        if p_lower >= tail_alpha {
            hi_l = mid;
        } else {
            hi_r = mid;
        }
    }

    (lo_r, hi_l)
}

fn count_signed_sums_ge(values: &[f64], threshold: f64) -> u64 {
    let mid = values.len() / 2;
    let left = all_signed_sums(&values[..mid]);
    let right = all_signed_sums(&values[mid..]);
    let mut count = 0u64;
    let mut j = right.len();
    for &a in &left {
        while j > 0 && a + right[j - 1] >= threshold {
            j -= 1;
        }
        count += (right.len() - j) as u64;
    }
    count
}

fn write_perf_junit(path: &Path, name: &str, failure: Option<&str>) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let (failures, body) = match failure {
        None => (
            0,
            format!("    <testcase classname=\"chromium-build\" name=\"{name}\" time=\"0.0\"/>\n"),
        ),
        Some(message) => {
            let escaped = message
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;");
            (
                1,
                format!(
                    "    <testcase classname=\"chromium-build\" name=\"{name}\" time=\"0.0\">\n      <failure message=\"{escaped}\"/>\n    </testcase>\n"
                ),
            )
        }
    };
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites tests=\"1\" failures=\"{failures}\">\n  <testsuite name=\"chromium-build\" tests=\"1\" failures=\"{failures}\">\n{body}  </testsuite>\n</testsuites>\n"
    );
    std::fs::write(path, xml).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_sign_flip_tost_flags_3pct_regression_and_passes_equivalent_pairs() {
        let rope = (1.02_f64).ln();
        let eq_samples: Vec<PairedSample> = (0..12)
            .map(|i| PairedSample {
                pair_index: i,
                control: 100.0,
                goodfetch: if i % 2 == 0 { 100.2 } else { 99.8 },
            })
            .collect();
        let eq = evaluate_suite(
            "crossbench/speedometer_3_1",
            "crossbench",
            &eq_samples,
            12,
            MetricDirection::HigherIsBetter,
            rope,
        )
        .unwrap();
        assert_eq!(eq.standing, StandingVerdict::Equivalent);
        assert!(!eq.regression_flagged);

        let reg_samples: Vec<PairedSample> = (0..12)
            .map(|i| PairedSample {
                pair_index: i,
                control: 100.0,
                goodfetch: if i % 2 == 0 { 97.1 } else { 96.9 },
            })
            .collect();
        let reg = evaluate_suite(
            "crossbench/speedometer_3_1",
            "crossbench",
            &reg_samples,
            12,
            MetricDirection::HigherIsBetter,
            rope,
        )
        .unwrap();
        assert_eq!(reg.standing, StandingVerdict::Behind);
        assert!(reg.regression_flagged);
        assert!(reg.delta_pct < -2.5 && reg.delta_pct > -3.5);
    }

    #[test]
    fn fewer_than_12_crossbench_pairs_fails_closed() {
        let samples: Vec<PairedSample> = (0..11)
            .map(|i| PairedSample {
                pair_index: i,
                control: 100.0,
                goodfetch: 100.0,
            })
            .collect();
        assert!(
            evaluate_suite(
                "crossbench/jetstream_3",
                "crossbench",
                &samples,
                12,
                MetricDirection::HigherIsBetter,
                (1.02_f64).ln(),
            )
            .is_err()
        );
    }
}
