//! What `report` reads: hyperfine's export of each Product's startup, the
//! peaks `xtask rss measure` wrote, the latest `just bench compare`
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

use crate::rss::RssMetric;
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

/// Expected `schema_version` of a unified `goodfetch-bench compare` JSON report.
const UNIFIED_BENCH_REPORT_SCHEMA_VERSION: &str = "goodfetch-bench.layer3.report.v1";

/// Project only the measured value. The benchmark validates the diagnostic
/// fields on partial and missing measurements when reading the full report.
#[derive(Debug, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum TaggedMetric<T> {
    Measured {
        data: T,
    },
    Partial {
        #[serde(rename = "data")]
        _data: PartialMeasurement<T>,
    },
    Missing,
    Denied,
    Unsupported,
    NotApplicable,
}

#[derive(Debug, Deserialize)]
struct PartialMeasurement<T> {
    #[serde(rename = "value")]
    _value: T,
}

impl<T> TaggedMetric<T> {
    fn into_measurement(self) -> Option<T> {
        match self {
            Self::Measured { data } => Some(data),
            Self::Partial { .. }
            | Self::Missing
            | Self::Denied
            | Self::Unsupported
            | Self::NotApplicable => None,
        }
    }
}

/// The Layer 3 fields used to evaluate targets. The benchmark owns the
/// complete report schema, including the rest of the campaign evidence.
#[derive(Deserialize)]
struct UnifiedBenchReport {
    schema_version: String,
    commit: String,
    execution_class: String,
    publishable: bool,
    targets_summary: UnifiedTargetsSummary,
}

#[derive(Deserialize)]
struct UnifiedTargetsSummary {
    cell: UnifiedTargetsCell,
    steady_pages_per_sec: TaggedMetric<ComparisonTarget>,
    first_request_ms: TaggedMetric<ComparisonTarget>,
    spider_median_peak_sum_pss_bytes: TaggedMetric<u64>,
    spider_size_points: Vec<UnifiedSizePoint>,
}

#[derive(Deserialize)]
struct UnifiedTargetsCell {
    family: String,
    compile_axis: String,
    guarantee_axis: String,
    lifecycle: String,
    network_profile: String,
    spider_allocator: String,
    site_pages: u64,
    concurrency: u32,
}

#[derive(Deserialize)]
struct UnifiedSizePoint {
    site_pages: u64,
    concurrency: u32,
    spider_median_peak_sum_pss_bytes: TaggedMetric<u64>,
}

impl UnifiedBenchReport {
    fn into_comparison(self) -> Result<Option<ComparisonReport>> {
        if self.schema_version != UNIFIED_BENCH_REPORT_SCHEMA_VERSION {
            bail!(
                "unsupported compare report schema_version `{}` (expected `{UNIFIED_BENCH_REPORT_SCHEMA_VERSION}`)",
                self.schema_version
            );
        }
        if self.commit.trim().is_empty() {
            bail!("compare report commit must not be empty");
        }
        let UnifiedTargetsSummary {
            cell,
            steady_pages_per_sec,
            first_request_ms,
            spider_median_peak_sum_pss_bytes,
            spider_size_points,
        } = self.targets_summary;
        let peaks = spider_peaks(&cell, spider_median_peak_sum_pss_bytes, spider_size_points)?;
        if !self.publishable
            || self.execution_class != "strict-exclusive"
            || cell.family != "raw"
            || cell.compile_axis != "peak"
            || cell.guarantee_axis != "matched"
            || cell.lifecycle != "cold"
            || cell.network_profile != "none"
            || cell.site_pages == 0
            || cell.concurrency == 0
        {
            return Ok(None);
        }
        let allocators = raw_allocators()?;
        let spider_selected = allocators.get("spider") == Some(&cell.spider_allocator);
        let timing = |metric: TaggedMetric<ComparisonTarget>| {
            metric.into_measurement().filter(|target| {
                cell.site_pages == 1_000
                    && cell.concurrency == CONCURRENCY
                    && target.eligible(&allocators)
                    && (target.rival != "spider" || spider_selected)
            })
        };
        let steady_pages_per_sec = timing(steady_pages_per_sec);
        let first_request_ms = timing(first_request_ms);
        let spider_peaks = if spider_selected {
            peaks
        } else {
            BTreeMap::new()
        };
        if steady_pages_per_sec.is_none() && first_request_ms.is_none() && spider_peaks.is_empty() {
            return Ok(None);
        }
        Ok(Some(ComparisonReport {
            commit: self.commit,
            steady_pages_per_sec,
            first_request_ms,
            spider_peaks,
        }))
    }
}

/// A separate series can supply other sizes. When a point also describes
/// the summary's own job, both sources must agree on the measured peak.
fn spider_peaks(
    cell: &UnifiedTargetsCell,
    cell_peak: TaggedMetric<u64>,
    points: Vec<UnifiedSizePoint>,
) -> Result<BTreeMap<u64, u64>> {
    let eligible = |pages, workers| workers == CONCURRENCY && matches!(pages, 100 | 1_000 | 10_000);
    let mut peaks = BTreeMap::new();
    for point in points {
        if point.site_pages == 0 || point.concurrency == 0 {
            bail!("spider_size_points entries require positive site_pages and concurrency");
        }
        if !eligible(point.site_pages, point.concurrency) {
            continue;
        }
        let peak = point
            .spider_median_peak_sum_pss_bytes
            .into_measurement()
            .filter(|peak| *peak > 0);
        if peaks.insert(point.site_pages, peak).is_some() {
            bail!(
                "duplicate Spider size point for {} pages at {CONCURRENCY} in flight",
                point.site_pages
            );
        }
    }
    if eligible(cell.site_pages, cell.concurrency)
        && let Some(peak) = cell_peak.into_measurement().filter(|peak| *peak > 0)
    {
        let reported = peaks.entry(cell.site_pages).or_insert(Some(peak));
        if *reported != Some(peak) {
            bail!("Spider size point disagrees with the median peak in the summary cell");
        }
    }
    Ok(peaks
        .into_iter()
        .filter_map(|(size, peak)| peak.map(|bytes| (size, bytes)))
        .collect())
}

/// Only direct HTTP crawlers can supply the C=16 raw comparison. Read the
/// preselected allocator from their committed manifests, never from a local
/// override directory or from whichever allocator recorded the best time.
fn raw_allocators() -> Result<BTreeMap<String, String>> {
    #[derive(Deserialize)]
    struct Manifest {
        name: String,
        profiles: Profiles,
        primary_allocator_by_workload: Option<Raw>,
    }
    #[derive(Deserialize)]
    struct Profiles {
        peak_matched: Profile,
    }
    #[derive(Deserialize)]
    struct Profile {
        allocator: String,
    }
    #[derive(Deserialize)]
    struct Raw {
        raw: String,
    }
    let manifests = [
        include_str!("../../../goodfetch-bench/competitors/colly/competitor.toml"),
        include_str!("../../../goodfetch-bench/competitors/crawl4ai/competitor.toml"),
        include_str!("../../../goodfetch-bench/competitors/crawlee-js/competitor.toml"),
        include_str!("../../../goodfetch-bench/competitors/crawlee-py/competitor.toml"),
        include_str!("../../../goodfetch-bench/competitors/scrapling/competitor.toml"),
        include_str!("../../../goodfetch-bench/competitors/scrapy/competitor.toml"),
        include_str!("../../../goodfetch-bench/competitors/spider/competitor.toml"),
    ];
    let mut allocators = BTreeMap::new();
    for manifest in manifests {
        let tool: Manifest = toml::from_str(manifest)?;
        let primary = tool
            .primary_allocator_by_workload
            .map_or(tool.profiles.peak_matched.allocator, |raw| raw.raw);
        allocators.insert(tool.name, primary);
    }
    Ok(allocators)
}

#[derive(Debug, Deserialize)]
pub(crate) struct ComparisonTarget {
    pub(crate) foxhound: f64,
    pub(crate) rival: String,
    pub(crate) rival_allocator: String,
    pub(crate) rival_value: f64,
}

impl ComparisonTarget {
    fn eligible(&self, allocators: &BTreeMap<String, String>) -> bool {
        allocators.get(&self.rival) == Some(&self.rival_allocator)
            && [self.foxhound, self.rival_value]
                .into_iter()
                .all(|value| value.is_finite() && value > 0.0)
    }
}

/// Timing and memory targets can be available independently.
pub(crate) struct ComparisonReport {
    pub(crate) commit: String,
    pub(crate) steady_pages_per_sec: Option<ComparisonTarget>,
    pub(crate) first_request_ms: Option<ComparisonTarget>,
    spider_peaks: BTreeMap<u64, u64>,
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
    pub(crate) comparison: Option<ComparisonReport>,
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
    /// The peaks eligible for the target median of `scenario` on `product`.
    pub(crate) fn peaks(&self, scenario: Scenario, product: Product) -> Vec<u64> {
        peaks::primary(&self.peaks)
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

    /// Only a single metric can supply a target median. Keep unlabelled
    /// readings distinct from every known metric.
    pub(crate) fn metrics(&self, scenario: Scenario, product: Product) -> Vec<Option<RssMetric>> {
        let mut metrics: Vec<_> = peaks::primary(&self.peaks)
            .filter(|peak| peak.product == product && peak.scenario == scenario)
            .map(|peak| peak.metric)
            .collect();
        metrics.dedup();
        metrics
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
                    .map(|metric| (metric.as_str(), peak.fallback_reason.as_deref()))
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

    /// Only compare the same whole-tree PSS statistic. A fallback cgroup
    /// high-water mark cannot supply the other half of a PSS comparison.
    pub(crate) fn spider_peak(&self, scenario: Scenario) -> Option<(u64, &str)> {
        let report = self.comparison.as_ref()?;
        let pages = scenario.crawl()?.pages;
        if self.metrics(scenario, Product::Foxhound) != [Some(RssMetric::SumPss)] {
            return None;
        }
        Some((*report.spider_peaks.get(&pages)?, report.commit.as_str()))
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
    let comparison = json::<UnifiedBenchReport>(spider)?
        .map(UnifiedBenchReport::into_comparison)
        .transpose()?
        .flatten();
    Ok(Measured {
        startup,
        peaks,
        comparison,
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
    use serde_json::{Value, json};

    use super::*;

    const COMPETITIVE_REPORT: &str =
        include_str!("../../../test-support/fixtures/competitive-report.json");

    fn target_inputs(site_pages: u64, concurrency: u32, spider_size_points: &Value) -> Value {
        json!({
            "schema_version": "goodfetch-bench.layer3.report.v1",
            "commit": "0123456789abcdef0123456789abcdef01234567",
            "execution_class": "strict-exclusive",
            "publishable": true,
            "targets_summary": {
                "cell": {
                    "family": "raw",
                    "compile_axis": "peak",
                    "guarantee_axis": "matched",
                    "lifecycle": "cold",
                    "network_profile": "none",
                    "spider_allocator": "jemalloc",
                    "site_pages": site_pages,
                    "concurrency": concurrency,
                },
                "steady_pages_per_sec": {"status": "measured", "data": throughput_pair()},
                "first_request_ms": {"status":"missing", "data":{"reason":"no_samples_collected"}},
                "spider_median_peak_sum_pss_bytes": { "status": "measured", "data": 26_214_400 },
                "spider_size_points": spider_size_points,
            },
        })
    }

    fn throughput_pair() -> Value {
        json!({"foxhound":120.0,"rival":"spider","rival_allocator":"jemalloc","rival_value":100.0})
    }

    fn read_targets(payload: &str) -> Result<Option<ComparisonReport>> {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("competitive-report.json");
        std::fs::write(&report, payload).unwrap();
        Ok(read(dir.path(), &report, &dir.path().join("gaps.toml"), &[])?.comparison)
    }

    fn assert_target_figures(payload: &str) {
        let comparison = read_targets(payload)
            .unwrap()
            .expect("expected measurements");
        assert_eq!(
            comparison.commit,
            "0123456789abcdef0123456789abcdef01234567"
        );
        let pair = comparison
            .steady_pages_per_sec
            .expect("expected throughput");
        assert!((pair.foxhound - 120.0).abs() < f64::EPSILON);
        assert!((pair.rival_value - 100.0).abs() < f64::EPSILON);
        assert_eq!(pair.rival, "spider");
        assert!(comparison.first_request_ms.is_none());
        assert_eq!(
            comparison.spider_peaks,
            BTreeMap::from([(1_000, 26_214_400)])
        );
    }

    #[test]
    fn reads_targets_from_the_serialized_competitive_report() {
        // This valid report measures a warm, ten-page job at C=4 and has
        // aggregate throughput. It cannot certify any of the cold targets.
        assert!(read_targets(COMPETITIVE_REPORT).unwrap().is_none());
    }

    #[rstest::rstest]
    #[case::unpublishable("/publishable", json!(false))]
    #[case::development("/execution_class", json!("dev-isolated"))]
    #[case::family("/targets_summary/cell/family", json!("polite"))]
    #[case::base("/targets_summary/cell/compile_axis", json!("base"))]
    #[case::default("/targets_summary/cell/guarantee_axis", json!("default"))]
    #[case::missing_lifecycle("/targets_summary/cell/lifecycle", json!(""))]
    #[case::missing_allocator("/targets_summary/cell/spider_allocator", json!(""))]
    #[case::no_pages("/targets_summary/cell/site_pages", json!(0))]
    #[case::no_workers("/targets_summary/cell/concurrency", json!(0))]
    #[case::zero_rate("/targets_summary/steady_pages_per_sec/data/foxhound", json!(0.0))]
    #[case::negative_rate("/targets_summary/steady_pages_per_sec/data/rival_value", json!(-1.0))]
    #[case::wrong_build("/targets_summary/steady_pages_per_sec/data/rival_allocator", json!("mimalloc"))]
    #[case::self_pair("/targets_summary/steady_pages_per_sec/data/rival", json!("foxhound"))]
    #[case::service("/targets_summary/steady_pages_per_sec/data/rival", json!("firecrawl"))]
    fn exploratory_or_unsupported_measurements_cannot_set_targets(
        #[case] field: &str,
        #[case] value: Value,
    ) {
        let mut payload = target_inputs(1_000, 16, &json!([]));
        payload["targets_summary"]["spider_median_peak_sum_pss_bytes"] =
            json!({"status":"unsupported"});
        *payload.pointer_mut(field).unwrap() = value;
        assert!(read_targets(&payload.to_string()).unwrap().is_none());
    }

    #[test]
    fn target_reader_accepts_exactly_the_planned_primary_http_builds() {
        let expected: BTreeMap<String, String> = toml::from_str(include_str!(
            "../../../goodfetch-bench/tests/fixtures/raw-target-peers.toml"
        ))
        .unwrap();
        let registry = Path::new(env!("CARGO_MANIFEST_DIR")).join("../goodfetch-bench/competitors");
        let mut accepted = BTreeMap::new();
        for entry in std::fs::read_dir(registry).unwrap() {
            let path = entry.unwrap().path().join("competitor.toml");
            if !path.is_file() {
                continue;
            }
            let manifest: toml::Value =
                toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            let rival = manifest["name"].as_str().unwrap();
            let Some(profile) = manifest["profiles"].get("peak_matched") else {
                continue;
            };
            let allocator = manifest
                .get("primary_allocator_by_workload")
                .and_then(|by_work| by_work.get("raw"))
                .unwrap_or(&profile["allocator"]);
            let mut payload = target_inputs(1_000, 16, &json!([]));
            let summary = &mut payload["targets_summary"];
            summary["spider_median_peak_sum_pss_bytes"] = json!({"status":"unsupported"});
            summary["steady_pages_per_sec"]["data"]["rival"] = json!(rival);
            summary["steady_pages_per_sec"]["data"]["rival_allocator"] = json!(allocator);
            if let Some(pair) = read_targets(&payload.to_string())
                .unwrap()
                .and_then(|report| report.steady_pages_per_sec)
            {
                accepted.insert(pair.rival, pair.rival_allocator);
            }
        }
        assert_eq!(accepted, expected);
    }

    #[test]
    fn campaign_evidence_does_not_change_the_target_figures() {
        let mut payload = target_inputs(1_000, 16, &json!([]));
        payload["campaign_evidence"] = json!({"trial": 42});

        assert_target_figures(&payload.to_string());
    }

    #[rstest::rstest]
    #[case::colly("colly", "go-runtime")]
    #[case::crawl4ai("crawl4ai", "system")]
    #[case::crawlee_js("crawlee-js", "v8")]
    #[case::crawlee_py("crawlee-py", "system")]
    #[case::scrapling("scrapling", "system")]
    #[case::scrapy("scrapy", "system")]
    fn a_first_request_can_be_measured_without_spider_or_steady_timing(
        #[case] rival: &str,
        #[case] allocator: &str,
    ) {
        let mut payload = target_inputs(1_000, 16, &json!([]));
        let summary = &mut payload["targets_summary"];
        summary["cell"]["spider_allocator"] = json!("");
        summary["steady_pages_per_sec"] = json!({"status":"unsupported"});
        summary["spider_median_peak_sum_pss_bytes"] = json!({"status":"unsupported"});
        summary["first_request_ms"] = json!({
            "status":"measured",
            "data":{"foxhound":11.0, "rival":rival, "rival_allocator":allocator, "rival_value":13.0},
        });

        let comparison = read_targets(&payload.to_string()).unwrap().unwrap();

        assert!(comparison.steady_pages_per_sec.is_none());
        assert_eq!(comparison.first_request_ms.unwrap().rival, rival);
    }

    #[rstest::rstest]
    #[case::measured(json!({"status": "measured", "data": throughput_pair(), "evidence": "trial"}), true)]
    #[case::partial(json!({"status": "partial", "data": {"value": throughput_pair(), "reason": "coverage", "extra": 1}}), false)]
    #[case::only_value(json!({"status": "partial", "data": {"value": throughput_pair()}}), false)]
    fn throughput_uses_the_measurement_independently_of_diagnostics(
        #[case] metric: Value,
        #[case] complete: bool,
    ) {
        let mut payload = target_inputs(1_000, 16, &json!([]));
        payload["targets_summary"]["steady_pages_per_sec"] = metric;
        let comparison = read_targets(&payload.to_string()).unwrap().unwrap();
        assert_eq!(comparison.steady_pages_per_sec.is_some(), complete);
        assert_eq!(comparison.spider_peaks.get(&1_000), Some(&26_214_400));
    }

    #[rstest::rstest]
    #[case::missing(json!({"status": "missing", "data": {"reason": "source_unavailable", "extra": 1}}))]
    #[case::denied(json!({"status": "denied"}))]
    #[case::unsupported(json!({"status": "unsupported"}))]
    #[case::not_applicable(json!({"status": "not_applicable"}))]
    fn unavailable_throughput_does_not_report_a_zero_rate(#[case] metric: Value) {
        let mut payload = target_inputs(1_000, 16, &json!([]));
        payload["targets_summary"]["steady_pages_per_sec"] = metric;
        let comparison = read_targets(&payload.to_string()).unwrap().unwrap();
        assert!(comparison.steady_pages_per_sec.is_none());
    }

    #[test]
    fn into_spider_report_propagates_non_default_site_pages_and_concurrency_without_fallbacks() {
        let payload = target_inputs(
            20,
            8,
            &json!([{
                "site_pages": 10_000,
                "concurrency": 16,
                "spider_median_peak_sum_pss_bytes": { "status": "measured", "data": 36_700_160 },
            },{
                "site_pages": 1_000,
                "concurrency": 64,
                "spider_median_peak_sum_pss_bytes": { "status": "measured", "data": 42_000_000 },
            }]),
        );
        let comparison = read_targets(&payload.to_string()).unwrap().unwrap();
        assert!(comparison.steady_pages_per_sec.is_none());
        assert_eq!(
            comparison.spider_peaks,
            BTreeMap::from([(10_000, 36_700_160)])
        );
    }

    #[test]
    fn a_summary_without_size_points_uses_the_reported_cell() {
        let payload = target_inputs(1_000, 16, &json!([]));
        assert_target_figures(&payload.to_string());
    }

    #[test]
    fn another_size_does_not_hide_the_measured_summary_cell() {
        let payload = target_inputs(
            1_000,
            16,
            &json!([{
                "site_pages": 100,
                "concurrency": 16,
                "spider_median_peak_sum_pss_bytes": {"status": "measured", "data": 18_874_368},
            }]),
        );

        let comparison = read_targets(&payload.to_string()).unwrap().unwrap();

        assert_eq!(
            comparison.spider_peaks,
            BTreeMap::from([(100, 18_874_368), (1_000, 26_214_400)])
        );
    }

    #[test]
    fn conflicting_peaks_at_the_same_size_cannot_choose_a_more_favourable_bar() {
        let payload = target_inputs(
            1_000,
            16,
            &json!([{
                "site_pages": 1_000,
                "concurrency": 16,
                "spider_median_peak_sum_pss_bytes": {"status": "measured", "data": 32_505_856},
            }]),
        );

        assert!(read_targets(&payload.to_string()).is_err());
    }

    #[rstest::rstest]
    #[case::missing_commit(|payload: &mut Value| {
        payload.as_object_mut().unwrap().remove("commit");
    })]
    #[case::blank_commit(|payload: &mut Value| payload["commit"] = json!(" "))]
    #[case::missing_status(|payload: &mut Value| {
        payload.as_object_mut().unwrap().remove("publishable");
    })]
    #[case::wrong_schema(|payload: &mut Value| {
        payload["schema_version"] = json!("goodfetch-bench.layer3.report.v999");
    })]
    #[case::missing_cell(|payload: &mut Value| {
        payload["targets_summary"].as_object_mut().unwrap().remove("cell");
    })]
    #[case::missing_network(|payload: &mut Value| {
        payload["targets_summary"]["cell"].as_object_mut().unwrap().remove("network_profile");
    })]
    #[case::untagged(|payload: &mut Value| {
        payload["targets_summary"]["steady_pages_per_sec"] = json!(120.5);
    })]
    #[case::missing_partial_value(|payload: &mut Value| {
        payload["targets_summary"]["steady_pages_per_sec"] = json!({"status":"partial","data":{"reason":"offline"}});
    })]
    #[case::unknown_status(|payload: &mut Value| {
        payload["targets_summary"]["steady_pages_per_sec"] = json!({"status":"unknown"});
    })]
    #[case::duplicate_size(|payload: &mut Value| {
        payload["targets_summary"]["spider_size_points"] = json!([
            {"site_pages":1_000,"concurrency":16,"spider_median_peak_sum_pss_bytes":{"status":"measured","data":10}},
            {"site_pages":1_000,"concurrency":16,"spider_median_peak_sum_pss_bytes":{"status":"measured","data":100}}
        ]);
    })]
    #[case::zero_pages(|payload: &mut Value| {
        payload["targets_summary"]["spider_size_points"][0]["site_pages"] = json!(0);
    })]
    #[case::zero_concurrency(|payload: &mut Value| {
        payload["targets_summary"]["spider_size_points"][0]["concurrency"] = json!(0);
    })]
    fn unified_bench_report_rejects_missing_or_invalid_target_inputs(
        #[case] change: fn(&mut Value),
    ) {
        let mut payload: Value = serde_json::from_str(COMPETITIVE_REPORT).unwrap();
        change(&mut payload);

        assert!(read_targets(&payload.to_string()).is_err());
    }

    #[test]
    fn mixed_linux_trials_keep_pss_for_the_target_and_disclose_all_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let peaks = r#"{"product":"foxhound","platform":"linux-arm64","scenario":"crawl-1000","bytes":100663296,"metric":"cgroup_memory_peak","fallback_metric":"cgroup_memory_peak","fallback_reason":"no live sample","invalid_samples":1}
{"product":"foxhound","platform":"linux-arm64","scenario":"crawl-1000","bytes":16777216,"metric":"sum_pss","fallback_metric":"sum_pss","fallback_reason":"no delegated cgroup"}
{"product":"foxhound","platform":"linux-arm64","scenario":"crawl-1000","bytes":12582912,"metric":"sum_pss"}
"#;
        std::fs::write(dir.path().join(PEAKS), peaks).unwrap();

        let measured = read(
            dir.path(),
            &dir.path().join("absent-spider.json"),
            &dir.path().join("absent-gaps.toml"),
            &[],
        )
        .unwrap();

        assert_eq!(
            measured.peaks(Scenario::Crawl1000, Product::Foxhound),
            [16_777_216, 12_582_912]
        );
        assert_eq!(
            measured.metrics(Scenario::Crawl1000, Product::Foxhound),
            [Some(RssMetric::SumPss)]
        );
        assert_eq!(
            measured.fallback_disclosures(Scenario::Crawl1000, Product::Foxhound),
            [
                ("cgroup_memory_peak", Some("no live sample")),
                ("sum_pss", Some("no delegated cgroup")),
            ]
        );
        assert_eq!(
            measured.invalid_samples(Scenario::Crawl1000, Product::Foxhound),
            1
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
            [Some(RssMetric::SumPss)]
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
            [Some(RssMetric::PhysFootprint)]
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
