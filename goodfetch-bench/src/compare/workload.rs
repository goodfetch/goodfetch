//! Canonical comparison inputs and independently observed site activity.

use std::collections::BTreeMap;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{AdapterTrialExecution, AdapterTrialSpec, CompareRequest, LifecycleKind};
use crate::types::{JobInputs, TrialWorkload};
use crate::witness::raw_visit::NormalizedIdentity;
use crate::witness::traffic::site_traffic;

fn normalized_target(spec: &AdapterTrialSpec) -> String {
    NormalizedIdentity::parse_url(&spec.seed_url)
        .map_or_else(|_| spec.seed_url.clone(), |id| id.display_key())
}

pub(crate) fn shared_controls(spec: &AdapterTrialSpec) -> BTreeMap<String, Value> {
    [
        "action_timeout_ms",
        "force",
        "guard_mode",
        "plan",
        "format",
        "extraction_method",
        "extraction_format",
        "identity_profile",
        "fixture_dns_verified",
        super::cache::CONTROL,
        "require_sandbox",
        "viewport",
        crate::chrome::EXPECTED_CHROME_VERSION_SPEC_KEY,
        crate::witness::antibot_w8::W8_PLAN_SPEC_KEY,
    ]
    .into_iter()
    .filter_map(|key| {
        spec.extra
            .get(key)
            .map(|value| (key.to_owned(), value.clone()))
    })
    .collect()
}

impl JobInputs {
    fn planned(req: &CompareRequest, spec: &AdapterTrialSpec) -> Self {
        Self {
            requested_pages: req.pages,
            requested_concurrency: req.concurrency,
            seed: req.seed,
            warmup_iterations: if req.lifecycle == LifecycleKind::Warm {
                req.warmup_iterations
            } else {
                0
            },
            target: normalized_target(spec),
            timeout_ms: spec.timeout_ms,
            respect_robots: spec.respect_robots,
            render_js: spec.render_js,
            extract_main_content: spec.extract_main_content,
            controls: shared_controls(spec),
        }
    }

    /// Canonical input digest shared by registration, execution and offline
    /// replay. Observed outcomes and deployment-specific paths are excluded.
    #[must_use]
    pub fn comparison_digest(
        &self,
        family: &str,
        workload_size: u64,
        concurrency: u32,
        network: crate::types::NetworkLatencyProfile,
        lifecycle: LifecycleKind,
        guarantee: crate::competitor::GuaranteeAxis,
    ) -> String {
        let contract = serde_json::json!({
            "family": family,
            "inputs": self,
            "workload_size": workload_size,
            "concurrency": concurrency,
            "network": network,
            "lifecycle": lifecycle,
            "guarantee": guarantee,
        });
        format!("{:x}", Sha256::digest(contract.to_string().as_bytes()))
    }
}

pub(super) fn digest(
    req: &CompareRequest,
    spec: &AdapterTrialSpec,
    lifecycle: LifecycleKind,
) -> String {
    JobInputs::planned(req, spec).comparison_digest(
        &spec.scenario,
        spec.expected_pages,
        spec.concurrency,
        req.network_profile,
        lifecycle,
        spec.guarantee_axis,
    )
}

pub(super) fn capture(
    req: &CompareRequest,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    evidence: super::TrialEvidence<'_>,
) -> TrialWorkload {
    let traffic = evidence
        .observations
        .and_then(|obs| site_traffic(obs, evidence.previous_policies));
    TrialWorkload {
        launch_unix_micros: exec.launch_unix_micros,
        verified_warmups: evidence.verified_warmups,
        service_options: exec
            .output
            .as_ref()
            .and_then(|output| output.container_pod.as_ref())
            .map(|pod| pod.effective_options.clone())
            .unwrap_or_default(),
        traffic,
        adapter_reported_success: exec.output.as_ref().map(|output| output.ok),
        adapter_reported_browser_launch: exec.output.as_ref().map(|output| output.browser_launched),
        inputs: JobInputs::planned(req, spec),
    }
}

/// Check the actual workload against the digest paired with the pre-run plan.
pub(crate) fn verify_recorded(
    trial: &crate::trial_schema::Layer3TrialRecord,
) -> Result<&TrialWorkload, String> {
    let proof = trial
        .provenance
        .as_ref()
        .ok_or_else(|| format!("trial {} lacks provenance", trial.key.attempt_id))?;
    let workload = proof
        .workload
        .as_ref()
        .ok_or_else(|| format!("trial {} lacks workload evidence", trial.key.attempt_id))?;
    let size = trial
        .key
        .workload_size
        .ok_or_else(|| format!("trial {} lacks a workload size", trial.key.attempt_id))?;
    let digest = workload.inputs.comparison_digest(
        &trial.family,
        size,
        trial.key.concurrency,
        trial.network_profile,
        trial.lifecycle,
        trial.key.guarantee_axis,
    );
    if digest != trial.key.workload_digest {
        return Err(format!(
            "trial {} workload differs from its pairing digest",
            trial.key.attempt_id
        ));
    }
    // Confirmatory direct crawls and targets use the shipped Linux host.
    // Replaying them on another OS must enforce the same cache contract.
    let control = workload.inputs.controls.get(super::cache::CONTROL);
    if trial.family == "raw" && trial.lifecycle == LifecycleKind::Cold {
        if control.and_then(Value::as_str) != Some(crate::types::PageCacheMode::Cold.label())
            || !super::cache::verified_cold(proof)
        {
            return Err(format!(
                "trial {} lacks direct cold executable cache evidence",
                trial.key.attempt_id
            ));
        }
    } else if control.is_some() {
        return Err(format!(
            "trial {} unexpectedly requests executable conditioning",
            trial.key.attempt_id
        ));
    }
    Ok(workload)
}
