//! Replay the registered workload and its independent delivery evidence.

use std::collections::BTreeMap;
use std::path::Path;

use crate::chrome::{EXPECTED_CHROME_VERSION_SPEC_KEY, assert_chrome_version_matches};
use crate::trial_schema::Layer3TrialRecord;
use crate::types::{SessionReuseScope, TrialWorkload};
use crate::witness::raw_visit::NormalizedIdentity;
use crate::witness::rendered::{expected_lifetime_condition, verify_lifecycle_sequence};
use crate::witness::traffic::{HttpJob, confirms_job};

pub(super) fn validate_task(row: &Layer3TrialRecord, work: &TrialWorkload) -> Result<(), String> {
    if work.inputs.warmup_iterations != work.verified_warmups
        || (row.lifecycle == crate::competitor::LifecycleKind::Cold && work.verified_warmups != 0)
    {
        return Err("unverified or incompatible warmup jobs".to_owned());
    }
    let (url, size, robots, render, extract) =
        crate::validate::smoke_spec_defaults(&row.family, 80, work.inputs.requested_pages, 0);
    let target = NormalizedIdentity::parse_url(&url)?.display_key();
    if extract {
        let control = |key: &str| {
            work.inputs
                .controls
                .get(key)
                .and_then(serde_json::Value::as_str)
        };
        if control("extraction_method") != Some(crate::validate::ARTICLE_FIELDS)
            || control("format") != Some(crate::witness::snapshot::ExtractionFormat::Text.label())
            || work.inputs.controls.contains_key("extraction_format")
        {
            return Err("extraction requires the known article selectors and plain text".into());
        }
    }
    if work.inputs.requested_pages == 0
        || work.inputs.timeout_ms == 0
        || work.inputs.target != target
        || (row.network_profile.is_shaped()
            && work
                .inputs
                .controls
                .get("fixture_dns_verified")
                .and_then(serde_json::Value::as_bool)
                != Some(true))
        || row.key.workload_size != Some(size)
        || work.inputs.respect_robots != robots
        || work.inputs.render_js != render
        || work.inputs.extract_main_content != extract
    {
        return Err("settings differ from the registered site task".into());
    }
    if !row.has_measured_window() {
        return Err("adapter window, wall time and process duration disagree".to_owned());
    }
    if row.false_success_count > 0 && row.verified_results >= size {
        return Err("a false success contradicts full delivery".to_owned());
    }
    if render && !row.failed_before_browser_launch() {
        verify_browser(row, work)?;
    }
    if crate::types::is_http_scenario(&row.family) {
        let client = work.http_client.as_deref();
        let job = HttpJob {
            pages: size,
            concurrency: row.key.concurrency,
            timeout_ms: work.inputs.timeout_ms,
            respect_robots: robots,
            guarantee: row.key.guarantee_axis,
        };
        if client.and_then(|c| c.settings.document_cache)
            != row.provenance.as_ref().and_then(|p| p.document_cache_state)
        {
            return Err("HTTP response cache disclosures disagree".into());
        }
        if (row.witness_eligibility.is_eligible() || row.verified_results > 0)
            && let Some(reason) = job.discrepancy(client, row.is_verified_delivery())
        {
            return Err(reason.to_owned());
        }
    } else if work.http_client.is_some() {
        return Err("native HTTP client settings on a non-HTTP job".into());
    }
    // A genuine failed attempt counts against reliability even when no
    // response reached the adapter. It cannot contribute verified results.
    if !row.is_verified_delivery() {
        return Ok(());
    }
    if work.adapter_reported_success != Some(true) {
        return Err("verified delivery requires a successful adapter result".into());
    }
    if work.adapter_reported_browser_launch != Some(render) {
        return Err("adapter browser launch disclosure differs from the planned task".into());
    }
    if row.verified_results != size {
        return Err("verified count differs from the planned task".into());
    }
    let traffic = work
        .traffic
        .as_ref()
        .ok_or("verified delivery lacks site traffic")?;
    if !confirms_job(traffic, &row.family, size, &target) {
        return Err("site traffic differs from the delivered work".into());
    }
    if !render && row.rendered_lifetime.is_some() {
        return Err("browser lifetime on an HTTP-only task".into());
    }
    Ok(())
}

fn verify_browser(row: &Layer3TrialRecord, work: &TrialWorkload) -> Result<(), String> {
    let life = row
        .rendered_lifetime
        .as_ref()
        .ok_or("missing browser lifetime")?;
    let proof = row.provenance.as_ref().ok_or("missing provenance")?;
    if proof.requested_executable_cache != Some(life.requested_page_cache) {
        return Err("browser page cache and provenance disagree".into());
    }
    if !life.sandbox.is_full()
        || proof.observed_browser_sandbox.as_ref() != Some(&life.sandbox)
        || proof.expected_browser_sandbox.as_ref() != Some(&life.sandbox)
    {
        return Err("browser lifetime and sandbox evidence disagree".into());
    }
    if row.family == "rendered"
        && (life.session_reuse != SessionReuseScope::SharedWithinJob
            || !life.lending_isolation.is_preserved()
            || work
                .inputs
                .controls
                .get("identity_profile")
                .and_then(serde_json::Value::as_str)
                != Some("shared_public_identity"))
    {
        return Err("rendered lifetime does not establish a shared public context".into());
    }
    if row.family == "rendered" {
        crate::witness::rendered::verify_rendered_identity_settings(
            &row.key.arm,
            life,
            crate::types::RenderedIdentityProfile::SharedPublicIdentity,
            row.key.concurrency,
            true,
        )?;
    }
    let expected = work
        .inputs
        .controls
        .get(EXPECTED_CHROME_VERSION_SPEC_KEY)
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or("missing planned Chrome version")?;
    let observed = life
        .chrome_version
        .as_deref()
        .ok_or("missing observed Chrome version")?;
    assert_chrome_version_matches(Path::new(&row.key.arm), observed, expected)
}

pub(super) fn validate_browser_sequences(trials: &[Layer3TrialRecord]) -> Result<(), String> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for row in trials {
        if row.is_active()
            && !row.is_descriptive()
            && matches!(row.family.as_str(), "browser" | "rendered")
            && let Some(life) = &row.rendered_lifetime
        {
            let key = &row.key;
            groups
                .entry((
                    &key.campaign,
                    &key.host_id,
                    key.arm.as_str(),
                    &key.allocator,
                    &key.workload_digest,
                    key.compile_axis,
                    row.lifecycle,
                    row.redo_generation,
                ))
                .or_default()
                .push(life);
        }
    }
    for ((_, _, arm, _, _, _, lifecycle, _), jobs) in groups {
        let base = arm.strip_suffix("@previous").unwrap_or(arm);
        let scope = expected_lifetime_condition(base, lifecycle);
        let verdict = verify_lifecycle_sequence(lifecycle, &jobs, scope);
        if !verdict.ok {
            return Err(format!(
                "{arm} lifetime evidence: {}",
                verdict.violations.join(", ")
            ));
        }
    }
    Ok(())
}
