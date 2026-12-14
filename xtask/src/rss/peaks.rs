//! The peaks file: one JSON line per measured peak, its Product, platform,
//! scenario and bytes, and on Linux how many of them are the executable's
//! own file-backed pages. `measure` appends to it; `check` and `propose` read
//! it.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context as _, Result};
use goodfetch_protocol::catalog::Product;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::peak::RssMetric;
use super::platform::Platform;
use super::scenario::Scenario;

/// One resident-memory ceiling covers exactly this group of trials.
pub(crate) type Key = (Product, Platform, Scenario);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Peak {
    pub(crate) product: Product,
    pub(crate) platform: Platform,
    pub(crate) scenario: Scenario,
    /// The peak resident memory, in bytes.
    pub(crate) bytes: u64,
    /// The executable's own file-backed resident pages, in bytes, the
    /// highest sample while it ran; absent on an OS without `/proc`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) executable_bytes: Option<u64>,
    /// The resident-memory metric that produced `bytes` (e.g. `sum_pss`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) metric: Option<String>,
    /// Peak working-set bytes (`cgroup v2` `memory.current - inactive_file` on Linux).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) working_set_bytes: Option<u64>,
    /// Kernel `cgroup v2` `memory.peak` group maximum in bytes, when measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cgroup_peak_bytes: Option<u64>,
    /// Highest individual peak resident bytes of any non-root descendant process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) child_peak_bytes: Option<u64>,
    /// Count of distinct non-root descendant PIDs observed alive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) descendants_observed: Option<u32>,
    /// Simultaneous resident memory at first protocol exchange (`hello`), in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) first_exchange_bytes: Option<u64>,
    /// Simultaneous resident memory at first delivered workload result, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) first_delivered_result_bytes: Option<u64>,
    /// Simultaneous resident memory at settled idle checkpoint, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) idle_bytes: Option<u64>,
    /// Peak simultaneous resident memory during active workload execution, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) workload_peak_bytes: Option<u64>,
    /// Fallback metric disclosed when a non-primary metric or collection path ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) fallback_metric: Option<String>,
    /// Reason why a fallback metric or collection path was used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) fallback_reason: Option<String>,
    /// Count of invalid samples encountered while sampling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) invalid_samples: Option<u64>,
    /// Human-readable disclosure of invalid samples encountered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) invalid_sample_reason: Option<String>,
}

impl Peak {
    pub(crate) fn key(&self) -> Key {
        (self.product, self.platform, self.scenario)
    }

    fn is_linux_pss(&self) -> bool {
        matches!(self.platform, Platform::LinuxX64 | Platform::LinuxArm64)
            && self.metric.as_deref() == Some(RssMetric::SumPss.as_str())
    }
}

/// Compare like measurements within a ceiling (ADR 0071). A rootless
/// probe can report a fallback collection path while still measuring
/// tree PSS. Only the metric that supplied `bytes` determines eligibility.
/// Without PSS, keep the existing fallback and unlabelled readings.
pub(crate) fn primary(peaks: &[Peak]) -> impl Iterator<Item = &Peak> {
    let with_pss: BTreeSet<_> = peaks
        .iter()
        .filter(|peak| peak.is_linux_pss())
        .map(Peak::key)
        .collect();
    peaks
        .iter()
        .filter(move |peak| peak.is_linux_pss() || !with_pss.contains(&peak.key()))
}

pub(crate) fn read(path: &Path) -> Result<Vec<Peak>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, line)| {
            serde_json::from_str(line)
                .with_context(|| format!("reading line {} of {}", index + 1, path.display()))
        })
        .collect()
}

pub(crate) fn append(path: &Path, peak: &Peak) -> Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)
            .with_context(|| format!("creating {}", folder.display()))?;
    }
    let mut line = serde_json::to_string(peak)?;
    line.push('\n');
    crate::output::append(path, &line)
}

/// A name as its type's serde form spells it, such as a TOML key.
pub(crate) fn parse_name<T: DeserializeOwned>(name: &str) -> Result<T> {
    serde_json::from_value(serde_json::Value::String(name.to_owned()))
        .with_context(|| format!("`{name}` is no name this file takes"))
}

/// A Product on the command line, by its mark.
pub(crate) fn parse_product(name: &str) -> Result<Product> {
    parse_name(name)
}
