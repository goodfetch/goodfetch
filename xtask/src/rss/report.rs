//! What `xtask rss check` writes: the summary of each peak beside its
//! ceiling and its Performance target, the JUnit file whose test cases carry
//! the figures as properties, and the figures the drift check reads from the
//! results store (`perf-figures.json`, ADR 0071).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context as _, Result};
use goodfetch_protocol::catalog::Product;
use quick_xml::escape::escape;

use crate::perf::{Figure, Figures, Recorded};

use super::RssMetric;
use super::ceilings::{self, Ceilings};
use super::peaks::{Peak, primary};
use super::platform::Platform;
use super::scenario::Scenario;

const MIB: u64 = 1024 * 1024;

/// One Product's scenario on one platform: its highest peak, additive
/// measurement metadata (`sum_pss`, working set, phase peaks, fallback/invalid
/// disclosures), and its ceiling when committed.
pub(crate) struct Row {
    pub(crate) product: Product,
    pub(crate) platform: Platform,
    pub(crate) scenario: Scenario,
    pub(crate) peak: u64,
    pub(crate) ceiling: Option<u64>,
    /// Trials left out of the comparison because another trial has PSS.
    pub(crate) trials_without_pss: usize,
    pub(crate) metric: Option<RssMetric>,
    pub(crate) working_set_bytes: Option<u64>,
    /// Kernel high-water mark of the run that supplied the primary peak.
    pub(crate) cgroup_peak_bytes: Option<u64>,
    /// Highest kernel reading across all runs, independent of the ceiling.
    pub(crate) max_cgroup_peak_bytes: Option<u64>,
    pub(crate) child_peak_bytes: Option<u64>,
    pub(crate) first_exchange_bytes: Option<u64>,
    pub(crate) first_delivered_result_bytes: Option<u64>,
    pub(crate) idle_bytes: Option<u64>,
    pub(crate) workload_peak_bytes: Option<u64>,
    pub(crate) fallback_metric: Option<RssMetric>,
    pub(crate) fallback_reason: Option<String>,
    pub(crate) invalid_samples: Option<u64>,
    pub(crate) invalid_sample_reason: Option<String>,
}

impl Row {
    pub(crate) fn subject(&self) -> String {
        ceilings::subject(self.product, self.platform, self.scenario)
    }

    fn over(&self) -> bool {
        self.ceiling.is_some_and(|ceiling| self.peak > ceiling)
    }

    fn has_disclosures(&self) -> bool {
        self.metric.is_some()
            || self.trials_without_pss > 0
            || self.working_set_bytes.is_some()
            || self.max_cgroup_peak_bytes.is_some()
            || self.fallback_metric.is_some()
            || self.fallback_reason.is_some()
            || self.invalid_samples.is_some_and(|n| n > 0)
            || self.invalid_sample_reason.is_some()
    }
}

/// The trials of one Product, platform and scenario.
struct Trials<'a> {
    /// The compared trial with the highest peak.
    highest: &'a Peak,
    compared: usize,
    total: usize,
    max_cgroup_peak_bytes: Option<u64>,
}

/// A row per Product, platform and scenario. A short burst between PSS
/// samples can set the kernel high-water mark on a different run.
pub(crate) fn rows(peaks: &[Peak], ceilings: Option<&Ceilings>) -> Vec<Row> {
    let mut groups = BTreeMap::new();
    for peak in primary(peaks) {
        let trials = groups.entry(peak.key()).or_insert(Trials {
            highest: peak,
            compared: 0,
            total: 0,
            max_cgroup_peak_bytes: None,
        });
        trials.compared += 1;
        if peak.bytes > trials.highest.bytes {
            trials.highest = peak;
        }
    }
    for peak in peaks {
        if let Some(trials) = groups.get_mut(&peak.key()) {
            trials.total += 1;
            trials.max_cgroup_peak_bytes = trials.max_cgroup_peak_bytes.max(peak.cgroup_peak_bytes);
        }
    }
    groups
        .into_iter()
        .map(|(key, trials)| {
            let peak = trials.highest;
            Row {
                product: key.0,
                platform: key.1,
                scenario: key.2,
                peak: peak.bytes,
                ceiling: ceilings.and_then(|ceilings| ceilings.get(key)),
                trials_without_pss: trials.total - trials.compared,
                metric: peak.metric,
                working_set_bytes: peak.working_set_bytes,
                cgroup_peak_bytes: peak.cgroup_peak_bytes,
                max_cgroup_peak_bytes: trials.max_cgroup_peak_bytes,
                child_peak_bytes: peak.child_peak_bytes,
                first_exchange_bytes: peak.first_exchange_bytes,
                first_delivered_result_bytes: peak.first_delivered_result_bytes,
                idle_bytes: peak.idle_bytes,
                workload_peak_bytes: peak.workload_peak_bytes,
                fallback_metric: peak.fallback_metric,
                fallback_reason: peak.fallback_reason.clone(),
                invalid_samples: peak.invalid_samples,
                invalid_sample_reason: peak.invalid_sample_reason.clone(),
            }
        })
        .collect()
}

/// Bytes in MiB with two decimals, rounded up, so a figure is never shown
/// under what was measured.
pub(crate) fn mebibytes(bytes: u64) -> String {
    let hundredths = (u128::from(bytes) * 100).div_ceil(u128::from(MIB));
    format!("{}.{:02} MiB", hundredths / 100, hundredths % 100)
}

pub(crate) fn summary(rows: &[Row], has_ceilings: bool, ceilings_file: &Path) -> String {
    let mut text = String::from("## Resident memory\n\n");
    if !has_ceilings {
        let _ = write!(
            text,
            "No ceilings file at `{}`: the check reports and gates nothing until the owner approves the ceilings (ADR 0071).\n\n",
            ceilings_file.display()
        );
    }
    text.push_str(
        "| Product | Scenario | Platform | Peak | Ceiling | Verdict | Performance target |\n",
    );
    text.push_str("|---|---|---|---:|---:|---|---|\n");
    for row in rows {
        let (ceiling, verdict) = match row.ceiling {
            Some(ceiling) if row.over() => (mebibytes(ceiling), "over"),
            Some(ceiling) => (mebibytes(ceiling), "under"),
            None => ("none".to_owned(), "not gated"),
        };
        let target = row.scenario.target_bytes();
        let against = if row.peak <= target {
            format!("{}: met", mebibytes(target))
        } else {
            format!(
                "{}: missed by {}",
                mebibytes(target),
                mebibytes(row.peak - target)
            )
        };
        let _ = writeln!(
            text,
            "| {} | {} | {} | {} | {ceiling} | {verdict} | {against} |",
            row.product.as_str(),
            row.scenario.name(),
            row.platform.name(),
            mebibytes(row.peak),
        );
    }
    if rows.iter().any(Row::has_disclosures) {
        text.push_str("\n### Probe metrics and disclosures\n\n");
        for row in rows.iter().filter(|row| row.has_disclosures()) {
            let mut parts = Vec::new();
            if let Some(metric) = row.metric {
                parts.push(format!("metric=`{}`", metric.as_str()));
            }
            if row.trials_without_pss > 0 {
                parts.push(format!(
                    "trials-without-pss={} (not compared)",
                    row.trials_without_pss
                ));
            }
            if let Some(ws) = row.working_set_bytes {
                parts.push(format!("working-set={}", mebibytes(ws)));
            }
            if let Some(cg_peak) = row.cgroup_peak_bytes {
                parts.push(format!("cgroup-peak={}", mebibytes(cg_peak)));
            }
            if let Some(maximum) = row.max_cgroup_peak_bytes {
                parts.push(format!(
                    "max-cgroup-peak={} across runs",
                    mebibytes(maximum)
                ));
            }
            if let Some(child_peak) = row.child_peak_bytes {
                parts.push(format!("child-peak={}", mebibytes(child_peak)));
            }
            if let Some(bytes) = row.first_exchange_bytes {
                parts.push(format!("first-exchange={}", mebibytes(bytes)));
            }
            if let Some(bytes) = row.first_delivered_result_bytes {
                parts.push(format!("first-delivered-result={}", mebibytes(bytes)));
            }
            if let Some(bytes) = row.idle_bytes {
                parts.push(format!("idle={}", mebibytes(bytes)));
            }
            if let Some(bytes) = row.workload_peak_bytes {
                parts.push(format!("workload-peak={}", mebibytes(bytes)));
            }
            if let Some(fallback) = row.fallback_metric {
                parts.push(format!(
                    "fallback=`{}` ({})",
                    fallback.as_str(),
                    row.fallback_reason.as_deref().unwrap_or("disclosed")
                ));
            } else if let Some(reason) = &row.fallback_reason {
                parts.push(format!("fallback=({reason})"));
            }
            if let Some(count) = row.invalid_samples.filter(|&n| n > 0) {
                parts.push(format!(
                    "invalid-samples={count} ({})",
                    row.invalid_sample_reason.as_deref().unwrap_or("disclosed")
                ));
            }
            let _ = writeln!(text, "- `{}`: {}", row.subject(), parts.join(", "));
        }
    }
    text.push_str(
        "\nA Performance target informs the owner test and never fails a change (ADR 0134).\n",
    );
    text
}

/// One test case per row, `rss <product> <scenario>`, failed when the peak
/// is over its ceiling; its properties hold the peak, the ceiling, the target
/// in bytes, and any additive metric, working-set, phase, or disclosure fields.
pub(crate) fn write_junit(path: &Path, rows: &[Row]) -> Result<()> {
    let failures = rows.iter().filter(|row| row.over()).count();
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = writeln!(
        xml,
        "<testsuites name=\"rss\" tests=\"{}\" failures=\"{failures}\">",
        rows.len()
    );
    let _ = writeln!(
        xml,
        "  <testsuite name=\"rss\" tests=\"{}\" failures=\"{failures}\">",
        rows.len()
    );
    for row in rows {
        let _ = writeln!(
            xml,
            "    <testcase classname=\"rss\" name=\"{} {}\" time=\"0\">",
            row.product.as_str(),
            row.scenario.name()
        );
        xml.push_str("      <properties>\n");
        write_junit_properties(&mut xml, row);
        xml.push_str("      </properties>\n");
        if let Some(ceiling) = row.ceiling.filter(|_| row.over()) {
            let message = format!(
                "peak of {} over its ceiling of {}",
                mebibytes(row.peak),
                mebibytes(ceiling)
            );
            let _ = writeln!(
                xml,
                "      <failure message=\"{}\">{}</failure>",
                escape(&message),
                escape(&message)
            );
        }
        xml.push_str("    </testcase>\n");
    }
    xml.push_str("  </testsuite>\n</testsuites>\n");
    write(path, xml.as_bytes())
}

fn write_junit_properties(xml: &mut String, row: &Row) {
    let _ = writeln!(
        xml,
        "        <property name=\"platform\" value=\"{}\"/>",
        row.platform.name()
    );
    let _ = writeln!(
        xml,
        "        <property name=\"peak-bytes\" value=\"{}\"/>",
        row.peak
    );
    if let Some(metric) = row.metric {
        let _ = writeln!(
            xml,
            "        <property name=\"metric\" value=\"{}\"/>",
            metric.as_str()
        );
    }
    if row.trials_without_pss > 0 {
        let _ = writeln!(
            xml,
            "        <property name=\"trials-without-pss\" value=\"{}\"/>",
            row.trials_without_pss
        );
    }
    for (name, value) in [
        ("working-set-bytes", row.working_set_bytes),
        ("cgroup-peak-bytes", row.cgroup_peak_bytes),
        ("max-cgroup-peak-bytes", row.max_cgroup_peak_bytes),
        ("child-peak-bytes", row.child_peak_bytes),
        ("first-exchange-bytes", row.first_exchange_bytes),
        (
            "first-delivered-result-bytes",
            row.first_delivered_result_bytes,
        ),
        ("idle-bytes", row.idle_bytes),
        ("workload-peak-bytes", row.workload_peak_bytes),
    ] {
        if let Some(bytes) = value {
            let _ = writeln!(xml, "        <property name=\"{name}\" value=\"{bytes}\"/>");
        }
    }
    if let Some(fallback) = row.fallback_metric {
        let _ = writeln!(
            xml,
            "        <property name=\"fallback-metric\" value=\"{}\"/>",
            fallback.as_str()
        );
    }
    if let Some(reason) = &row.fallback_reason {
        let _ = writeln!(
            xml,
            "        <property name=\"fallback-reason\" value=\"{}\"/>",
            escape(reason)
        );
    }
    if let Some(count) = row.invalid_samples.filter(|&n| n > 0) {
        let _ = writeln!(
            xml,
            "        <property name=\"invalid-samples\" value=\"{count}\"/>"
        );
    }
    if let Some(reason) = &row.invalid_sample_reason {
        let _ = writeln!(
            xml,
            "        <property name=\"invalid-sample-reason\" value=\"{}\"/>",
            escape(reason)
        );
    }
    if let Some(ceiling) = row.ceiling {
        let _ = writeln!(
            xml,
            "        <property name=\"ceiling-bytes\" value=\"{ceiling}\"/>"
        );
    }
    let _ = writeln!(
        xml,
        "        <property name=\"target-bytes\" value=\"{}\"/>",
        row.scenario.target_bytes()
    );
}

/// Each row as a resident-memory figure with its ceiling, the subject
/// `rss/<product>/<scenario>`.
pub(crate) fn write_figures(path: &Path, rows: &[Row]) -> Result<()> {
    let figures = Figures {
        figures: rows
            .iter()
            .map(|row| Recorded {
                subject: format!("rss/{}/{}", row.product.as_str(), row.scenario.name()),
                figure: Figure::ResidentMemory,
                value: row.peak,
                ceiling: row.ceiling,
            })
            .collect(),
    };
    write(path, &serde_json::to_vec_pretty(&figures)?)
}

fn write(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)
            .with_context(|| format!("creating {}", folder.display()))?;
    }
    std::fs::write(path, contents).with_context(|| format!("writing {}", path.display()))
}
