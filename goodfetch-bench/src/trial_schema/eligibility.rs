//! Interpret the evidence for one trial before grouping attempts or crediting delivery.

use super::{InvalidationState, Layer3TrialRecord};
use crate::competitor::LifecycleKind;
use crate::types::{EXECUTABLE_PAGE_CACHE, PageCacheMode, TrialWorkload, is_known_scenario};

impl Layer3TrialRecord {
    /// An isolated diagnostic oracle failure stays on its own row. Host and
    /// network breaches and live descendants can contaminate other arms.
    pub(crate) fn invalidates_campaign(&self) -> bool {
        self.is_active()
            && (self.surviving_children != 0
                || match self.delivery_invalidation() {
                    InvalidationState::Valid => false,
                    InvalidationState::InvalidatedHost { .. }
                    | InvalidationState::InvalidatedNetwork { .. } => true,
                    InvalidationState::InvalidatedOracle { .. } => !self.is_descriptive(),
                })
    }

    /// Rates and host charges require an observed, positive wall window on every attempt.
    pub(crate) fn has_measured_window(&self) -> bool {
        if !self.window_ms.is_finite() || self.window_ms <= 0.0 {
            return false;
        }
        // Open-loop dispatches and components can have independent windows.
        // Each recorded adapter job uses one clock for all three fields.
        if self
            .provenance
            .as_ref()
            .is_none_or(|p| p.workload.is_none())
        {
            return true;
        }
        let matches_window = |ms: f64| {
            ms.is_finite()
                && ms > 0.0
                && (self.window_ms - ms).abs() <= 8.0 * f64::EPSILON * self.window_ms
        };
        matches_window(self.wall_ms) && matches_window(self.usage.wall_seconds * 1_000.0)
    }

    /// The process can time out before opening a browser. Zero credit and
    /// absent launch evidence are both required to retain it as a failure.
    pub(crate) fn failed_before_browser_launch(&self) -> bool {
        matches!(self.family.as_str(), "browser" | "rendered")
            && self.failure_before_activity().is_some()
    }

    fn failure_before_activity(&self) -> Option<&TrialWorkload> {
        let proof = self.provenance.as_ref()?;
        let work = proof.workload.as_ref()?;
        ((self.timed_out || self.failed_reason.is_some())
            && self.verified_results == 0
            && self.false_success_count == 0
            && self.rendered_lifetime.is_none()
            && proof.observed_browser_sandbox.is_none()
            && work.adapter_reported_success != Some(true)
            && work.adapter_reported_browser_launch != Some(true)
            && work.traffic.as_ref().is_none_or(|t| {
                t.case_requests == 0
                    && t.total_requests == 0
                    && t.requests_by_host.is_empty()
                    && t.robots_by_host.is_empty()
                    && t.prior_robots_lookups.is_empty()
                    && t.prior_policy_origins.is_empty()
                    && t.peak_inflight.is_none_or(|peak| peak == 0)
                    && t.peak_inflight_by_host.is_empty()
                    && t.first_request_unix_micros.is_none()
                    && t.steady_span_micros.is_none()
            }))
        .then_some(work)
    }

    /// No response cache can be observed if the process failed before
    /// answering or making a request. HTTP requires a witnessed empty log.
    pub(crate) fn unanswered_cold_failure(&self) -> bool {
        self.lifecycle == LifecycleKind::Cold
            && self.surviving_children == 0
            && self.invalidation.is_valid()
            && self.has_measured_window()
            && self.witness_eligibility.is_eligible()
            && self
                .provenance
                .as_ref()
                .is_some_and(|p| p.document_cache_state.is_none())
            && self.failure_before_activity().is_some_and(|work| {
                let family = self.family.as_str();
                let http = crate::types::is_http_scenario(family);
                work.adapter_reported_success.is_none()
                    && work.adapter_reported_browser_launch.is_none()
                    && work.http_client.is_none()
                    && (matches!(family, "browser" | "rendered")
                        || (http && work.traffic.is_some()))
            })
    }

    // A non-timeout exit without a response still fails correctness.
    fn unanswered_cold_timeout(&self) -> bool {
        self.timed_out && self.unanswered_cold_failure()
    }

    pub(crate) fn has_oracle_failure(&self) -> bool {
        !self.oracle_ok && !self.unanswered_cold_timeout()
    }

    pub(crate) fn has_work_mismatch(&self) -> bool {
        !self.same_work_ok && !self.unanswered_cold_timeout()
    }

    /// Returns `true` when the record belongs to a descriptive Proving ground
    /// site-ledger observation pass (`#2439`, `#4883`) that confers no
    /// comparative Standing, measured target, or reference timing.
    #[must_use]
    pub fn is_descriptive_site_ledger(&self) -> bool {
        crate::types::is_descriptive_site_ledger_family(&self.family)
    }

    /// Descriptive trials remain in the ledger without contributing to claims.
    #[must_use]
    pub fn is_descriptive(&self) -> bool {
        self.is_descriptive_site_ledger()
            || self
                .provenance
                .as_ref()
                .is_some_and(|p| p.descriptive_reason.is_some())
            || self
                .key
                .settings_profile
                .as_deref()
                .and_then(crate::types::descriptive_controls)
                .is_some()
    }

    /// Returns `true` when an attached `action_witness` recorded an invalid
    /// observation, plan-count mismatch, forced-dispatch contract violation,
    /// site-contradicted success, or tool failure (`#4791`).
    #[must_use]
    pub fn has_action_witness_failure(&self) -> bool {
        self.action_witness.as_ref().is_some_and(|v| {
            !v.forced_dispatch_contract_ok
                || v.totals.invalid_observation > 0
                || !v.totals.reconciles_to_plan()
                || v.totals.reported_success_contradicted_by_site > 0
                || v.totals.tool_failed > 0
        })
    }

    /// The schedule survives a missing job. Components and independent
    /// open-loop observations can have a measured window without an adapter.
    fn scheduled_adapter(&self) -> bool {
        is_known_scenario(&self.family)
            && (self.is_descriptive()
                || (self.open_loop.is_none()
                    && self.key.task == "primary"
                    && self.key.settings_profile.as_deref()
                        == Some(self.key.guarantee_axis.label())))
    }

    /// Bind observed inputs to the assigned task. A descriptive cold job
    /// needs executable evidence only if the plan assigned that control.
    pub(crate) fn recorded_workload(&self) -> Result<&TrialWorkload, String> {
        let attempt = &self.key.attempt_id;
        let proof = self
            .provenance
            .as_ref()
            .ok_or_else(|| format!("trial {attempt} lacks provenance"))?;
        let job = super::checked_warmups(proof.workload.as_ref())
            .map_err(|detail| format!("trial {attempt} {detail}"))?;
        let size = self
            .key
            .workload_size
            .ok_or_else(|| format!("trial {attempt} lacks a workload size"))?;
        let digest = job.inputs.comparison_digest(
            &self.family,
            size,
            self.key.concurrency,
            self.network_profile,
            self.lifecycle,
            self.key.guarantee_axis,
        );
        if digest != self.key.workload_digest {
            return Err(format!(
                "trial {attempt} workload differs from its pairing digest"
            ));
        }
        let warmups = job.inputs.warmup_iterations;
        if self.scheduled_adapter()
            && !self.is_descriptive()
            && let Some(reason) = super::warmup_exclusion(self.lifecycle, warmups)
        {
            return Err(format!("trial {attempt}: {reason}"));
        }
        if self.lifecycle == LifecycleKind::Cold && warmups != 0 {
            return Err(format!("trial {attempt} assigns warmups to a cold job"));
        }
        if let Some(control) = job.inputs.controls.get(EXECUTABLE_PAGE_CACHE)
            && (self.family != "raw"
                || self.lifecycle != LifecycleKind::Cold
                || control.as_str() != Some(PageCacheMode::Cold.label())
                || !proof.verified_cold_executable_cache())
        {
            return Err(format!(
                "trial {attempt} has invalid executable cache evidence"
            ));
        }
        Ok(job)
    }

    pub(crate) fn delivery_invalidation(&self) -> InvalidationState {
        let job = self.provenance.as_ref().and_then(|p| p.workload.as_ref());
        if self.invalidation.is_valid()
            && (job.is_some() || self.scheduled_adapter())
            && let Err(reason) = self.recorded_workload()
        {
            return InvalidationState::InvalidatedOracle { reason };
        }
        self.invalidation.clone()
    }

    /// Returns `true` when this trial passed preparation, correctness, witness, and teardown
    /// checks without failing or timing out, so its `verified_results` may enter
    /// the verified delivery divisor (`#4789`).
    #[must_use]
    pub fn is_verified_delivery(&self) -> bool {
        self.delivered_results().is_ok_and(|count| count > 0)
    }

    /// A measured failure has zero credit. A preparation or host failure
    /// invalidates the window even when other attempts delivered results.
    pub(crate) fn delivered_results(&self) -> Result<u64, InvalidationState> {
        let state = self.delivery_invalidation();
        if !state.is_valid() {
            return Err(state);
        }
        if !self.timed_out
            && self.same_work_ok
            && self.oracle_ok
            && self.witness_eligibility.is_eligible()
            && !self.has_action_witness_failure()
            && self.failed_reason.is_none()
            && self.false_success_count == 0
            && self.surviving_children == 0
        {
            Ok(self.verified_results)
        } else {
            Ok(0)
        }
    }

    /// Returns `true` when the trial failed, timed out, violated `same_work`,
    /// failed the independent oracle, failed action witness verification, or
    /// leaked surviving child processes.
    ///
    /// Such blocks are never retried (`watch::retried` is deleted) and enter
    /// paired-block inference with worst rank alongside completion rate.
    #[must_use]
    pub fn is_failed_or_disqualified(&self) -> bool {
        !self.is_verified_delivery()
    }
}
