//! Named crawl targets for ADRs 0134 and 0138. A full-job rate cannot
//! establish either the startup interval or the middle of the crawl.

use std::collections::BTreeMap;
use std::time::Duration;

use super::{
    CellThreePlusOneViews, ComparisonTarget, CompileAxis, GuaranteeAxis, Layer3TrialRecord,
    LifecycleKind, Metric, NetworkLatencyProfile, PrimaryMetric, StandingComparison, TargetsCell,
    TargetsSizePoint, TargetsSummary, workload,
};
use crate::types::{ExecutionClass, TrialWorkload, is_first_party_arm_name};
use crate::views::combined_trial_sum_pss_bytes;

/// Bind the diagnostic job bars and the separately measured crawl targets
/// to the same campaign. Call after validating the campaign plan. An
/// unpublishable campaign supplies no views or trials.
#[must_use]
pub fn compute_targets_summary(
    views: &[CellThreePlusOneViews],
    cell: &TargetsCell,
    trials: &[Layer3TrialRecord],
    standings: &[StandingComparison],
) -> TargetsSummary {
    // Filtering the invalid arm out of the Standings could otherwise
    // replace an unmeasured fastest rival with a slower one.
    if trials.iter().any(Layer3TrialRecord::invalidates_campaign) {
        return TargetsSummary {
            cell: cell.clone(),
            ..TargetsSummary::default()
        };
    }
    let mut result = target_bars(views, cell);
    if !result.foxhound_pages_per_sec.is_measured()
        || cell.family != "raw"
        || cell.compile_axis != CompileAxis::Peak
        || cell.guarantee_axis != GuaranteeAxis::Matched
        || cell.network_profile != NetworkLatencyProfile::None
        || cell.lifecycle != LifecycleKind::Cold
        || !matches!(cell.site_pages, 100 | 1_000 | 10_000)
        || cell.concurrency != 16
    {
        return result;
    }

    let Some(crawls) = MeasuredCrawls::collect(views, cell, trials, standings) else {
        return result;
    };
    if let Some(spider) = crawls.rivals.get("spider")
        && let Some(bytes) = spider.median_pss()
    {
        result.spider_median_peak_sum_pss_bytes = Metric::Measured(bytes);
        result.spider_size_points = vec![TargetsSizePoint {
            site_pages: cell.site_pages,
            concurrency: cell.concurrency,
            spider_peak_memory_bytes: result.spider_peak_memory_bytes.clone(),
            spider_median_peak_sum_pss_bytes: Metric::Measured(bytes),
        }];
    }
    if cell.site_pages == 1_000 {
        if let Some(steady) = crawls.best(CrawlMetric::Steady) {
            result.steady_pages_per_sec = Metric::Measured(steady);
        }
        if let Some(first) = crawls.best(CrawlMetric::FirstRequest) {
            result.first_request_ms = Metric::Measured(first);
        }
    }
    result
}

fn matching_view<'a>(
    views: &'a [CellThreePlusOneViews],
    cell: &TargetsCell,
    arm: &str,
) -> Option<&'a CellThreePlusOneViews> {
    let mut candidates = views.iter().filter(|view| {
        view.invalidation.is_valid()
            && !view.is_descriptive()
            && view.settings_profile.as_deref() == Some(cell.guarantee_axis.label())
            && !view.workload_digest.is_empty()
            && view.view1_raw.verified_results > 0
            && view.blocks_completed == view.blocks_total
            && view.blocks_total > 0
            && view.workload_size == Some(cell.site_pages)
            && view.lifecycle == cell.lifecycle
            && (arm != "spider"
                || view.allocator.as_deref() == Some(cell.spider_allocator.as_str()))
            && view.arm == arm
            && view.family == cell.family
            && view.compile_axis == cell.compile_axis
            && view.guarantee_axis == cell.guarantee_axis
            && view.concurrency == cell.concurrency
            && view.network_profile == cell.network_profile
    });
    let only = candidates.next()?;
    candidates.next().is_none().then_some(only)
}

/// Extracts Foxhound and Spider throughput and peak memory bars for `xtask::targets`,
/// strictly bound to the single explicit named [`TargetsCell`] (#4449).
#[must_use]
fn target_bars(views: &[CellThreePlusOneViews], cell: &TargetsCell) -> TargetsSummary {
    let mut summary = TargetsSummary {
        cell: cell.clone(),
        ..TargetsSummary::default()
    };
    if crate::types::is_descriptive_site_ledger_family(&cell.family) {
        return summary;
    }
    let foxhound = matching_view(views, cell, "foxhound");
    let spider = matching_view(views, cell, "spider");
    if let (Some(left), Some(right)) = (foxhound, spider)
        && (left.workload_digest != right.workload_digest
            || left.host_hard_hash != right.host_hard_hash
            || left.campaign != right.campaign
            || left.blocks_total != right.blocks_total)
    {
        return summary;
    }
    if let Some(view) = foxhound {
        if let Some(rate) = view.view1_raw.throughput_verified_per_sec
            && rate.is_finite()
            && rate > 0.0
        {
            summary.foxhound_pages_per_sec = Metric::Measured(rate);
        }
        summary.foxhound_peak_memory_bytes = view.view2_per_verified.peak_memory_bytes.clone();
    }
    if let Some(view) = spider {
        if let Some(rate) = view.view1_raw.throughput_verified_per_sec
            && rate.is_finite()
            && rate > 0.0
        {
            summary.spider_pages_per_sec = Metric::Measured(rate);
        }
        summary.spider_peak_memory_bytes = view.view2_per_verified.peak_memory_bytes.clone();
        if summary.spider_peak_memory_bytes.is_measured()
            && cell.site_pages > 0
            && cell.concurrency > 0
        {
            summary.spider_size_points.push(TargetsSizePoint {
                site_pages: cell.site_pages,
                concurrency: cell.concurrency,
                spider_peak_memory_bytes: summary.spider_peak_memory_bytes.clone(),
                spider_median_peak_sum_pss_bytes: summary.spider_median_peak_sum_pss_bytes.clone(),
            });
        }
    }
    summary
}

fn eligible(st: &StandingComparison, cell: &TargetsCell) -> bool {
    st.publishable
        && !st.exploratory
        && st.claim_id.is_some()
        && st.primary_metric == PrimaryMetric::ThroughputVerifiedPerSec
        && st.candidate_arm == "foxhound"
        && !is_first_party_arm_name(&st.rival_arm)
        && !st.rival_arm.ends_with("@previous")
        && st.family == cell.family
        && st.compile_axis == cell.compile_axis
        && st.guarantee_axis == cell.guarantee_axis
        && st.lifecycle == cell.lifecycle
        && st.workload_size == Some(cell.site_pages)
        && st.settings_profile.as_deref() == Some(cell.guarantee_axis.label())
        && st.concurrency == cell.concurrency
        && st.blocks_total > 0
        && st.blocks_total == st.candidate_blocks_ok
        && st.blocks_total == st.rival_blocks_ok
        && (st.rival_arm != "spider"
            || st.rival_allocator.as_deref() == Some(cell.spider_allocator.as_str()))
}

struct MeasuredCrawls<'a> {
    foxhound: Arm<'a>,
    rivals: BTreeMap<&'a str, Arm<'a>>,
}

impl<'a> MeasuredCrawls<'a> {
    fn collect(
        views: &[CellThreePlusOneViews],
        cell: &TargetsCell,
        trials: &'a [Layer3TrialRecord],
        standings: &'a [StandingComparison],
    ) -> Option<Self> {
        let mut planned = standings.iter().filter(|st| eligible(st, cell)).peekable();
        let first = *planned.peek()?;
        let foxhound = Arm::collect(
            views,
            cell,
            trials,
            first,
            "foxhound",
            first.candidate_allocator.as_deref()?,
        )?;
        let mut rivals = BTreeMap::new();
        for st in planned {
            if st.campaign != first.campaign
                || st.host_hard_hash != first.host_hard_hash
                || st.workload_digest != first.workload_digest
                || st.candidate_allocator != first.candidate_allocator
                || st.candidate_build != first.candidate_build
            {
                return None;
            }
            let rival = Arm::collect(
                views,
                cell,
                trials,
                st,
                &st.rival_arm,
                st.rival_allocator.as_deref()?,
            )?;
            if !foxhound.blocks.keys().eq(rival.blocks.keys())
                || rivals.insert(st.rival_arm.as_str(), rival).is_some()
            {
                return None;
            }
        }
        Some(Self { foxhound, rivals })
    }

    fn best(&self, metric: CrawlMetric) -> Option<ComparisonTarget> {
        let foxhound = self.foxhound.median(metric)?;
        let mut best: Option<ComparisonTarget> = None;
        for (&rival, arm) in &self.rivals {
            // A missing observation cannot silently remove a faster rival.
            let value = arm.median(metric)?;
            if best.as_ref().is_none_or(|current| match metric {
                CrawlMetric::Steady => value > current.rival_value,
                CrawlMetric::FirstRequest => value < current.rival_value,
            }) {
                best = Some(ComparisonTarget {
                    foxhound,
                    rival: rival.to_owned(),
                    rival_allocator: arm.allocator.to_owned(),
                    rival_value: value,
                });
            }
        }
        best
    }
}

struct Arm<'a> {
    allocator: &'a str,
    blocks: BTreeMap<(u32, &'a str, &'a str), &'a Layer3TrialRecord>,
}

impl<'a> Arm<'a> {
    fn collect(
        views: &[CellThreePlusOneViews],
        cell: &TargetsCell,
        trials: &'a [Layer3TrialRecord],
        st: &StandingComparison,
        name: &str,
        allocator: &'a str,
    ) -> Option<Self> {
        let view = matching_view(views, cell, name)?;
        if view.allocator.as_deref() != Some(allocator)
            || view.campaign != st.campaign
            || view.host_hard_hash != st.host_hard_hash
            || view.workload_digest != st.workload_digest
            || view.blocks_total != st.blocks_total
        {
            return None;
        }
        let build = if name == st.candidate_arm {
            st.candidate_build.as_deref()?
        } else {
            st.rival_build.as_deref()?
        };
        let mut blocks = BTreeMap::new();
        for row in trials.iter().filter(|row| {
            let key = &row.key;
            row.is_active()
                && !row.is_descriptive()
                && key.arm == name
                && key.allocator.as_deref() == Some(allocator)
                && key.campaign == st.campaign
                && key.host_id == st.host_hard_hash
                && key.workload_digest == st.workload_digest
                && key.workload_size == st.workload_size
                && key.settings_profile == st.settings_profile
                && row.family == st.family
                && row.lifecycle == st.lifecycle
                && row.network_profile == NetworkLatencyProfile::None
                && key.compile_axis == st.compile_axis
                && key.guarantee_axis == st.guarantee_axis
                && key.concurrency == st.concurrency
        }) {
            let key = (
                row.key.block,
                row.key.task.as_str(),
                row.key.run_id.as_str(),
            );
            if row.key.commit != st.candidate_build.as_deref()?
                || crate::stats::record_build_label(row) != build
                || !row.is_verified_delivery()
                || Some(row.verified_results) != st.workload_size
                || !row.has_measured_window()
                || blocks.insert(key, row).is_some()
            {
                return None;
            }
        }
        (blocks.len() == st.blocks_total).then_some(Self { allocator, blocks })
    }

    fn median_pss(&self) -> Option<u64> {
        let mut peaks = Vec::new();
        for row in self.blocks.values() {
            cold_crawl(row)?;
            let peak = *combined_trial_sum_pss_bytes(row).measured_value()?;
            if peak == 0 {
                return None;
            }
            peaks.push(peak);
        }
        peaks.sort_unstable();
        let mid = peaks.len() / 2;
        Some(peaks[(peaks.len() - 1) / 2].midpoint(peaks[mid]))
    }

    fn median(&self, metric: CrawlMetric) -> Option<f64> {
        let mut values = self
            .blocks
            .values()
            .filter_map(|row| metric.observe(row))
            .collect::<Vec<_>>();
        super::complete_median(&mut values, self.blocks.len())
    }
}

fn cold_crawl(row: &Layer3TrialRecord) -> Option<&TrialWorkload> {
    let proof = row.provenance.as_ref()?;
    if proof.execution_class != Some(ExecutionClass::StrictExclusive) {
        return None;
    }
    let job = workload::verify_recorded(row).ok()?;
    let pages = row.key.workload_size?;
    let target = format!("realistic.localhost/sites/{pages}/1");
    (job.inputs.target == target
        && crate::witness::traffic::confirms_job(
            job.traffic.as_ref()?,
            &row.family,
            pages,
            &target,
        )
        && job.adapter_reported_success == Some(true)
        && job.adapter_reported_browser_launch == Some(false))
    .then_some(job)
}

#[derive(Clone, Copy)]
enum CrawlMetric {
    Steady,
    FirstRequest,
}

impl CrawlMetric {
    fn observe(self, row: &Layer3TrialRecord) -> Option<f64> {
        let job = cold_crawl(row)?;
        let traffic = job.traffic.as_ref()?;
        let first = traffic
            .first_request_unix_micros
            .zip(job.launch_unix_micros.filter(|origin| *origin > 0))
            .and_then(|(request, launch)| request.checked_sub(launch));
        let steady = traffic.steady_span_micros;
        let window = Duration::try_from_secs_f64(row.window_ms / 1_000.0).ok()?;
        if let (Some(delay), Some(span)) = (first, steady)
            && Duration::from_micros(delay.checked_add(span)?) > window
        {
            return None;
        }
        let micros = match self {
            Self::Steady => steady?,
            Self::FirstRequest => first?,
        };
        let elapsed = Duration::from_micros(micros);
        if elapsed.is_zero() || elapsed > window {
            return None;
        }
        Some(match self {
            Self::Steady => 800.0 / elapsed.as_secs_f64(),
            Self::FirstRequest => elapsed.as_secs_f64() * 1_000.0,
        })
    }
}
