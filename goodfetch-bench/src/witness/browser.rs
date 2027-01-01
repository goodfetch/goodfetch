//! Cross-check browser work at the consumer and the Proving ground.

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_test_support::ReceivedRequests;
use serde_json::Value;
use thiserror::Error;

use super::raw_visit::{
    ExpectedRawGraph, NormalizedIdentity, verify_raw_client_items, verify_raw_server_observations,
};
use crate::adapter::{AdapterTrialOutput, AdapterTrialSpec};
use crate::types::{
    RenderedLifetimeEvidence, RenderedPageEvidence, SandboxCondition, WitnessEligibility,
};

/// Missing site or process evidence cannot establish a contradicted success.
#[derive(Debug, Error)]
pub(crate) enum BrowserEvidenceError {
    #[error("{0}")]
    Unavailable(String),
    /// The document and site witnesses passed under a different browser profile.
    #[error("{0}")]
    IncompatibleProfile(String),
    #[error("{0}")]
    Mismatch(String),
}

impl BrowserEvidenceError {
    pub(crate) fn eligibility(&self) -> WitnessEligibility {
        match self {
            Self::Unavailable(reason) | Self::IncompatibleProfile(reason) => {
                WitnessEligibility::Ineligible {
                    reason: reason.clone(),
                }
            }
            Self::Mismatch(_) => WitnessEligibility::Eligible,
        }
    }
}

/// Only the harness-selected arm can establish an expected profile difference.
/// A Chromium library reporting unknown or disabled confinement still fails.
pub(super) fn known_sandbox_difference(arm: &str, observed: &SandboxCondition) -> bool {
    match (arm, observed) {
        ("lightpanda", SandboxCondition::Incompatible { reason }) => !reason.trim().is_empty(),
        ("camoufox", SandboxCondition::Unknown)
        | ("firecrawl", SandboxCondition::Unknown | SandboxCondition::Disabled) => true,
        _ => false,
    }
}

/// Rendered Firecrawl can also deliver with its fixed viewport or isolated service pages.
pub(crate) fn known_profile_difference(
    arm: &str,
    family: &str,
    observed: &SandboxCondition,
) -> bool {
    known_sandbox_difference(arm, observed)
        || (arm == "firecrawl" && family == "rendered" && observed.is_full())
}

pub(super) fn matches_browser_process(
    page: &RenderedPageEvidence,
    life: &RenderedLifetimeEvidence,
) -> bool {
    page.sandbox.as_ref() == Some(&life.sandbox)
        && page.browser_pid.is_none_or(|pid| {
            life.browser_processes
                .iter()
                .any(|observed| observed.pid == pid)
        })
}

/// Bind version checks to the binary selected by the harness. A different
/// engine used by a diagnostic arm has no requested Chrome build.
pub(crate) fn verify_browser_processes(
    arm: &str,
    lifecycle: crate::competitor::LifecycleKind,
    spec: &AdapterTrialSpec,
    output: &AdapterTrialOutput,
) -> Result<(), BrowserEvidenceError> {
    let Some(life) = &output.rendered_lifetime else {
        return Err(BrowserEvidenceError::Unavailable(
            "missing rendered_lifetime".into(),
        ));
    };
    verify_browser_lifetime(arm, lifecycle, &spec.extra, life)
}

/// Check the same process, engine and version evidence during acquisition and replay.
pub(crate) fn verify_browser_lifetime(
    arm: &str,
    lifecycle: crate::competitor::LifecycleKind,
    controls: &BTreeMap<String, Value>,
    life: &RenderedLifetimeEvidence,
) -> Result<(), BrowserEvidenceError> {
    let expected = super::rendered::expected_lifetime_condition(arm, lifecycle);
    if matches!(arm, "lightpanda" | "camoufox")
        && (life.sandbox.is_full() || life.chrome_version.is_some())
    {
        return Err(BrowserEvidenceError::Mismatch(format!(
            "{arm} reported a Chromium version or full Chromium renderer sandbox"
        )));
    }
    let issues = super::rendered::lifecycle_issues(lifecycle, &[life], expected);
    if !issues.mismatches.is_empty() {
        return Err(BrowserEvidenceError::Mismatch(issues.mismatches.join("; ")));
    }
    if let Some(version) = controls.get(crate::chrome::EXPECTED_CHROME_VERSION_SPEC_KEY) {
        let Some(expected) = version.as_str().filter(|s| !s.trim().is_empty()) else {
            return Err(BrowserEvidenceError::Unavailable(
                "missing expected Chrome version".into(),
            ));
        };
        let observed = life.chrome_version.as_deref().ok_or_else(|| {
            BrowserEvidenceError::Unavailable("missing observed Chrome version".into())
        })?;
        crate::chrome::assert_chrome_version_matches(std::path::Path::new(arm), observed, expected)
            .map_err(BrowserEvidenceError::Mismatch)?;
    }
    if !issues.unavailable.is_empty() {
        return Err(BrowserEvidenceError::Unavailable(
            issues.unavailable.join("; "),
        ));
    }
    Ok(())
}

pub(crate) fn verify_page_load_requests(
    observations: Option<&Value>,
) -> Result<(), BrowserEvidenceError> {
    let server = verify_raw_server_observations(&ExpectedRawGraph::page_load(), observations);
    if let Some(reason) = server.eligibility.reason() {
        return Err(BrowserEvidenceError::Unavailable(reason.to_owned()));
    }
    if !server.ok {
        return Err(BrowserEvidenceError::Mismatch(
            server
                .failure_reason
                .unwrap_or_else(|| "expected /plain and its 150 subresources".to_owned()),
        ));
    }
    Ok(())
}

/// A successful navigation must deliver the requested document, including the
/// text inserted by its first external script when the load event fires.
pub(crate) fn verify_page_load(
    arm: &str,
    spec: &AdapterTrialSpec,
    output: &AdapterTrialOutput,
    observations: Option<&Value>,
) -> Result<(), BrowserEvidenceError> {
    const MARKER: &str = "page-load-ready-plain";
    verify_page_load_requests(observations)?;
    let [item] = output.items.as_slice() else {
        return Err(BrowserEvidenceError::Mismatch(
            "expected exactly one delivered document".to_owned(),
        ));
    };
    // A few browser interfaces do not expose the response code. Zero means
    // unavailable, and requires the same independent 200 proof as every arm.
    if !output.browser_launched
        || output.pages_fetched != 1
        || spec.expected_pages != 1
        || item.url != spec.seed_url
        || !matches!(item.status, 0 | 200)
    {
        return Err(BrowserEvidenceError::Mismatch(
            "missing browser launch or wrong document URL, count or status".to_owned(),
        ));
    }
    let Some(page) = &item.rendered_page else {
        return Err(BrowserEvidenceError::Unavailable(
            "missing delivered viewport and account".into(),
        ));
    };
    let Some(life) = &output.rendered_lifetime else {
        return Err(BrowserEvidenceError::Unavailable(
            "missing rendered_lifetime".into(),
        ));
    };
    let expected = super::rendered::RenderedExpectedContract::from_spec(spec);
    if page.account != expected.expected_account
        || page.viewport != expected.expected_viewport
        || !matches_browser_process(page, life)
    {
        return Err(BrowserEvidenceError::Mismatch(
            "unexpected browser account, viewport, sandbox or process".into(),
        ));
    }
    let text = item
        .main_text
        .as_deref()
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if item.format.as_deref() != Some("text")
        || item.script_marker.as_deref() != Some(MARKER)
        || !text.split_whitespace().any(|token| token == MARKER)
        || !text.contains(
            "This article loads its scripts, style sheets, images and fonts before its load event.",
        )
        || !text.contains("Its text is the same on the page with ads and on the page without.")
    {
        return Err(BrowserEvidenceError::Mismatch(
            "missing page text or load-event marker".to_owned(),
        ));
    }
    if expected.require_sandbox && !life.sandbox.is_full() {
        let detail = format!(
            "{arm} requires full Chromium renderer sandbox for comparison, observed {:?}",
            life.sandbox
        );
        return Err(if known_sandbox_difference(arm, &life.sandbox) {
            BrowserEvidenceError::IncompatibleProfile(detail)
        } else {
            BrowserEvidenceError::Mismatch(detail)
        });
    }
    Ok(())
}

/// Adaptive sampling intentionally repeats visits on the HTTP and browser
/// tiers. Require complete distinct coverage plus evidence of the extra work.
pub(crate) fn verify_adaptive_sampling(
    spec: &AdapterTrialSpec,
    output: &AdapterTrialOutput,
    observations: Option<&Value>,
) -> Result<(), BrowserEvidenceError> {
    verify_adaptive_requests(spec, Some(output), observations)
}

/// Only check launch and client items when there is a delivery to verify.
pub(crate) fn verify_adaptive_requests(
    spec: &AdapterTrialSpec,
    delivery: Option<&AdapterTrialOutput>,
    observations: Option<&Value>,
) -> Result<(), BrowserEvidenceError> {
    let observed = observations
        .filter(|obs| {
            obs.get("unrecorded_requests")
                .is_none_or(|value| value.as_u64() == Some(0))
        })
        .and_then(|obs| ReceivedRequests::read(obs).ok())
        .ok_or_else(|| {
            BrowserEvidenceError::Unavailable(
                "adaptive sampling needs the full request log".to_owned(),
            )
        })?;
    let graph = ExpectedRawGraph::from_spec(
        &spec.scenario,
        &spec.seed_url,
        spec.expected_pages,
        spec.respect_robots,
    )
    .map_err(|error| BrowserEvidenceError::Unavailable(error.to_string()))?;
    if delivery.is_some_and(|output| !output.browser_launched) {
        return Err(BrowserEvidenceError::Mismatch(
            "adapter did not launch a browser for adaptive tier sampling".to_owned(),
        ));
    }
    let mut distinct = BTreeSet::new();
    let mut repeated = false;
    for request in observed.of_the_case() {
        let id = NormalizedIdentity::from_parts(&request.host, &request.target);
        match request.status {
            Some(200) if graph.expected_200.contains(&id) => repeated |= !distinct.insert(id),
            Some(301) if graph.redirect_aliases.contains_key(&id) => {}
            _ => {
                return Err(BrowserEvidenceError::Mismatch(format!(
                    "unexpected adaptive request {}{} ({:?})",
                    request.host, request.target, request.status
                )));
            }
        }
    }
    if !repeated || distinct != graph.expected_200 {
        return Err(BrowserEvidenceError::Mismatch(
            "expected full adaptive HTTP+browser coverage with total > distinct".to_owned(),
        ));
    }
    let Some(output) = delivery else {
        return Ok(());
    };
    let client = verify_raw_client_items(&graph, &output.items, output.pages_fetched, true);
    if !client.ok {
        return Err(BrowserEvidenceError::Mismatch(
            client
                .failure_reason
                .unwrap_or_else(|| "incomplete adaptive delivery".to_owned()),
        ));
    }
    Ok(())
}
