//! The Performance targets of ADR 0134 and each one's verdict on what was
//! measured: met at or under its target, missed over it with the gap, or
//! not measured yet. Only an amendment of ADR 0134 moves a target.

use goodfetch_protocol::catalog::Product;
use serde::Serialize;

use crate::rss::crawl::CONCURRENCY;
use crate::rss::scenario::Scenario;

use super::measured::{ComparisonTarget, Measured};

const MIB: u64 = 1024 * 1024;

/// Startup to `hello` of each Product's Attached engine, median (ADR 0134).
pub(crate) const STARTUP_TO_HELLO_SECONDS: f64 = 0.010;

/// A Performance target.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target {
    StartupToHello,
    /// The resident-memory targets: each one's value is the check's own
    /// target for its scenario, [`Scenario::target_bytes`], and its figure
    /// the median of that scenario's peaks.
    IdleAttachedEngine,
    IdleDaemon,
    /// The peak of the resident-memory check's crawl of 100, 1,000 or
    /// 10,000 pages, held to the tighter of its scenario's target and the
    /// bar (spec #2165), Spider's peak at that size and 16 in flight in the
    /// latest `just bench compare` report.
    CrawlPeak100,
    CrawlPeak1000,
    CrawlPeak10000,
    /// At least the fastest eligible competitor's steady pages per second.
    CrawlPagesPerSecond,
    /// At most the fastest eligible competitor's delay to the first request.
    CrawlFirstRequest,
}

impl Target {
    /// Each target with the Products it is measured on, in the report's
    /// order.
    pub(crate) const ALL: [(Self, &'static [Product]); 8] = [
        (Self::StartupToHello, &[Product::Collie, Product::Foxhound]),
        (
            Self::IdleAttachedEngine,
            &[Product::Collie, Product::Foxhound],
        ),
        (Self::IdleDaemon, &[Product::Collie, Product::Foxhound]),
        (Self::CrawlPeak100, &[Product::Foxhound]),
        (Self::CrawlPeak1000, &[Product::Foxhound]),
        (Self::CrawlPeak10000, &[Product::Foxhound]),
        (Self::CrawlPagesPerSecond, &[Product::Foxhound]),
        (Self::CrawlFirstRequest, &[Product::Foxhound]),
    ];

    /// Its name in the report and in the write-ups file.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::StartupToHello => "startup-to-hello",
            Self::IdleAttachedEngine => "idle-attached-engine",
            Self::IdleDaemon => "idle-daemon",
            Self::CrawlPeak100 => "crawl-peak-100",
            Self::CrawlPeak1000 => "crawl-peak-1000",
            Self::CrawlPeak10000 => "crawl-peak-10000",
            Self::CrawlPagesPerSecond => "crawl-pages-per-second",
            Self::CrawlFirstRequest => "crawl-first-request",
        }
    }

    /// The resident-memory check's scenario that measures it, if one does.
    fn scenario(self) -> Option<Scenario> {
        match self {
            Self::IdleAttachedEngine => Some(Scenario::IdleAttachedEngine),
            Self::IdleDaemon => Some(Scenario::IdleDaemon),
            Self::CrawlPeak100 => Some(Scenario::Crawl100),
            Self::CrawlPeak1000 => Some(Scenario::Crawl1000),
            Self::CrawlPeak10000 => Some(Scenario::Crawl10000),
            Self::StartupToHello | Self::CrawlPagesPerSecond | Self::CrawlFirstRequest => None,
        }
    }

    /// Its value, as the report states it before a figure is measured.
    fn stated(self) -> String {
        match (self, self.scenario()) {
            (Self::CrawlPeak100 | Self::CrawlPeak1000 | Self::CrawlPeak10000, Some(scenario)) => {
                format!(
                    "the tighter of {} and Spider's",
                    mebibytes(scenario.target_bytes())
                )
            }
            (_, Some(scenario)) => mebibytes(scenario.target_bytes()),
            (Self::StartupToHello, None) => milliseconds(STARTUP_TO_HELLO_SECONDS),
            (Self::CrawlFirstRequest, None) => "at most the shortest eligible startup".to_owned(),
            (_, None) => "at least the fastest eligible steady rate".to_owned(),
        }
    }

    /// What it measures, as the report's table says it.
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::StartupToHello => "Startup to `hello`, Attached engine, median",
            Self::IdleAttachedEngine => "Idle resident memory of an Attached engine after `hello`",
            Self::IdleDaemon => "Idle resident memory of a Daemon with no run",
            Self::CrawlPeak100 => "Peak resident memory of the 100-page HTTP crawl, 16 in flight",
            Self::CrawlPeak1000 => {
                "Peak resident memory of the 1,000-page HTTP crawl, 16 in flight"
            }
            Self::CrawlPeak10000 => {
                "Peak resident memory of the 10,000-page HTTP crawl, 16 in flight"
            }
            Self::CrawlPagesPerSecond => {
                "Steady pages per second on the 1,000-page HTTP crawl, 16 in flight"
            }
            Self::CrawlFirstRequest => {
                "Time to first request on the 1,000-page HTTP crawl, 16 in flight"
            }
        }
    }
}

/// A target's verdict.
#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Verdict {
    Met,
    Missed,
    NotMeasured,
}

/// One target on one Product, as the report shows it.
#[derive(Serialize)]
pub(crate) struct Row {
    pub(crate) target: &'static str,
    #[serde(skip)]
    pub(crate) title: &'static str,
    pub(crate) product: &'static str,
    /// The target's value.
    pub(crate) value: String,
    /// The measured figure, absent when not measured.
    pub(crate) figure: Option<String>,
    /// For a resident-memory target, how much of its figure is the
    /// executable's own file-backed pages: the median of the peaks' samples,
    /// absent where they were not sampled (outside Linux).
    pub(crate) executable_pages: Option<String>,
    /// Resident-memory metric label recorded by the RSS probe (e.g. `sum_pss`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) metric: Option<String>,
    /// Median peak working-set bytes recorded by the RSS probe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) working_set: Option<String>,
    /// Fallback disclosure when the RSS probe used a non-primary metric or path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) fallback_disclosure: Option<String>,
    /// Total invalid samples disclosed by the RSS probe, when non-zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) invalid_samples: Option<u64>,
    pub(crate) verdict: Verdict,
    /// For a miss, how far the figure is from its target.
    pub(crate) gap: Option<String>,
    /// For a miss, the optimization pass's write-up of it, if there is one.
    pub(crate) write_up: Option<String>,
    /// Where the figure comes from, or why it was not measured.
    pub(crate) source: String,
}

/// A figure measured against its target.
enum Figure<'a> {
    Seconds {
        figure: f64,
        target: f64,
    },
    Bytes {
        figure: u64,
        target: u64,
    },
    /// Foxhound's peak against Spider's at the same size.
    PeakAgainstSpider {
        figure: u64,
        spider: u64,
    },
    PagesPerSecond(&'a ComparisonTarget),
    FirstRequest(&'a ComparisonTarget),
}

/// `bytes` in MiB, one decimal.
fn mebibytes(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / MIB as f64)
}

fn milliseconds(seconds: f64) -> String {
    format!("{:.1} ms", seconds * 1000.0)
}

fn pages_per_second(rate: f64) -> String {
    format!("{rate:.1} pages per second")
}

impl Figure<'_> {
    fn value(&self) -> String {
        match *self {
            Self::Seconds { target, .. } => milliseconds(target),
            Self::Bytes { target, .. } => mebibytes(target),
            Self::PeakAgainstSpider { spider, .. } => {
                format!("at most Spider's {}", mebibytes(spider))
            }
            Self::PagesPerSecond(pair) => {
                format!(
                    "at least {}'s {}",
                    pair.rival,
                    pages_per_second(pair.rival_value)
                )
            }
            Self::FirstRequest(pair) => {
                format!("at most {}'s {:.1} ms", pair.rival, pair.rival_value)
            }
        }
    }

    fn figure(&self) -> String {
        match *self {
            Self::Seconds { figure, .. } => milliseconds(figure),
            Self::Bytes { figure, .. } | Self::PeakAgainstSpider { figure, .. } => {
                mebibytes(figure)
            }
            Self::PagesPerSecond(pair) => pages_per_second(pair.foxhound),
            Self::FirstRequest(pair) => format!("{:.1} ms", pair.foxhound),
        }
    }

    /// The gap of a miss; none when the target is met.
    fn gap(&self) -> Option<String> {
        match *self {
            Self::Seconds { figure, target } => {
                (figure > target).then(|| milliseconds(figure - target))
            }
            Self::Bytes { figure, target }
            | Self::PeakAgainstSpider {
                figure,
                spider: target,
            } => (figure > target).then(|| mebibytes(figure - target)),
            Self::PagesPerSecond(pair) => (pair.foxhound < pair.rival_value)
                .then(|| pages_per_second(pair.rival_value - pair.foxhound)),
            Self::FirstRequest(pair) => (pair.foxhound > pair.rival_value)
                .then(|| format!("{:.1} ms", pair.foxhound - pair.rival_value)),
        }
    }
}

/// The middle value, the mean of the middle two rounded down for an even
/// count; none for no value.
fn median(mut values: Vec<u64>) -> Option<u64> {
    values.sort_unstable();
    let middle = values.len() / 2;
    match values.len() {
        0 => None,
        length if length % 2 == 0 => Some(u64::midpoint(values[middle - 1], values[middle])),
        _ => Some(values[middle]),
    }
}

/// The two timing targets select their own competitor on the same raw site.
fn timing(target: Target, measured: &Measured) -> Option<(Figure<'_>, String)> {
    let report = measured.comparison.as_ref()?;
    let (pair, figure) = if target == Target::CrawlFirstRequest {
        let pair = report.first_request_ms.as_ref()?;
        (pair, Figure::FirstRequest(pair))
    } else {
        let pair = report.steady_pages_per_sec.as_ref()?;
        (pair, Figure::PagesPerSecond(pair))
    };
    let source = format!(
        "paired medians against the fastest eligible competitor {} ({}) in the cold, unshaped raw cell of `just bench compare`, Peak × Matched, commit `{}`",
        pair.rival, pair.rival_allocator, report.commit
    );
    Some((figure, source))
}

/// A target's figure on `product` with where it comes from, or why it was
/// not measured.
fn figure(target: Target, product: Product, measured: &Measured) -> (Option<Figure<'_>>, String) {
    match target {
        Target::StartupToHello => match measured.startup.get(&product) {
            Some(startup) => (
                Some(Figure::Seconds {
                    figure: startup.median_seconds,
                    target: STARTUP_TO_HELLO_SECONDS,
                }),
                format!("hyperfine, median of {} runs", startup.runs),
            ),
            None => (None, "no hyperfine export; run `just targets`".to_owned()),
        },
        Target::IdleAttachedEngine
        | Target::IdleDaemon
        | Target::CrawlPeak100
        | Target::CrawlPeak1000
        | Target::CrawlPeak10000 => {
            let Some(scenario) = target.scenario() else {
                return (None, "no scenario measures it".to_owned());
            };
            if measured.metrics(scenario, product).len() > 1 {
                return (None, "incompatible resident-memory metrics".to_owned());
            }
            let peaks = measured.peaks(scenario, product);
            let runs = peaks.len();
            let Some(bytes) = median(peaks) else {
                return (
                    None,
                    format!("no {} peak; run `just targets`", scenario.name()),
                );
            };
            let source = format!(
                "`xtask rss measure {}`, median of {runs} runs",
                scenario.name()
            );
            let Some(crawl) = scenario.crawl() else {
                return (
                    Some(Figure::Bytes {
                        figure: bytes,
                        target: scenario.target_bytes(),
                    }),
                    source,
                );
            };
            // The tighter of the scenario's own target and Spider's peak at
            // its size (spec #2165).
            let target_bytes = scenario.target_bytes();
            let at = format!("{} pages and {CONCURRENCY} in flight", crawl.pages);
            match measured.spider_peak(scenario) {
                Some((spider, commit)) if spider < target_bytes => (
                    Some(Figure::PeakAgainstSpider {
                        figure: bytes,
                        spider,
                    }),
                    format!(
                        "{source}. Spider's median tree PSS peak in `just bench compare` at {at}, commit `{commit}`, is tighter than {}",
                        mebibytes(target_bytes)
                    ),
                ),
                Some((spider, commit)) => (
                    Some(Figure::Bytes {
                        figure: bytes,
                        target: target_bytes,
                    }),
                    format!(
                        "{source}. {} is at least as tight as Spider's median tree PSS peak of {} in `just bench compare` at {at}, commit `{commit}`",
                        mebibytes(target_bytes),
                        mebibytes(spider)
                    ),
                ),
                None => (
                    Some(Figure::Bytes {
                        figure: bytes,
                        target: target_bytes,
                    }),
                    format!(
                        "{source}. No comparable Spider tree PSS peak at {at} is available, so {} alone holds it",
                        mebibytes(target_bytes)
                    ),
                ),
            }
        }
        Target::CrawlPagesPerSecond | Target::CrawlFirstRequest => match timing(target, measured) {
            Some((figure, source)) => (Some(figure), source),
            None => (
                None,
                "no complete matching 1,000-page comparison at 16 in flight".to_owned(),
            ),
        },
    }
}

/// The median of the executable's own pages of `target`'s peaks on
/// `product`, for a resident-memory target whose peaks sampled them.
fn executable_pages(target: Target, product: Product, measured: &Measured) -> Option<String> {
    let scenario = target.scenario()?;
    median(measured.executable_bytes(scenario, product)).map(mebibytes)
}

fn rss_metadata(
    target: Target,
    product: Product,
    measured: &Measured,
) -> (Option<String>, Option<String>, Option<String>, Option<u64>) {
    let Some(scenario) = target.scenario() else {
        return (None, None, None, None);
    };
    let metric = match measured.metrics(scenario, product).as_slice() {
        [Some(label)] => Some(label.as_str().to_owned()),
        _ => None,
    };
    let working_set = median(measured.working_set_bytes(scenario, product)).map(mebibytes);
    let disclosures: Vec<String> = measured
        .fallback_disclosures(scenario, product)
        .into_iter()
        .map(|(m, reason)| match reason {
            Some(why) => format!("{m}: {why}"),
            None => m.to_owned(),
        })
        .collect();
    let fallback_disclosure = (!disclosures.is_empty()).then(|| disclosures.join("; "));
    let invalid = measured.invalid_samples(scenario, product);
    let invalid_samples = (invalid > 0).then_some(invalid);
    (metric, working_set, fallback_disclosure, invalid_samples)
}

/// Every target's row on each Product it is measured on.
pub(crate) fn rows(measured: &Measured) -> Vec<Row> {
    let mut rows = Vec::new();
    for (target, products) in Target::ALL {
        for &product in products {
            let (figure, source) = figure(target, product, measured);
            let gap = figure.as_ref().and_then(Figure::gap);
            let verdict = match (&figure, &gap) {
                (None, _) => Verdict::NotMeasured,
                (Some(_), None) => Verdict::Met,
                (Some(_), Some(_)) => Verdict::Missed,
            };
            let write_up = gap
                .as_ref()
                .and_then(|_| measured.write_up(target.name(), product))
                .map(str::to_owned);
            let (metric, working_set, fallback_disclosure, invalid_samples) =
                rss_metadata(target, product, measured);
            rows.push(Row {
                target: target.name(),
                title: target.title(),
                product: product.as_str(),
                value: figure
                    .as_ref()
                    .map_or_else(|| target.stated(), Figure::value),
                figure: figure.as_ref().map(Figure::figure),
                executable_pages: executable_pages(target, product, measured),
                metric,
                working_set,
                fallback_disclosure,
                invalid_samples,
                verdict,
                gap,
                write_up,
                source,
            });
        }
    }
    rows
}
