//! Observed client activity. Missing counters never contribute measured zeros.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::{Layer3TrialRecord, MicroError};
use crate::types::HttpClientSettings;

/// Sum over the jobs that could report one specific counter.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedCount {
    /// Number of jobs contributing to this sum, including measured zeros.
    pub reported_jobs: usize,
    /// Absent when none of the active jobs measured this count.
    pub total: Option<u64>,
}

impl ObservedCount {
    fn record(&mut self, value: u64) -> Result<(), MicroError> {
        let total = self
            .total
            .unwrap_or(0)
            .checked_add(value)
            .ok_or_else(|| MicroError::InvalidArgument("HTTP job counter overflow".into()))?;
        self.total = Some(total);
        self.reported_jobs += 1;
        Ok(())
    }
}

/// Actual client controls, dispatches and independently observed site activity.
/// The denominator for each count is the cell's full block count.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpClientSummary {
    /// Number of active jobs supplying a client disclosure.
    pub jobs_with_settings: usize,
    /// All distinct settings as reported, including partial disclosures.
    pub settings: BTreeSet<HttpClientSettings>,
    /// Client-side dispatches before network I/O.
    pub page_attempts: ObservedCount,
    /// Local refusals that never became a page attempt.
    pub budget_rejections: ObservedCount,
    /// Site requests, including redirects, policy checks and auxiliary work.
    pub site_requests: ObservedCount,
    /// Case requests, including redirects but excluding auxiliary work.
    pub case_requests: ObservedCount,
    /// Highest concurrent requests seen by the site when observable.
    pub peak_inflight: Option<u64>,
}

impl HttpClientSummary {
    pub(super) fn from_trials(records: &[&Layer3TrialRecord]) -> Result<Option<Self>, MicroError> {
        let mut summary = Self::default();
        let jobs = records
            .iter()
            .filter_map(|row| row.provenance.as_ref()?.workload.as_ref());
        if !jobs.clone().any(|work| work.http_client.is_some()) {
            return Ok(None);
        }
        for work in jobs {
            if let Some(client) = &work.http_client {
                summary.jobs_with_settings += 1;
                summary.settings.insert(client.settings);
                if let Some(count) = client.page_attempts {
                    summary.page_attempts.record(count)?;
                }
                if let Some(count) = client.budget_rejections {
                    summary.budget_rejections.record(count)?;
                }
            }
            if let Some(traffic) = &work.traffic {
                summary.site_requests.record(traffic.total_requests)?;
                summary.case_requests.record(traffic.case_requests)?;
                summary.peak_inflight = summary.peak_inflight.max(traffic.peak_inflight);
            }
        }
        Ok(Some(summary))
    }
}
