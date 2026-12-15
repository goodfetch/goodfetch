//! Paired `Goodfetch Chromium` vs same-revision `Control build` performance
//! delta evaluation (ADR 0074, owner decision `D6`, Spec #4669 / #4687).
//!
//! Evaluates three complementary benchmark families across paired interleaved
//! runs:
//! 1. `Crossbench` (`BSD-3-Clause`): Speedometer 3.1, `JetStream` 3, and
//!    `MotionMark` 1.3 across `>= 12` interleaved pairs using exact paired
//!    sign-flip permutation tests (`n <= 20`) or deterministic Monte Carlo
//!    resampling (`n > 20`) against the fixed `±2%` `D1` TOST margin.
//! 2. `Browsertime` / `Playwright` paired page loads: `LCP` (ms) and
//!    `LoAF >= 50 ms` (ms, `>= 0.0` ms allowed).
//! 3. Multi-process `sum(PSS)` (KiB) at `1`, `8`, and `16` open browser pages.
//!
//! Supports both pre-collected JSON input (`--input`) and on-demand local
//! benchmark execution (`--goodfetch-browser` + `--control-browser`) invoking
//! `Crossbench`, `Browsertime`, and `Playwright` with workspace
//! `license-allowlist.toml` enforcement and Linux `/proc` `sum(PSS)` capture.
//!
//! Runs in `informational` mode by default during Area 8 bring-up and exposes
//! `--mode blocking` for owner promotion before `1.0` (`#4688`).
//!
//! Size: one cohesive `xtask chromium gate perf-delta` command combining its
//! paired measurement schema, on-demand tool runner, exact/Monte Carlo
//! sign-flip TOST evaluator, and unit tests.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous: runs benchmark tools, reads /proc smaps and license-allowlist.toml, and writes reports (STYLE.md)"
)]

use std::collections::{BTreeSet, HashSet};
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};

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

/// Two-sided significance level for paired sign-flip superiority check.
const DEFAULT_ALPHA: f64 = 0.05;

/// One-sided tail alpha for 95% superiority confidence interval (`1 - 2 * 0.025 = 95%`).
const CI95_TAIL_ALPHA: f64 = 0.025;

/// One-sided tail alpha for 90% TOST equivalence interval (`1 - 2 * 0.05 = 90%`).
const TOST_TAIL_ALPHA: f64 = 0.05;

/// Maximum paired block count for exact `2^n` meet-in-the-middle enumeration.
const EXACT_SIGN_FLIP_MAX_BLOCKS: usize = 20;

/// Deterministic Monte Carlo resample count for `n > 20` paired blocks
/// (matches `goodfetch-bench::stats` floor of `10_000` resamples).
const MC_RESAMPLES: usize = 10_000;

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
    /// Pre-collected JSON file carrying paired `Crossbench`,
    /// `Browsertime`/`Playwright`, and `1`/`8`/`16`-page `sum(PSS)` measurements.
    #[arg(long)]
    pub(crate) input: Option<PathBuf>,
    /// Goodfetch Chromium browser executable for on-demand runner mode.
    #[arg(long)]
    pub(crate) goodfetch_browser: Option<PathBuf>,
    /// Same-revision Control Chromium browser executable for on-demand runner mode.
    #[arg(long)]
    pub(crate) control_browser: Option<PathBuf>,
    /// Optional `crossbench` executable path for on-demand runner mode.
    #[arg(long, default_value = "crossbench")]
    pub(crate) crossbench_bin: PathBuf,
    /// Optional `browsertime` executable path for on-demand runner mode.
    #[arg(long, default_value = "browsertime")]
    pub(crate) browsertime_bin: PathBuf,
    /// Optional `playwright` runner executable path for `1`/`8`/`16`-page PSS capture.
    #[arg(long, default_value = "playwright")]
    pub(crate) playwright_bin: PathBuf,
    /// Interleaved pair count for on-demand runner mode (`>= 12`).
    #[arg(long, default_value_t = MIN_CROSSBENCH_PAIRS)]
    pub(crate) pairs: usize,
    /// Target URL for `Browsertime`/`Playwright` page loads and multi-page PSS capture.
    #[arg(long, default_value = "http://127.0.0.1:8080/")]
    pub(crate) target_url: String,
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
    /// Paired sign-flip 95% superiority confidence interval in percent `(low, high)`,
    /// or `None` when `1 / 2^n > 0.025` (`n <= 5`).
    pub(crate) ci95_pct: Option<(f64, f64)>,
    /// Paired sign-flip 90% TOST equivalence confidence interval in percent `(low, high)`,
    /// or `None` when `1 / 2^n > 0.05` (`n <= 4`).
    pub(crate) tost90_pct: Option<(f64, f64)>,
    /// Two-sided paired sign-flip permutation p-value (exact for `n <= 20`,
    /// deterministic Monte Carlo for `n > 20`).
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

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.0.as_mut().and_then(|child| child.stdout.take())
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub(crate) fn run(arguments: &Arguments, environment: &Environment) -> Result<ExitCode> {
    let report = match (
        &arguments.input,
        &arguments.goodfetch_browser,
        &arguments.control_browser,
    ) {
        (Some(input_path), None, None) => evaluate_file(
            &environment.root,
            &environment.path(input_path),
            arguments.mode,
            arguments.tost_margin_pct,
        )?,
        (None, Some(goodfetch_browser), Some(control_browser)) => {
            let input = collect_on_demand_measurements(
                &environment.root,
                &environment.path(goodfetch_browser),
                &environment.path(control_browser),
                &resolve_tool_path(environment, &arguments.crossbench_bin),
                &resolve_tool_path(environment, &arguments.browsertime_bin),
                &resolve_tool_path(environment, &arguments.playwright_bin),
                arguments.pairs,
                &arguments.target_url,
            )?;
            evaluate_input(
                &environment.root,
                &input,
                arguments.mode,
                arguments.tost_margin_pct,
            )?
        }
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
            bail!(
                "pass either --input <file> OR (--goodfetch-browser <path> --control-browser <path>), not both"
            );
        }
        (None, _, _) => {
            bail!(
                "pass either --input <file> OR both --goodfetch-browser <path> and --control-browser <path>"
            );
        }
    };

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
    print_summary(&report);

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
        super::write_junit(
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

pub(crate) fn print_summary(report: &PerfDeltaReport) {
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
        let ci95 = format_ci(suite.ci95_pct);
        let tost90 = format_ci(suite.tost90_pct);
        output::line(&format!(
            "  {}: pairs={} delta={:+.2}% ci95={ci95} tost90={tost90} p={:.4} standing={:?}",
            suite.id, suite.pairs, suite.delta_pct, suite.p_value, suite.standing
        ));
    }
}

fn format_ci(ci: Option<(f64, f64)>) -> String {
    match ci {
        Some((lo, hi)) => format!("[{lo:+.2}%, {hi:+.2}%]"),
        None => "[n/a]".to_owned(),
    }
}

fn resolve_tool_path(environment: &Environment, raw: &Path) -> PathBuf {
    if raw.components().count() > 1 {
        environment.path(raw)
    } else {
        raw.to_path_buf()
    }
}

pub(crate) fn evaluate_file(
    root: &Path,
    input_path: &Path,
    mode: GateMode,
    tost_margin_pct: f64,
) -> Result<PerfDeltaReport> {
    let raw = std::fs::read_to_string(input_path)
        .with_context(|| format!("reading {}", input_path.display()))?;
    let input: PerfDeltaInput =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", input_path.display()))?;
    evaluate_input(root, &input, mode, tost_margin_pct)
}

pub(crate) fn evaluate_input(
    root: &Path,
    input: &PerfDeltaInput,
    mode: GateMode,
    tost_margin_pct: f64,
) -> Result<PerfDeltaReport> {
    if !tost_margin_pct.is_finite() || tost_margin_pct <= 0.0 || tost_margin_pct >= 50.0 {
        bail!("--tost-margin-pct must be finite and in (0, 50), got {tost_margin_pct}");
    }

    verify_tool_licenses(root, &input.tools)?;

    let rope_delta = (1.0 + tost_margin_pct / 100.0).ln();
    let suites = vec![
        evaluate_suite(
            "crossbench/speedometer_3_1",
            "crossbench",
            &input.crossbench.speedometer_3_1,
            MIN_CROSSBENCH_PAIRS,
            MetricDirection::HigherIsBetter,
            false,
            rope_delta,
        )?,
        evaluate_suite(
            "crossbench/jetstream_3",
            "crossbench",
            &input.crossbench.jetstream_3,
            MIN_CROSSBENCH_PAIRS,
            MetricDirection::HigherIsBetter,
            false,
            rope_delta,
        )?,
        evaluate_suite(
            "crossbench/motionmark_1_3",
            "crossbench",
            &input.crossbench.motionmark_1_3,
            MIN_CROSSBENCH_PAIRS,
            MetricDirection::HigherIsBetter,
            false,
            rope_delta,
        )?,
        evaluate_suite(
            "page_loads/lcp_ms",
            "browsertime_playwright",
            &input.page_loads.lcp_ms,
            1,
            MetricDirection::LowerIsBetter,
            false,
            rope_delta,
        )?,
        evaluate_suite(
            "page_loads/loaf_ge_50ms_ms",
            "browsertime_playwright",
            &input.page_loads.loaf_ge_50ms_ms,
            1,
            MetricDirection::LowerIsBetter,
            true,
            rope_delta,
        )?,
        evaluate_suite(
            "multi_page_pss_kib/pages_1",
            "multi_page_pss",
            &input.multi_page_pss_kib.pages_1,
            1,
            MetricDirection::LowerIsBetter,
            false,
            rope_delta,
        )?,
        evaluate_suite(
            "multi_page_pss_kib/pages_8",
            "multi_page_pss",
            &input.multi_page_pss_kib.pages_8,
            1,
            MetricDirection::LowerIsBetter,
            false,
            rope_delta,
        )?,
        evaluate_suite(
            "multi_page_pss_kib/pages_16",
            "multi_page_pss",
            &input.multi_page_pss_kib.pages_16,
            1,
            MetricDirection::LowerIsBetter,
            false,
            rope_delta,
        )?,
    ];

    let regressions_count = suites.iter().filter(|s| s.regression_flagged).count();
    Ok(PerfDeltaReport {
        schema_version: 1,
        mode,
        tost_margin_pct,
        regressions_count,
        tools: input.tools.clone(),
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
                    "Goodfetch Chromium regressed by {:+.2}% (95% CI {}, 90% TOST CI {}, p={:.4}) beyond ±{:.2}% D1 TOST margin",
                    suite.delta_pct,
                    format_ci(suite.ci95_pct),
                    format_ci(suite.tost90_pct),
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

fn collect_crossbench_pair(
    crossbench_bin: &Path,
    suite: &str,
    control_browser: &Path,
    goodfetch_browser: &Path,
    pair_index: usize,
    control_first: bool,
) -> Result<PairedSample> {
    let (control, goodfetch) = run_interleaved_pair(control_first, |is_gf| {
        let browser = if is_gf {
            goodfetch_browser
        } else {
            control_browser
        };
        run_crossbench_suite(crossbench_bin, suite, browser)
    })?;
    Ok(PairedSample {
        pair_index,
        control,
        goodfetch,
    })
}

fn collect_multipage_pss_pair(
    playwright_bin: &Path,
    control_browser: &Path,
    goodfetch_browser: &Path,
    pages: usize,
    target_url: &str,
    pair_index: usize,
    control_first: bool,
) -> Result<PairedSample> {
    let (control, goodfetch) = run_interleaved_pair(control_first, |is_gf| {
        let browser = if is_gf {
            goodfetch_browser
        } else {
            control_browser
        };
        measure_multipage_pss_kib(playwright_bin, browser, pages, target_url)
    })?;
    Ok(PairedSample {
        pair_index,
        control,
        goodfetch,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "on-demand runner pairs both browser binaries with external benchmark executables"
)]
fn collect_on_demand_measurements(
    root: &Path,
    goodfetch_browser: &Path,
    control_browser: &Path,
    crossbench_bin: &Path,
    browsertime_bin: &Path,
    playwright_bin: &Path,
    pairs: usize,
    target_url: &str,
) -> Result<PerfDeltaInput> {
    if pairs < MIN_CROSSBENCH_PAIRS {
        bail!("--pairs must be at least {MIN_CROSSBENCH_PAIRS}, got {pairs}");
    }
    if !goodfetch_browser.is_file() {
        bail!(
            "--goodfetch-browser {} does not exist",
            goodfetch_browser.display()
        );
    }
    if !control_browser.is_file() {
        bail!(
            "--control-browser {} does not exist",
            control_browser.display()
        );
    }

    let tools = default_tool_licenses();
    verify_tool_licenses(root, &tools)?;

    let mut speedo = Vec::with_capacity(pairs);
    let mut jetstream = Vec::with_capacity(pairs);
    let mut motionmark = Vec::with_capacity(pairs);
    let mut lcp = Vec::with_capacity(pairs);
    let mut loaf = Vec::with_capacity(pairs);
    let mut pss_1 = Vec::with_capacity(pairs);
    let mut pss_8 = Vec::with_capacity(pairs);
    let mut pss_16 = Vec::with_capacity(pairs);

    for pair_index in 0..pairs {
        let control_first = pair_index.is_multiple_of(2);
        speedo.push(collect_crossbench_pair(
            crossbench_bin,
            "speedometer_3.1",
            control_browser,
            goodfetch_browser,
            pair_index,
            control_first,
        )?);
        jetstream.push(collect_crossbench_pair(
            crossbench_bin,
            "jetstream_3.0",
            control_browser,
            goodfetch_browser,
            pair_index,
            control_first,
        )?);
        motionmark.push(collect_crossbench_pair(
            crossbench_bin,
            "motionmark_1.3",
            control_browser,
            goodfetch_browser,
            pair_index,
            control_first,
        )?);

        let ((lcp_ctrl, loaf_ctrl), (lcp_gf, loaf_gf)) =
            run_interleaved_pair(control_first, |is_gf| {
                let browser = if is_gf {
                    goodfetch_browser
                } else {
                    control_browser
                };
                run_browsertime_page_load(browsertime_bin, browser, target_url)
            })?;
        lcp.push(PairedSample {
            pair_index,
            control: lcp_ctrl,
            goodfetch: lcp_gf,
        });
        loaf.push(PairedSample {
            pair_index,
            control: loaf_ctrl,
            goodfetch: loaf_gf,
        });

        for (pages, bucket) in [(1usize, &mut pss_1), (8, &mut pss_8), (16, &mut pss_16)] {
            bucket.push(collect_multipage_pss_pair(
                playwright_bin,
                control_browser,
                goodfetch_browser,
                pages,
                target_url,
                pair_index,
                control_first,
            )?);
        }
    }

    Ok(PerfDeltaInput {
        tools,
        crossbench: CrossbenchInput {
            speedometer_3_1: speedo,
            jetstream_3: jetstream,
            motionmark_1_3: motionmark,
        },
        page_loads: PageLoadInput {
            lcp_ms: lcp,
            loaf_ge_50ms_ms: loaf,
        },
        multi_page_pss_kib: MultiPagePssInput {
            pages_1: pss_1,
            pages_8: pss_8,
            pages_16: pss_16,
        },
    })
}

fn run_interleaved_pair<T, F>(control_first: bool, mut measure: F) -> Result<(T, T)>
where
    F: FnMut(bool) -> Result<T>,
{
    if control_first {
        let control = measure(false)?;
        let goodfetch = measure(true)?;
        Ok((control, goodfetch))
    } else {
        let goodfetch = measure(true)?;
        let control = measure(false)?;
        Ok((control, goodfetch))
    }
}

fn run_crossbench_suite(crossbench_bin: &Path, suite: &str, browser: &Path) -> Result<f64> {
    let out_dir = tempfile::tempdir().context("creating crossbench output directory")?;
    let output = Command::new(crossbench_bin)
        .arg(suite)
        .arg("--browser")
        .arg(browser)
        .arg("--out-dir")
        .arg(out_dir.path())
        .output()
        .with_context(|| {
            format!(
                "spawning crossbench `{}` for suite `{suite}`",
                crossbench_bin.display()
            )
        })?;
    if !output.status.success() {
        bail!(
            "crossbench `{suite}` exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let result_file = out_dir.path().join("cb.results.json");
    let raw = if result_file.is_file() {
        std::fs::read_to_string(&result_file)
            .with_context(|| format!("reading {}", result_file.display()))?
    } else {
        String::from_utf8(output.stdout).context("crossbench stdout is UTF-8")?
    };
    let parsed: serde_json::Value = serde_json::from_str(raw.trim())
        .with_context(|| format!("parsing crossbench `{suite}` JSON output: {}", raw.trim()))?;
    parsed
        .get("score")
        .and_then(serde_json::Value::as_f64)
        .or_else(|| parsed.get("geomean").and_then(serde_json::Value::as_f64))
        .with_context(|| format!("crossbench `{suite}` JSON missing numeric `score` or `geomean`"))
}

fn run_browsertime_page_load(
    browsertime_bin: &Path,
    browser: &Path,
    target_url: &str,
) -> Result<(f64, f64)> {
    let out_dir = tempfile::tempdir().context("creating browsertime output directory")?;
    let output = Command::new(browsertime_bin)
        .args(["--browser", "chrome", "--chrome.binaryPath"])
        .arg(browser)
        .args(["--iterations", "1", "--resultDir"])
        .arg(out_dir.path())
        .arg(target_url)
        .output()
        .with_context(|| format!("spawning browsertime `{}`", browsertime_bin.display()))?;
    if !output.status.success() {
        bail!(
            "browsertime exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let result_file = out_dir.path().join("browsertime.json");
    let raw = if result_file.is_file() {
        std::fs::read_to_string(&result_file)
            .with_context(|| format!("reading {}", result_file.display()))?
    } else {
        String::from_utf8(output.stdout).context("browsertime stdout is UTF-8")?
    };
    let parsed: serde_json::Value = serde_json::from_str(raw.trim())
        .with_context(|| format!("parsing browsertime JSON output: {}", raw.trim()))?;
    let lcp = parsed
        .get("lcp_ms")
        .and_then(serde_json::Value::as_f64)
        .or_else(|| parsed["statistics"]["timings"]["largestContentfulPaint"]["median"].as_f64())
        .context("browsertime JSON missing numeric `lcp_ms`")?;
    let loaf = parsed
        .get("loaf_ge_50ms_ms")
        .and_then(serde_json::Value::as_f64)
        .or_else(|| parsed["statistics"]["timings"]["loafGe50ms"]["median"].as_f64())
        .context("browsertime JSON missing numeric `loaf_ge_50ms_ms`")?;
    Ok((lcp, loaf))
}

#[derive(Deserialize)]
struct MultiPageReadyLine {
    #[serde(default)]
    pids: Vec<u32>,
    #[serde(default)]
    root_pid: Option<u32>,
}

fn measure_multipage_pss_kib(
    playwright_bin: &Path,
    browser: &Path,
    pages: usize,
    target_url: &str,
) -> Result<f64> {
    let child = Command::new(playwright_bin)
        .args(["open-pages", "--browser"])
        .arg(browser)
        .args([
            "--pages",
            &pages.to_string(),
            "--url",
            target_url,
            "--hold-ready",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| {
            format!(
                "spawning playwright `{}` for {pages}-page PSS capture",
                playwright_bin.display()
            )
        })?;
    let mut guard = ChildGuard::new(child);
    let stdout = guard.take_stdout().context("playwright stdout is piped")?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let bytes = reader
        .read_line(&mut line)
        .context("reading playwright ready line")?;
    if bytes == 0 {
        bail!("playwright exited before emitting ready PID JSON for {pages} pages");
    }
    let ready: MultiPageReadyLine = serde_json::from_str(line.trim()).with_context(|| {
        format!(
            "parsing playwright ready JSON for {pages} pages: {}",
            line.trim()
        )
    })?;
    let mut pids = BTreeSet::new();
    for pid in ready.pids {
        collect_process_tree_pids(pid, &mut pids);
    }
    if let Some(root_pid) = ready.root_pid {
        collect_process_tree_pids(root_pid, &mut pids);
    }
    if pids.is_empty() {
        bail!("playwright ready JSON for {pages} pages reported zero PIDs");
    }
    let pid_list: Vec<u32> = pids.into_iter().collect();
    collect_proc_sum_pss_kib(&pid_list)
}

fn collect_process_tree_pids(pid: u32, out: &mut BTreeSet<u32>) {
    if !out.insert(pid) {
        return;
    }
    let task_dir = PathBuf::from(format!("/proc/{pid}/task"));
    let Ok(entries) = std::fs::read_dir(task_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let children_path = entry.path().join("children");
        let Ok(raw) = std::fs::read_to_string(children_path) else {
            continue;
        };
        for token in raw.split_whitespace() {
            if let Ok(child_pid) = token.parse::<u32>() {
                collect_process_tree_pids(child_pid, out);
            }
        }
    }
}

/// Sums `/proc/<pid>/smaps_rollup` (falling back to `/proc/<pid>/smaps`)
/// `Pss:` KiB across all `pids`. Fails closed if zero readable processes yield
/// a `Pss:` reading.
#[expect(
    clippy::cast_precision_loss,
    reason = "total browser PSS in KiB stays well below 2^52"
)]
pub(crate) fn collect_proc_sum_pss_kib(pids: &[u32]) -> Result<f64> {
    let mut total_kib = 0u64;
    let mut measured = 0usize;
    for &pid in pids {
        let rollup = PathBuf::from(format!("/proc/{pid}/smaps_rollup"));
        let smaps = PathBuf::from(format!("/proc/{pid}/smaps"));
        let raw = std::fs::read_to_string(&rollup)
            .or_else(|_| std::fs::read_to_string(&smaps))
            .with_context(|| {
                format!("reading /proc/{pid}/smaps_rollup or /proc/{pid}/smaps for PSS")
            })?;
        let pss = parse_smaps_pss_kib(&raw)
            .with_context(|| format!("parsing Pss: KiB from /proc/{pid}"))?;
        total_kib = total_kib.saturating_add(pss);
        measured += 1;
    }
    if measured == 0 || total_kib == 0 {
        bail!("failed to read positive /proc sum(PSS) across {pids:?}");
    }
    Ok(total_kib as f64)
}

/// Parses and sums all `Pss: <n> kB` lines from Linux `/proc/<pid>/smaps_rollup`
/// or `/proc/<pid>/smaps`.
pub(crate) fn parse_smaps_pss_kib(contents: &str) -> Option<u64> {
    let mut sum = 0u64;
    let mut saw_pss = false;
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("Pss:") {
            let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
            sum = sum.saturating_add(kib);
            saw_pss = true;
        }
    }
    saw_pss.then_some(sum)
}

fn evaluate_suite(
    id: &str,
    family: &str,
    samples: &[PairedSample],
    min_pairs: usize,
    direction: MetricDirection,
    allow_zero: bool,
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
        if allow_zero {
            if sample.control < 0.0 || sample.goodfetch < 0.0 {
                bail!(
                    "suite `{id}` pair {} has negative value (control={}, goodfetch={})",
                    sample.pair_index,
                    sample.control,
                    sample.goodfetch
                );
            }
        } else if sample.control <= 0.0 || sample.goodfetch <= 0.0 {
            bail!(
                "suite `{id}` pair {} has non-positive value (control={}, goodfetch={})",
                sample.pair_index,
                sample.control,
                sample.goodfetch
            );
        }
        // Orient log-ratio so `< 0` always means Goodfetch Chromium regressed vs Control.
        let log_ratio = if allow_zero && (sample.control == 0.0 || sample.goodfetch == 0.0) {
            if sample.control == 0.0 && sample.goodfetch == 0.0 {
                0.0
            } else {
                match direction {
                    MetricDirection::HigherIsBetter => {
                        ((sample.goodfetch + 1.0) / (sample.control + 1.0)).ln()
                    }
                    MetricDirection::LowerIsBetter => {
                        ((sample.control + 1.0) / (sample.goodfetch + 1.0)).ln()
                    }
                }
            }
        } else {
            match direction {
                MetricDirection::HigherIsBetter => (sample.goodfetch / sample.control).ln(),
                MetricDirection::LowerIsBetter => (sample.control / sample.goodfetch).ln(),
            }
        };
        diffs.push(log_ratio);
    }

    let seed = derive_suite_seed(id);
    let hl = hodges_lehmann(&diffs);
    let p_value = sign_flip_p(&diffs, seed);
    let ci95 = sign_flip_ci(&diffs, CI95_TAIL_ALPHA, seed);
    let tost90 = sign_flip_ci(&diffs, TOST_TAIL_ALPHA, seed);

    let standing = match (ci95, tost90) {
        (Some((ci_lo, ci_hi)), Some((tost_lo, tost_hi))) => {
            if tost_lo >= -rope_delta && tost_hi <= rope_delta {
                StandingVerdict::Equivalent
            } else if ci_hi < -rope_delta && p_value < DEFAULT_ALPHA {
                StandingVerdict::Behind
            } else if ci_lo > rope_delta && p_value < DEFAULT_ALPHA {
                StandingVerdict::Ahead
            } else {
                StandingVerdict::Inconclusive
            }
        }
        _ => StandingVerdict::Inconclusive,
    };

    Ok(SuiteEvaluation {
        id: id.to_owned(),
        family: family.to_owned(),
        pairs: diffs.len(),
        delta_pct: log_to_pct(hl),
        ci95_pct: ci95.map(|(lo, hi)| (log_to_pct(lo), log_to_pct(hi))),
        tost90_pct: tost90.map(|(lo, hi)| (log_to_pct(lo), log_to_pct(hi))),
        p_value,
        standing,
        regression_flagged: standing == StandingVerdict::Behind,
    })
}

fn derive_suite_seed(id: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

struct SplitMix64(u64);

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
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
    sums.sort_unstable_by(f64::total_cmp);
    sums
}

/// Two-sided paired sign-flip permutation p-value: exact `2^n`
/// meet-in-the-middle for `n <= 20`, deterministic Monte Carlo fallback
/// (`10_000` resamples) for `n > 20` matching `goodfetch-bench::stats`.
#[expect(
    clippy::cast_precision_loss,
    reason = "exact 2^n permutation counts (<= 2^20) and Monte Carlo resample counts fit cleanly in f64"
)]
pub(crate) fn sign_flip_p(diffs: &[f64], seed: u64) -> f64 {
    let n = diffs.len();
    if n == 0 {
        return 1.0;
    }
    let t_obs = diffs.iter().copied().sum::<f64>().abs();
    let abs_scale = diffs.iter().map(|d| d.abs()).sum::<f64>();
    let eps = 64.0 * f64::EPSILON * abs_scale.max(1.0);
    if t_obs <= eps {
        return 1.0;
    }
    let threshold = (t_obs - eps).max(0.0);
    if n <= EXACT_SIGN_FLIP_MAX_BLOCKS {
        let count_ge = count_signed_sums_ge(diffs, threshold);
        let total = 1u64 << n;
        let extreme = count_ge.saturating_mul(2).clamp(2, total);
        return extreme as f64 / total as f64;
    }

    let mut rng = SplitMix64::new(seed);
    let mut extreme = 0usize;
    for _ in 0..MC_RESAMPLES {
        let mut sum = 0.0_f64;
        let mut idx = 0;
        while idx < n {
            let mut bits = rng.next_u64();
            let chunk = (n - idx).min(64);
            for _ in 0..chunk {
                let d = diffs[idx];
                if (bits & 1) != 0 {
                    sum += d;
                } else {
                    sum -= d;
                }
                bits >>= 1;
                idx += 1;
            }
        }
        if sum.abs() >= threshold {
            extreme += 1;
        }
    }
    (1 + extreme) as f64 / (1 + MC_RESAMPLES) as f64
}

/// Paired sign-flip test-inversion confidence interval at one-sided
/// `tail_alpha` (`0.05` => 90% TOST CI, `0.025` => 95% CI).
///
/// Uses exact `2^n` subset-sum inversion for `n <= 20` (returning `None` when
/// `1 / 2^n > tail_alpha`) and deterministic Monte Carlo subset-mean inversion
/// for `n > 20`, matching `goodfetch-bench::stats`.
pub(crate) fn sign_flip_ci(diffs: &[f64], tail_alpha: f64, seed: u64) -> Option<(f64, f64)> {
    if diffs.is_empty() || !tail_alpha.is_finite() || tail_alpha <= 0.0 || tail_alpha >= 0.5 {
        return None;
    }
    if diffs.len() <= EXACT_SIGN_FLIP_MAX_BLOCKS {
        return exact_sign_flip_ci_exhaustive(diffs, tail_alpha);
    }
    let means = mc_sign_flip_subset_means(diffs, seed);
    select_mc_inversion_ci(&means, tail_alpha)
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "exact 2^n permutation counts (<= 2^20) fit cleanly in f64 and u64"
)]
fn exact_sign_flip_ci_exhaustive(diffs: &[f64], tail_alpha: f64) -> Option<(f64, f64)> {
    let n = diffs.len();
    let total = 1u64 << n;
    let reject_max = (tail_alpha * total as f64 + 1e-12).floor() as u64;
    if reject_max < 1 {
        // 1 / 2^n > tail_alpha: no location shift can be rejected at this level.
        return None;
    }
    let target = reject_max + 1;
    let low = exact_sign_flip_lower_bound(diffs, target);
    let neg: Vec<f64> = diffs.iter().map(|&d| -d).collect();
    let high = -exact_sign_flip_lower_bound(&neg, target);
    Some((low.min(high), low.max(high)))
}

fn exact_sign_flip_lower_bound(diffs: &[f64], target: u64) -> f64 {
    let min_d = diffs.iter().copied().fold(f64::INFINITY, f64::min);
    let max_d = diffs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if (max_d - min_d).abs() <= 1e-15 {
        return min_d;
    }
    let mid_idx = diffs.len() / 2;
    let mut left_buf = Vec::with_capacity(1usize << mid_idx);
    let mut right_buf = Vec::with_capacity(1usize << (diffs.len() - mid_idx));
    let span = max_d - min_d;
    let mut lo = min_d - span * 1e-12 - 1e-12;
    let mut hi = max_d;
    for _ in 0..56 {
        let mid = f64::midpoint(lo, hi);
        if count_shifted_subset_sums_le(diffs, mid, &mut left_buf, &mut right_buf) >= target {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    hi.clamp(min_d, max_d)
}

fn count_shifted_subset_sums_le(
    diffs: &[f64],
    theta: f64,
    left: &mut Vec<f64>,
    right: &mut Vec<f64>,
) -> u64 {
    let mid = diffs.len() / 2;
    fill_subset_sums_shifted(&diffs[..mid], theta, left);
    fill_subset_sums_shifted(&diffs[mid..], theta, right);
    let scale = diffs.iter().map(|d| (d - theta).abs()).sum::<f64>();
    let eps = 64.0 * f64::EPSILON * scale.max(1.0);
    let mut count = 0u64;
    let mut j = right.len();
    for &a in left.iter() {
        while j > 0 && a + right[j - 1] > eps {
            j -= 1;
        }
        count += j as u64;
    }
    count
}

fn fill_subset_sums_shifted(slice: &[f64], theta: f64, sums: &mut Vec<f64>) {
    sums.clear();
    sums.push(0.0);
    for &d in slice {
        let shifted = d - theta;
        let len = sums.len();
        for i in 0..len {
            sums.push(sums[i] + shifted);
        }
    }
    sums.sort_unstable_by(f64::total_cmp);
}

#[expect(
    clippy::cast_precision_loss,
    reason = "subset counts stay small and convert cleanly to f64"
)]
fn mc_sign_flip_subset_means(diffs: &[f64], seed: u64) -> Vec<f64> {
    let n = diffs.len();
    let mut rng = SplitMix64::new(seed ^ 0x9E37_79B9_7F4A_7C15);
    let mut means = Vec::with_capacity(MC_RESAMPLES);
    while means.len() < MC_RESAMPLES {
        let mut sum = 0.0_f64;
        let mut count = 0usize;
        let mut idx = 0;
        while idx < n {
            let mut bits = rng.next_u64();
            let chunk = (n - idx).min(64);
            for _ in 0..chunk {
                if (bits & 1) != 0 {
                    sum += diffs[idx];
                    count += 1;
                }
                bits >>= 1;
                idx += 1;
            }
        }
        if count > 0 {
            means.push(sum / count as f64);
        }
    }
    means.sort_unstable_by(f64::total_cmp);
    means
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Monte Carlo order-statistic indices are small positive integers"
)]
fn select_mc_inversion_ci(sorted_means: &[f64], tail_alpha: f64) -> Option<(f64, f64)> {
    let r = sorted_means.len();
    if r == 0 {
        return None;
    }
    let k = (tail_alpha * (1 + r) as f64 + 1e-12).floor() as usize;
    if k == 0 || k > r / 2 {
        return None;
    }
    let low = sorted_means[k - 1];
    let high = sorted_means[r - k];
    Some((low.min(high), low.max(high)))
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

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    /// Paired differences few enough to count every sign pattern and subset.
    /// `goodfetch-bench/src/stats.rs` tests its own sign-flip code on the
    /// same ones, so the two cannot drift apart.
    const SHARED_DIFFS: [f64; 8] = [-2.0, 0.0, 1.0, 1.0, 2.0, 3.0, 5.0, 6.0];

    #[test]
    fn sign_flip_p_is_the_share_of_the_shared_vectors_signs_at_least_as_extreme() {
        let p = sign_flip_p(&SHARED_DIFFS, 0);

        // 24 of the 256 sign patterns reach the observed absolute sum.
        assert!((p - 24.0 / 256.0).abs() < f64::EPSILON, "p = {p}");
    }

    /// The ends are the sixth and the twelfth mean from each end of the 255
    /// nonempty subsets.
    #[rstest]
    #[case::tail_of_a_fortieth(0.025, (-1.0 / 3.0, 13.0 / 3.0))]
    #[case::tail_of_a_twentieth(0.05, (0.25, 3.75))]
    fn sign_flip_interval_ends_on_the_shared_vectors_subset_means(
        #[case] tail: f64,
        #[case] expected: (f64, f64),
    ) {
        let (low, high) = sign_flip_ci(&SHARED_DIFFS, tail, 0).expect("a finite interval");

        assert!(
            (low - expected.0).abs() < 1e-12 && (high - expected.1).abs() < 1e-12,
            "interval = {low}..{high}"
        );
    }

    #[test]
    fn sign_flip_interval_of_equal_differences_is_that_difference_past_the_exact_limit() {
        // Every subset has the same mean, whatever subsets are drawn.
        let interval = sign_flip_ci(&[2.0; 21], 0.025, 0);

        assert_eq!(interval, Some((2.0, 2.0)));
    }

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
            false,
            rope,
        )
        .unwrap();
        assert_eq!(eq.standing, StandingVerdict::Equivalent);
        assert!(!eq.regression_flagged);
        assert!(eq.ci95_pct.is_some());
        assert!(eq.tost90_pct.is_some());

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
            false,
            rope,
        )
        .unwrap();
        assert_eq!(reg.standing, StandingVerdict::Behind);
        assert!(reg.regression_flagged);
        assert!(reg.delta_pct < -2.5 && reg.delta_pct > -3.5);
    }

    #[test]
    fn small_n_below_permutation_power_returns_none_and_inconclusive() {
        // n = 4 -> 1/2^4 = 0.0625 > 0.05 (TOST) and > 0.025 (95% CI): both must be None -> Inconclusive.
        let diffs = vec![-0.05, -0.05, -0.05, -0.05];
        assert_eq!(sign_flip_ci(&diffs, TOST_TAIL_ALPHA, 1), None);
        assert_eq!(sign_flip_ci(&diffs, CI95_TAIL_ALPHA, 1), None);

        let samples: Vec<PairedSample> = (0..4)
            .map(|i| PairedSample {
                pair_index: i,
                control: 100.0,
                goodfetch: 90.0,
            })
            .collect();
        let eval = evaluate_suite(
            "page_loads/lcp_ms",
            "browsertime_playwright",
            &samples,
            1,
            MetricDirection::HigherIsBetter,
            false,
            (1.02_f64).ln(),
        )
        .unwrap();
        assert_eq!(eval.ci95_pct, None);
        assert_eq!(eval.tost90_pct, None);
        assert_eq!(eval.standing, StandingVerdict::Inconclusive);
        assert!(!eval.regression_flagged);
    }

    #[test]
    fn large_n_above_20_uses_all_pairs_via_deterministic_monte_carlo() {
        // Put 20 neutral pairs first and 12 regressed pairs at indices 20..32:
        // silent truncation to [..20] would miss the regression completely, while
        // Monte Carlo over all 32 pairs sees the negative shift and is deterministic.
        let mut samples = Vec::new();
        for i in 0..20 {
            samples.push(PairedSample {
                pair_index: i,
                control: 100.0,
                goodfetch: 97.5,
            });
        }
        for i in 20..32 {
            samples.push(PairedSample {
                pair_index: i,
                control: 100.0,
                goodfetch: 94.0,
            });
        }
        let first = evaluate_suite(
            "crossbench/speedometer_3_1",
            "crossbench",
            &samples,
            12,
            MetricDirection::HigherIsBetter,
            false,
            (1.02_f64).ln(),
        )
        .unwrap();
        let second = evaluate_suite(
            "crossbench/speedometer_3_1",
            "crossbench",
            &samples,
            12,
            MetricDirection::HigherIsBetter,
            false,
            (1.02_f64).ln(),
        )
        .unwrap();
        assert_eq!(first.pairs, 32);
        assert_eq!(first.standing, StandingVerdict::Behind);
        assert_eq!(first.p_value, second.p_value);
        assert_eq!(first.ci95_pct, second.ci95_pct);
        assert_eq!(first.tost90_pct, second.tost90_pct);
    }

    #[test]
    fn loaf_ge_50ms_allows_valid_zero_ms_values() {
        let samples: Vec<PairedSample> = (0..12)
            .map(|i| PairedSample {
                pair_index: i,
                control: 0.0,
                goodfetch: 0.0,
            })
            .collect();
        let eval = evaluate_suite(
            "page_loads/loaf_ge_50ms_ms",
            "browsertime_playwright",
            &samples,
            1,
            MetricDirection::LowerIsBetter,
            true,
            (1.02_f64).ln(),
        )
        .unwrap();
        assert_eq!(eval.standing, StandingVerdict::Equivalent);
        assert!((eval.delta_pct).abs() < 1e-9);

        // Negative values still fail closed.
        let bad = vec![PairedSample {
            pair_index: 0,
            control: -1.0,
            goodfetch: 0.0,
        }];
        assert!(
            evaluate_suite(
                "page_loads/loaf_ge_50ms_ms",
                "browsertime_playwright",
                &bad,
                1,
                MetricDirection::LowerIsBetter,
                true,
                (1.02_f64).ln(),
            )
            .is_err()
        );
    }

    #[test]
    fn smaps_pss_parser_sums_multiple_entries() {
        let raw = "Name: rollup\nRss: 24000 kB\nPss: 12345 kB\nPss_Anon: 10000 kB\nPss: 655 kB\n";
        assert_eq!(parse_smaps_pss_kib(raw), Some(13_000));
        assert_eq!(parse_smaps_pss_kib("Rss: 24000 kB\n"), None);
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
                false,
                (1.02_f64).ln(),
            )
            .is_err()
        );
    }
}
