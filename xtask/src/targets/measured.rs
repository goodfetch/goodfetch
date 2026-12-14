//! What `report` reads: hyperfine's export of each Product's startup, the
//! peaks `xtask rss measure` wrote, the latest `just compare`
//! report and the optimization pass's write-ups. A missing file is a
//! figure not measured yet, never an error.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use goodfetch_protocol::catalog::Product;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::rss::crawl::CONCURRENCY;
use crate::rss::peaks::{self, Peak, parse_name};
use crate::rss::scenario::Scenario;

/// The peaks file in the measured folder.
pub(crate) const PEAKS: &str = "peaks.jsonl";

/// hyperfine's export of one Product's startup, in the measured folder.
pub(crate) fn startup_file(product: Product) -> String {
    format!("startup-{}.json", product.as_str())
}

/// One timed command of a hyperfine export, in either of its formats.
#[derive(Deserialize)]
#[serde(untagged)]
enum Timed {
    /// hyperfine 2's (its schema 2): a summary per metric.
    Summarized { summary: Summary },
    /// hyperfine 1's: the wall-clock figures at the top, in seconds.
    Flat { median: f64, times: Vec<f64> },
}

#[derive(Deserialize)]
struct Summary {
    time_wall_clock: Metric,
}

/// One metric's summary over the runs, in seconds for a time.
#[derive(Deserialize)]
struct Metric {
    median: f64,
    count: usize,
}

impl Timed {
    fn startup(self) -> Startup {
        match self {
            Self::Summarized { summary } => Startup {
                median_seconds: summary.time_wall_clock.median,
                runs: summary.time_wall_clock.count,
            },
            Self::Flat { median, times } => Startup {
                median_seconds: median,
                runs: times.len(),
            },
        }
    }
}

#[derive(Deserialize)]
struct HyperfineExport {
    results: Vec<Timed>,
}

/// A Product's startup to `hello`: hyperfine's median over its runs.
pub(crate) struct Startup {
    pub(crate) median_seconds: f64,
    pub(crate) runs: usize,
}

/// One tool's median pages per second in scenario 1 of a `just compare`
/// report; the crawl's peaks are the resident-memory check's crawl
/// scenarios'.
#[derive(Deserialize)]
pub(crate) struct CrawlFigures {
    pub(crate) pages_per_second: f64,
}

#[derive(Deserialize)]
pub(crate) struct SpiderTools {
    pub(crate) foxhound: CrawlFigures,
    pub(crate) spider: CrawlFigures,
}

/// One tool's figures at one point of the sizes cell: its peak, when
/// measured.
#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum SizeFigures {
    Measured { peak_bytes: u64 },
    NotMeasured {},
}

/// One size and concurrency of the sizes cell, each tool's figures by its
/// name.
#[derive(Deserialize)]
pub(crate) struct SizePoint {
    pub(crate) site_pages: u64,
    pub(crate) concurrency: u32,
    pub(crate) tools: BTreeMap<String, SizeFigures>,
}

/// The sizes cell of a `just compare` report.
#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum Sizes {
    NotRun {},
    Measured { points: Vec<SizePoint> },
}

/// Expected `schema_version` of a unified `goodfetch-bench compare` JSON report.
const UNIFIED_BENCH_REPORT_SCHEMA_VERSION: &str = "goodfetch-bench.layer3.report.v1";

/// Tagged missing reason matching `goodfetch_bench::types::MissingReason`.
#[derive(Debug, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case", deny_unknown_fields)]
enum TaggedMissingReason {
    NotInstrumented,
    ProcessExitedBeforeSample,
    NoSamplesCollected,
    SourceUnavailable {
        #[expect(
            dead_code,
            reason = "deserialized to enforce deny_unknown_fields against goodfetch-bench schema"
        )]
        detail: String,
    },
}

/// Tagged telemetry measurement matching `goodfetch_bench::types::Metric<T>` (#4659, #4449).
#[derive(Debug, Deserialize)]
#[serde(
    tag = "status",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum TaggedMetric<T> {
    Measured(T),
    Partial {
        value: T,
        #[expect(
            dead_code,
            reason = "deserialized to enforce deny_unknown_fields against goodfetch-bench schema"
        )]
        reason: String,
    },
    Missing(
        #[expect(
            dead_code,
            reason = "validates tagged MissingReason payload via deny_unknown_fields against goodfetch-bench schema"
        )]
        TaggedMissingReason,
    ),
    Denied,
    Unsupported,
    NotApplicable,
}

impl<T: Copy> TaggedMetric<T> {
    const fn copied_value(&self) -> Option<T> {
        match self {
            Self::Measured(value) | Self::Partial { value, .. } => Some(*value),
            Self::Missing(_) | Self::Denied | Self::Unsupported | Self::NotApplicable => None,
        }
    }
}

/// Explicit named cell binding `UnifiedTargetsSummary` figures to one measured cell (#4449).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnifiedTargetsCell {
    #[expect(
        dead_code,
        reason = "deserialized to enforce deny_unknown_fields against goodfetch-bench TargetsCell"
    )]
    family: String,
    #[expect(
        dead_code,
        reason = "deserialized to enforce deny_unknown_fields against goodfetch-bench TargetsCell"
    )]
    compile_axis: String,
    #[expect(
        dead_code,
        reason = "deserialized to enforce deny_unknown_fields against goodfetch-bench TargetsCell"
    )]
    guarantee_axis: String,
    #[expect(
        dead_code,
        reason = "deserialized to enforce deny_unknown_fields against goodfetch-bench TargetsCell"
    )]
    network_profile: String,
    site_pages: u64,
    concurrency: u32,
}

/// One Spider size-cell point with explicit `(site_pages, concurrency)` binding (#4449).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnifiedSizePoint {
    site_pages: u64,
    concurrency: u32,
    spider_peak_memory_bytes: TaggedMetric<u64>,
}

/// Unified `goodfetch-bench` Layer 3 competitive report (`goodfetch-bench.layer3.report.v1`).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnifiedBenchReport {
    schema_version: String,
    commit: String,
    #[expect(
        dead_code,
        reason = "validated as present by deny_unknown_fields against CompetitiveReport"
    )]
    campaign: String,
    #[expect(
        dead_code,
        reason = "validated as present by deny_unknown_fields against CompetitiveReport"
    )]
    execution_class: String,
    #[expect(
        dead_code,
        reason = "validated as present by deny_unknown_fields against CompetitiveReport"
    )]
    publishable: bool,
    #[expect(
        dead_code,
        reason = "validated as present by deny_unknown_fields against CompetitiveReport"
    )]
    host: serde_json::Value,
    #[expect(
        dead_code,
        reason = "validated as present by deny_unknown_fields against CompetitiveReport"
    )]
    axes: serde_json::Value,
    #[expect(
        dead_code,
        reason = "validated as present by deny_unknown_fields against CompetitiveReport"
    )]
    rate_card: serde_json::Value,
    #[expect(
        dead_code,
        reason = "validated as present by deny_unknown_fields against CompetitiveReport"
    )]
    views: serde_json::Value,
    #[expect(
        dead_code,
        reason = "validated as present by deny_unknown_fields against CompetitiveReport"
    )]
    standings: serde_json::Value,
    // Targets reads the measured summary independently of campaign evidence.
    #[serde(rename = "claims_manifest")]
    _claims_manifest: Option<serde::de::IgnoredAny>,
    #[serde(default, rename = "unsupported_rivals")]
    _unsupported_rivals: Vec<serde::de::IgnoredAny>,
    #[serde(rename = "defaults_settlement")]
    _defaults_settlement: Option<serde::de::IgnoredAny>,
    #[serde(rename = "site_ledger")]
    _site_ledger: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "optional field on CompetitiveReport accepted by deny_unknown_fields"
    )]
    marginal_callgrind: Vec<serde_json::Value>,
    targets_summary: UnifiedTargetsSummary,
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "optional field on CompetitiveReport accepted by deny_unknown_fields"
    )]
    collie_scenario: Option<serde_json::Value>,
    #[expect(
        dead_code,
        reason = "validated as present by deny_unknown_fields against CompetitiveReport"
    )]
    total_trial_records: usize,
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "optional #4693 warmup field on CompetitiveReport accepted by deny_unknown_fields"
    )]
    warmup_iterations_configured: u32,
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "optional #4693 warmup field on CompetitiveReport accepted by deny_unknown_fields"
    )]
    warmup_iterations_discarded: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnifiedTargetsSummary {
    cell: UnifiedTargetsCell,
    foxhound_pages_per_sec: TaggedMetric<f64>,
    spider_pages_per_sec: TaggedMetric<f64>,
    spider_peak_memory_bytes: TaggedMetric<u64>,
    #[expect(
        dead_code,
        reason = "deserialized to enforce deny_unknown_fields against goodfetch-bench TargetsSummary"
    )]
    foxhound_peak_memory_bytes: TaggedMetric<u64>,
    spider_size_points: Vec<UnifiedSizePoint>,
}

impl UnifiedBenchReport {
    fn into_spider_report(self) -> Result<Option<SpiderReport>> {
        if self.schema_version != UNIFIED_BENCH_REPORT_SCHEMA_VERSION {
            bail!(
                "unsupported compare report schema_version `{}` (expected `{UNIFIED_BENCH_REPORT_SCHEMA_VERSION}`)",
                self.schema_version
            );
        }
        if self.commit.trim().is_empty() {
            bail!("compare report commit must not be empty");
        }
        let Some(foxhound_pps) = self.targets_summary.foxhound_pages_per_sec.copied_value() else {
            return Ok(None);
        };
        let Some(spider_pps) = self.targets_summary.spider_pages_per_sec.copied_value() else {
            return Ok(None);
        };
        let mut points = Vec::new();
        for point in self.targets_summary.spider_size_points {
            if point.site_pages == 0 || point.concurrency == 0 {
                bail!(
                    "spider_size_points entry must declare positive site_pages ({}) and concurrency ({})",
                    point.site_pages,
                    point.concurrency
                );
            }
            let mut tools = BTreeMap::new();
            let figures = match point.spider_peak_memory_bytes.copied_value() {
                Some(peak_bytes) => SizeFigures::Measured { peak_bytes },
                None => SizeFigures::NotMeasured {},
            };
            tools.insert("spider".to_owned(), figures);
            points.push(SizePoint {
                site_pages: point.site_pages,
                concurrency: point.concurrency,
                tools,
            });
        }
        if points.is_empty()
            && let Some(peak_bytes) = self.targets_summary.spider_peak_memory_bytes.copied_value()
            && self.targets_summary.cell.site_pages > 0
            && self.targets_summary.cell.concurrency > 0
        {
            let mut tools = BTreeMap::new();
            tools.insert("spider".to_owned(), SizeFigures::Measured { peak_bytes });
            points.push(SizePoint {
                site_pages: self.targets_summary.cell.site_pages,
                concurrency: self.targets_summary.cell.concurrency,
                tools,
            });
        }
        let sizes = if points.is_empty() {
            Sizes::NotRun {}
        } else {
            Sizes::Measured { points }
        };
        Ok(Some(SpiderReport {
            commit: self.commit,
            tools: SpiderTools {
                foxhound: CrawlFigures {
                    pages_per_second: foxhound_pps,
                },
                spider: CrawlFigures {
                    pages_per_second: spider_pps,
                },
            },
            sizes,
        }))
    }
}

/// The parts of a `goodfetch-bench compare` report the targets read.
pub(crate) struct SpiderReport {
    pub(crate) commit: String,
    pub(crate) tools: SpiderTools,
    pub(crate) sizes: Sizes,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteUp {
    #[serde(rename = "write-up")]
    write_up: String,
}

/// Everything measured, each part absent when not measured yet.
pub(crate) struct Measured {
    pub(crate) startup: BTreeMap<Product, Startup>,
    pub(crate) peaks: Vec<Peak>,
    pub(crate) spider: Option<SpiderReport>,
    /// The write-ups, by target name and Product.
    write_ups: BTreeMap<(String, Product), String>,
}

/// The write-ups file's shape: `[<target>.<product>]` tables, each holding
/// one `write-up`.
type WriteUps = BTreeMap<String, BTreeMap<String, WriteUp>>;

/// The write-ups in `text`, each key checked as the ceilings file's are:
/// the outer one among `targets`, the names of the targets, the inner one
/// a Product's mark. A name the file does not take is refused, never a
/// write-up dropped unseen.
fn write_ups(text: &str, targets: &[&str]) -> Result<BTreeMap<(String, Product), String>> {
    let file: WriteUps = toml::from_str(text)?;
    let mut write_ups = BTreeMap::new();
    for (target, products) in file {
        if !targets.contains(&target.as_str()) {
            bail!(
                "`{target}` is no name this file takes: it takes {}",
                targets.join(", ")
            );
        }
        for (product, write_up) in products {
            let product: Product = parse_name(&product)?;
            write_ups.insert((target.clone(), product), write_up.write_up);
        }
    }
    Ok(write_ups)
}

impl Measured {
    /// The peaks of `scenario` on `product`, in bytes.
    pub(crate) fn peaks(&self, scenario: Scenario, product: Product) -> Vec<u64> {
        self.peaks
            .iter()
            .filter(|peak| peak.product == product && peak.scenario == scenario)
            .map(|peak| peak.bytes)
            .collect()
    }

    /// The executable's own file-backed pages of each peak of `scenario` on
    /// `product` that has them, in bytes.
    pub(crate) fn executable_bytes(&self, scenario: Scenario, product: Product) -> Vec<u64> {
        self.peaks
            .iter()
            .filter(|peak| peak.product == product && peak.scenario == scenario)
            .filter_map(|peak| peak.executable_bytes)
            .collect()
    }

    /// Peak working-set bytes recorded for `scenario` on `product`, when
    /// emitted by the `cgroup v2` / process-tree RSS probe (#4727).
    pub(crate) fn working_set_bytes(&self, scenario: Scenario, product: Product) -> Vec<u64> {
        self.peaks
            .iter()
            .filter(|peak| peak.product == product && peak.scenario == scenario)
            .filter_map(|peak| peak.working_set_bytes)
            .collect()
    }

    /// Metric labels recorded for `scenario` on `product` (e.g. `sum_pss`).
    pub(crate) fn metrics(&self, scenario: Scenario, product: Product) -> Vec<&str> {
        self.peaks
            .iter()
            .filter(|peak| peak.product == product && peak.scenario == scenario)
            .filter_map(|peak| peak.metric.as_deref())
            .collect()
    }

    /// Fallback disclosures (`(metric, reason)`) recorded for `scenario` on `product`.
    pub(crate) fn fallback_disclosures(
        &self,
        scenario: Scenario,
        product: Product,
    ) -> Vec<(&str, Option<&str>)> {
        self.peaks
            .iter()
            .filter(|peak| peak.product == product && peak.scenario == scenario)
            .filter_map(|peak| {
                peak.fallback_metric
                    .as_deref()
                    .map(|metric| (metric, peak.fallback_reason.as_deref()))
            })
            .collect()
    }

    /// Total disclosed invalid samples across peaks of `scenario` on `product`.
    pub(crate) fn invalid_samples(&self, scenario: Scenario, product: Product) -> u64 {
        self.peaks
            .iter()
            .filter(|peak| peak.product == product && peak.scenario == scenario)
            .filter_map(|peak| peak.invalid_samples)
            .fold(0u64, u64::saturating_add)
    }

    /// Spider's median peak at `pages` pages and [`CONCURRENCY`] in flight
    /// in the latest `just compare` report, with its commit, if measured.
    pub(crate) fn spider_peak(&self, pages: u64) -> Option<(u64, &str)> {
        let report = self.spider.as_ref()?;
        let Sizes::Measured { points } = &report.sizes else {
            return None;
        };
        let point = points
            .iter()
            .find(|point| point.site_pages == pages && point.concurrency == CONCURRENCY)?;
        match point.tools.get("spider")? {
            SizeFigures::Measured { peak_bytes } => Some((*peak_bytes, report.commit.as_str())),
            SizeFigures::NotMeasured {} => None,
        }
    }

    /// The optimization pass's write-up of `target` on `product`.
    pub(crate) fn write_up(&self, target: &str, product: Product) -> Option<&str> {
        self.write_ups
            .get(&(target.to_owned(), product))
            .map(String::as_str)
    }
}

/// Reads what was measured; a file that does not exist is left out. The
/// write-ups file at `gaps` takes the target names `targets`.
pub(crate) fn read(
    folder: &Path,
    spider: &Path,
    gaps: &Path,
    targets: &[&str],
) -> Result<Measured> {
    let mut startup = BTreeMap::new();
    for product in [Product::Collie, Product::Foxhound] {
        let path = folder.join(startup_file(product));
        if let Some(export) = json::<HyperfineExport>(&path)? {
            let timed = export
                .results
                .into_iter()
                .next()
                .with_context(|| format!("{} holds no timed command", path.display()))?;
            startup.insert(product, timed.startup());
        }
    }
    let peaks_path = folder.join(PEAKS);
    let peaks = if peaks_path.exists() {
        peaks::read(&peaks_path)?
    } else {
        Vec::new()
    };
    let write_ups = match text(gaps)? {
        Some(text) => {
            write_ups(&text, targets).with_context(|| format!("parsing {}", gaps.display()))?
        }
        None => BTreeMap::new(),
    };
    let spider = json::<UnifiedBenchReport>(spider)?
        .map(UnifiedBenchReport::into_spider_report)
        .transpose()?
        .flatten();
    Ok(Measured {
        startup,
        peaks,
        spider,
        write_ups,
    })
}

fn text(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    text(path)?
        .map(|text| {
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn valid_unified_report(
        site_pages: u64,
        concurrency: u32,
        spider_size_points: &serde_json::Value,
    ) -> serde_json::Value {
        json!({
            "schema_version": "goodfetch-bench.layer3.report.v1",
            "commit": "0123456789abcdef0123456789abcdef01234567",
            "campaign": "baseline-0-none",
            "execution_class": "strict-exclusive",
            "publishable": true,
            "host": {},
            "axes": [["peak", "matched"]],
            "rate_card": {},
            "views": [],
            "standings": [],
            "targets_summary": {
                "cell": {
                    "family": "raw",
                    "compile_axis": "peak",
                    "guarantee_axis": "matched",
                    "network_profile": "none",
                    "site_pages": site_pages,
                    "concurrency": concurrency,
                },
                "foxhound_pages_per_sec": { "status": "measured", "data": 120.5 },
                "spider_pages_per_sec": { "status": "measured", "data": 95.0 },
                "spider_peak_memory_bytes": { "status": "measured", "data": 26_214_400 },
                "foxhound_peak_memory_bytes": { "status": "measured", "data": 20_971_520 },
                "spider_size_points": spider_size_points,
            },
            "total_trial_records": 10,
        })
    }

    #[test]
    fn reads_targets_from_the_serialized_competitive_report() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("competitive-report.json");
        std::fs::write(
            &report,
            include_bytes!("../../../goodfetch-bench/tests/fixtures/competitive-report.json"),
        )
        .unwrap();

        let measured = read(dir.path(), &report, &dir.path().join("gaps.toml"), &[])
            .expect("the report written by goodfetch-bench must parse");

        let spider = measured.spider.expect("expected Spider measurements");
        let Sizes::Measured { points } = spider.sizes else {
            panic!("expected measured Spider sizes");
        };
        let [point] = points.as_slice() else {
            panic!("expected one Spider measurement");
        };
        assert_eq!((point.site_pages, point.concurrency), (10, 4));
        assert!(matches!(
            point.tools.get("spider"),
            Some(SizeFigures::Measured {
                peak_bytes: 26_214_400
            })
        ));
    }

    #[test]
    fn into_spider_report_propagates_non_default_site_pages_and_concurrency_without_fallbacks() {
        let payload = valid_unified_report(
            10,
            4,
            &json!([
                {
                    "site_pages": 10,
                    "concurrency": 4,
                    "spider_peak_memory_bytes": { "status": "measured", "data": 26_214_400 },
                }
            ]),
        );
        let parsed: UnifiedBenchReport =
            serde_json::from_value(payload).expect("valid report parses");
        let report = parsed
            .into_spider_report()
            .expect("valid report validates")
            .expect("spider report present");
        let Sizes::Measured { points } = report.sizes else {
            panic!("expected Sizes::Measured");
        };
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].site_pages, 10);
        assert_eq!(points[0].concurrency, 4);
        assert!(matches!(
            points[0].tools.get("spider"),
            Some(SizeFigures::Measured {
                peak_bytes: 26_214_400
            })
        ));

        // When spider_size_points is empty, uses cell's real site_pages/concurrency (never 1_000/16).
        let fallback_payload = valid_unified_report(10, 4, &json!([]));
        let parsed_fallback: UnifiedBenchReport =
            serde_json::from_value(fallback_payload).expect("valid report parses");
        let fallback_report = parsed_fallback
            .into_spider_report()
            .expect("valid report validates")
            .expect("spider report present");
        let Sizes::Measured { points } = fallback_report.sizes else {
            panic!("expected Sizes::Measured from cell");
        };
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].site_pages, 10);
        assert_eq!(points[0].concurrency, 4);
    }

    #[test]
    fn unified_bench_report_rejects_unknown_and_missing_required_fields() {
        // Unknown top-level field must fail closed.
        let mut unknown_top = valid_unified_report(10, 4, &json!([]));
        unknown_top["unexpected_top"] = json!(true);
        assert!(
            serde_json::from_value::<UnifiedBenchReport>(unknown_top).is_err(),
            "unknown top-level field must be rejected"
        );

        // Unknown field inside targets_summary must fail closed.
        let mut unknown_summary = valid_unified_report(10, 4, &json!([]));
        unknown_summary["targets_summary"]["extra_field"] = json!(123);
        assert!(
            serde_json::from_value::<UnifiedBenchReport>(unknown_summary).is_err(),
            "unknown targets_summary field must be rejected"
        );

        // Unknown field inside cell must fail closed.
        let mut unknown_cell = valid_unified_report(10, 4, &json!([]));
        unknown_cell["targets_summary"]["cell"]["bogus"] = json!("x");
        assert!(
            serde_json::from_value::<UnifiedBenchReport>(unknown_cell).is_err(),
            "unknown cell field must be rejected"
        );

        // Missing required field (`commit`) must fail closed.
        let mut missing_commit = valid_unified_report(10, 4, &json!([]));
        missing_commit.as_object_mut().unwrap().remove("commit");
        assert!(
            serde_json::from_value::<UnifiedBenchReport>(missing_commit).is_err(),
            "missing commit must be rejected"
        );

        // Missing required field inside targets_summary (`cell`) must fail closed.
        let mut missing_cell = valid_unified_report(10, 4, &json!([]));
        missing_cell["targets_summary"]
            .as_object_mut()
            .unwrap()
            .remove("cell");
        assert!(
            serde_json::from_value::<UnifiedBenchReport>(missing_cell).is_err(),
            "missing cell must be rejected"
        );

        // Untagged raw float instead of tagged Metric must fail closed.
        let mut untagged = valid_unified_report(10, 4, &json!([]));
        untagged["targets_summary"]["foxhound_pages_per_sec"] = json!(120.5);
        assert!(
            serde_json::from_value::<UnifiedBenchReport>(untagged).is_err(),
            "untagged scalar must be rejected"
        );

        // Wrong schema_version must fail closed in into_spider_report.
        let mut bad_schema = valid_unified_report(10, 4, &json!([]));
        bad_schema["schema_version"] = json!("goodfetch-bench.layer3.report.v999");
        let parsed_bad: UnifiedBenchReport =
            serde_json::from_value(bad_schema).expect("shape parses");
        assert!(
            parsed_bad.into_spider_report().is_err(),
            "unsupported schema_version must fail closed"
        );
    }

    #[test]
    fn unified_bench_report_accepts_warmup_iteration_fields() {
        let mut with_warmup = valid_unified_report(100, 16, &json!([]));
        with_warmup["warmup_iterations_configured"] = json!(2);
        with_warmup["warmup_iterations_discarded"] = json!(6);

        let parsed: UnifiedBenchReport = serde_json::from_value(with_warmup)
            .expect("CompetitiveReport JSON with #4693 warmup fields must parse");
        let report = parsed
            .into_spider_report()
            .expect("report with warmup fields validates")
            .expect("spider report present");
        assert!(
            (report.tools.foxhound.pages_per_second - 120.5).abs() < f64::EPSILON,
            "expected foxhound throughput 120.5, got {}",
            report.tools.foxhound.pages_per_second
        );
        assert!(
            (report.tools.spider.pages_per_second - 95.0).abs() < f64::EPSILON,
            "expected spider throughput 95.0, got {}",
            report.tools.spider.pages_per_second
        );

        // Wrong field types for warmup fields must still fail closed.
        let mut bad_warmup = valid_unified_report(100, 16, &json!([]));
        bad_warmup["warmup_iterations_configured"] = json!("two");
        assert!(
            serde_json::from_value::<UnifiedBenchReport>(bad_warmup).is_err(),
            "non-numeric warmup_iterations_configured must be rejected"
        );

        // Omitting optional warmup fields remains accepted via serde(default).
        let without_warmup = valid_unified_report(100, 16, &json!([]));
        let parsed_default: UnifiedBenchReport = serde_json::from_value(without_warmup)
            .expect("legacy report without warmup fields still parses");
        assert!(
            parsed_default
                .into_spider_report()
                .expect("default report validates")
                .is_some()
        );
    }

    #[test]
    fn measured_reads_additive_sum_pss_working_set_and_disclosure_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let peaks_jsonl = format!(
            "{}\n{}\n",
            json!({
                "product": "foxhound",
                "platform": "linux-x64",
                "scenario": "crawl-1000",
                "bytes": 28_311_552,
                "executable_bytes": 4_194_304,
                "metric": "sum_pss",
                "working_set_bytes": 26_214_400,
                "cgroup_peak_bytes": 30_408_704,
                "child_peak_bytes": 12_582_912,
                "descendants_observed": 2,
                "first_exchange_bytes": 8_388_608,
                "first_delivered_result_bytes": 16_777_216,
                "workload_peak_bytes": 28_311_552,
            }),
            json!({
                "product": "collie",
                "platform": "macos-arm64",
                "scenario": "idle-attached-engine",
                "bytes": 10_485_760,
                "metric": "phys_footprint",
                "working_set_bytes": 10_485_760,
                "idle_bytes": 10_485_760,
                "fallback_metric": "phys_footprint",
                "fallback_reason": "macOS lacks Linux cgroup v2 sum_pss",
                "invalid_samples": 1,
                "invalid_sample_reason": "permission_denied_smaps_rollup",
            }),
        );
        std::fs::write(dir.path().join(PEAKS), peaks_jsonl).expect("write peaks");

        let measured = read(
            dir.path(),
            &dir.path().join("absent-spider.json"),
            &dir.path().join("absent-gaps.toml"),
            &[],
        )
        .expect("measured parses additive peaks");

        assert_eq!(
            measured.peaks(Scenario::Crawl1000, Product::Foxhound),
            vec![28_311_552]
        );
        assert_eq!(
            measured.working_set_bytes(Scenario::Crawl1000, Product::Foxhound),
            vec![26_214_400]
        );
        assert_eq!(
            measured.metrics(Scenario::Crawl1000, Product::Foxhound),
            vec!["sum_pss"]
        );
        assert_eq!(
            measured.fallback_disclosures(Scenario::Crawl1000, Product::Foxhound),
            Vec::<(&str, Option<&str>)>::new()
        );
        assert_eq!(
            measured.invalid_samples(Scenario::Crawl1000, Product::Foxhound),
            0
        );

        assert_eq!(
            measured.working_set_bytes(Scenario::IdleAttachedEngine, Product::Collie),
            vec![10_485_760]
        );
        assert_eq!(
            measured.metrics(Scenario::IdleAttachedEngine, Product::Collie),
            vec!["phys_footprint"]
        );
        assert_eq!(
            measured.fallback_disclosures(Scenario::IdleAttachedEngine, Product::Collie),
            vec![(
                "phys_footprint",
                Some("macOS lacks Linux cgroup v2 sum_pss")
            )]
        );
        assert_eq!(
            measured.invalid_samples(Scenario::IdleAttachedEngine, Product::Collie),
            1
        );
    }
}
