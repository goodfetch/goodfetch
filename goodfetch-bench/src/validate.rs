//! Automated competitor conformance validator (`just bench validate <name>`,
//! spec #4144, ticket #4172).
//!
//! Validates a competitor's `competitor.toml` manifest, builds the adapter,
//! launches a local Proving ground, runs smoke trials across every
//! `supported = true` scenario and every declared lifecycle (`cold`/`warm`) with
//! per-attempt `POST /observations/reset`, and independently verifies:
//!
//! 1. `same_work` (adapter-reported items and Proving ground `GET /observations`),
//! 2. Independent server-side oracle (actual HTTP 200 responses, article answers),
//! 3. Declared guarantees (`robots.txt` respected & zero `/private` hits on
//!    `polite`, zero browser launches on HTTP-only scenarios, extraction accuracy),
//! 4. Zero surviving child processes (`surviving_children == 0`) on exit.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

use goodfetch_protocol::settings::BROWSERS_PATH_VARIABLE;
use goodfetch_test_support::{ArticleAnswers, ROUTES, ReceivedRequests};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapter::{
    AdapterError, AdapterTrialExecution, AdapterTrialSpec, WarmAdapterSession, build_competitor,
    run_cold_trial,
};
use crate::backend::HostBackend;
use crate::collie_actions::{
    COLLIE_ACTION_TIMEOUT_MS, CollieGuardMode, collie_smoke_actionability_tasks,
    verify_collie_same_work,
};
use crate::competitor::{
    CompileAxis, DeclaredGuarantee, GuaranteeAxis, LifecycleKind, LoadedCompetitor, ManifestError,
    ScenarioCapability, default_registry_dir, default_scaffolds_dir, default_workspace_root,
    load_competitor_dir, resolve_competitor,
};
use crate::proving_ground::ProvingGroundHandle;
use crate::schema::MicroError;
use crate::session::native_backend;
use crate::types::{PageCacheMode, RunTermination};

/// Schema version stamped on `goodfetch-bench validate` JSON reports.
pub const VALIDATE_REPORT_SCHEMA_VERSION: &str = "goodfetch-bench.validate.v1";

/// Deterministic Proving ground seed for `just bench validate` smoke trials.
pub const VALIDATE_PROVING_GROUND_SEED: u64 = 4172;

/// Request parameters for [`validate_competitor`].
#[derive(Clone, Debug)]
pub struct ValidateRequest {
    /// Competitor slug (or scaffold ecosystem name) to resolve in registry/scaffolds.
    pub target: String,
    /// Optional explicit directory containing `competitor.toml` (overrides `target` lookup).
    pub explicit_dir: Option<PathBuf>,
    /// Optional registry directory override.
    pub registry_dir: Option<PathBuf>,
    /// Optional scaffolds directory override.
    pub scaffolds_dir: Option<PathBuf>,
    /// Optional workspace root override.
    pub workspace_root: Option<PathBuf>,
    /// Number of smoke pages per crawl scenario (default: `5`).
    pub smoke_pages: u64,
    /// Per-trial wall-clock timeout (default: `30s`).
    pub trial_timeout: Duration,
    /// Build timeout (default: `180s`).
    pub build_timeout: Duration,
    /// Compile axis profile to validate (default: `Base`).
    pub compile_axis: CompileAxis,
    /// Guarantee axis profile to validate (default: `Matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Optional explicit `goodfetch-proving-ground` binary path.
    pub proving_ground_bin: Option<PathBuf>,
    /// Optional filter restricting validation to a single scenario name.
    pub scenario_filter: Option<String>,
    /// Optional explicit Browser cache root forwarded to adapter subprocesses as
    /// `GOODFETCH_BROWSERS_PATH` (overrides any ambient host cache path).
    pub browsers_path: Option<PathBuf>,
}

impl ValidateRequest {
    /// Creates a default validation request for `target`.
    #[must_use]
    pub fn for_target(target: impl Into<String>) -> Self {
        Self {
            target: target.into(),
            explicit_dir: None,
            registry_dir: None,
            scaffolds_dir: None,
            workspace_root: None,
            smoke_pages: 5,
            trial_timeout: Duration::from_secs(30),
            build_timeout: Duration::from_secs(180),
            compile_axis: CompileAxis::Base,
            guarantee_axis: GuaranteeAxis::Matched,
            proving_ground_bin: None,
            scenario_filter: None,
            browsers_path: None,
        }
    }
}

/// Verification result for one `(scenario, lifecycle)` smoke check.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "JSON schema exposes four independent pass/fail validation flags per scenario"
)]
pub struct ValidateScenarioReport {
    /// Scenario name (for example `raw`, `polite`, `extraction`).
    pub scenario: String,
    /// Lifecycle exercised (`cold` or `warm`).
    pub lifecycle: LifecycleKind,
    /// Overall pass/fail for this `(scenario, lifecycle)` cell.
    pub passed: bool,
    /// Whether `same_work` (distinct pages fetched == expected) passed.
    pub same_work_ok: bool,
    /// Whether the independent Proving ground oracle confirmed the work.
    pub oracle_ok: bool,
    /// Whether all declared behavioral guarantees passed.
    pub guarantees_ok: bool,
    /// Surviving child process count after teardown (`0` required).
    pub surviving_children: u32,
    /// Distinct page count reported by the adapter.
    pub adapter_pages: u64,
    /// Successful HTTP 200 page count independently observed by the Proving ground.
    pub observed_pages: u64,
    /// Detailed failure violations (empty when `passed == true`).
    pub violations: Vec<String>,
}

/// Complete conformance report emitted by `goodfetch-bench validate`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ValidateReport {
    /// Report schema version.
    pub schema_version: String,
    /// Competitor slug.
    pub competitor: String,
    /// Competitor display name.
    pub display_name: String,
    /// Ecosystem (`rust`, `node`, `python`, `go`, `http`).
    pub ecosystem: String,
    /// Pinned competitor version.
    pub version: String,
    /// Whether `competitor.toml` passed static schema validation.
    pub manifest_ok: bool,
    /// Whether the adapter build step succeeded.
    pub build_ok: bool,
    /// Whether every check passed (`true` -> CLI exit 0).
    pub passed: bool,
    /// Top-level manifest/build/environment violations.
    pub violations: Vec<String>,
    /// Per `(scenario, lifecycle)` smoke-trial results.
    pub scenarios: Vec<ValidateScenarioReport>,
}

/// Validates a competitor manifest, builds it, and runs smoke trials against a
/// local Proving ground using the native [`HostBackend`].
///
/// # Errors
///
/// Returns [`MicroError`] only on fatal harness/Proving-ground infrastructure failure;
/// competitor contract failures are captured in [`ValidateReport`] with `passed = false`.
pub fn validate_competitor(req: &ValidateRequest) -> Result<ValidateReport, MicroError> {
    let backend = native_backend();
    validate_competitor_with_backend(req, backend.as_ref())
}

/// Validates a competitor using an injected [`HostBackend`].
///
/// # Errors
///
/// Returns [`MicroError`] on fatal Proving ground startup/reset failure.
pub fn validate_competitor_with_backend(
    req: &ValidateRequest,
    backend: &dyn HostBackend,
) -> Result<ValidateReport, MicroError> {
    let competitor = match resolve_request_competitor(req) {
        Ok(c) => c,
        Err(err) => return Ok(manifest_error_report(&req.target, &err)),
    };
    let Some(mut profile) = competitor
        .manifest
        .profiles
        .get(req.compile_axis, req.guarantee_axis)
        .cloned()
    else {
        return Ok(failed_stage_report(
            &competitor,
            format!(
                "profile `{}-{}` is not defined in competitor.toml",
                req.compile_axis.label(),
                req.guarantee_axis.label()
            ),
        ));
    };
    if let Err(err) = build_competitor(&competitor, &profile, req.build_timeout) {
        return Ok(failed_stage_report(&competitor, err.to_string()));
    }
    if let Some(browsers_path) = &req.browsers_path {
        profile.env.insert(
            BROWSERS_PATH_VARIABLE.to_owned(),
            browsers_path.to_string_lossy().into_owned(),
        );
    }

    let pg = ProvingGroundHandle::start(
        VALIDATE_PROVING_GROUND_SEED,
        req.proving_ground_bin.as_deref(),
    )?;
    let supported_scenarios =
        collect_supported_scenarios(&competitor, req.scenario_filter.as_deref());
    let mut violations = Vec::new();
    if supported_scenarios.is_empty() {
        violations.push("no supported scenarios matched for validation".to_owned());
    }

    let mut scenario_reports = Vec::new();
    if competitor
        .manifest
        .lifecycles
        .contains(&LifecycleKind::Cold)
    {
        run_cold_validation(
            req,
            backend,
            &competitor,
            &profile,
            &pg,
            &supported_scenarios,
            &mut scenario_reports,
        )?;
    }
    if competitor
        .manifest
        .lifecycles
        .contains(&LifecycleKind::Warm)
        && !supported_scenarios.is_empty()
    {
        run_warm_validation(
            backend,
            req,
            &competitor,
            &profile,
            &pg,
            &supported_scenarios,
            &mut scenario_reports,
            &mut violations,
        )?;
    }

    let passed = violations.is_empty()
        && !scenario_reports.is_empty()
        && scenario_reports.iter().all(|r| r.passed);

    Ok(ValidateReport {
        schema_version: VALIDATE_REPORT_SCHEMA_VERSION.to_owned(),
        competitor: competitor.manifest.name,
        display_name: competitor.manifest.display_name,
        ecosystem: competitor.manifest.ecosystem.label().to_owned(),
        version: competitor.manifest.version,
        manifest_ok: true,
        build_ok: true,
        passed,
        violations,
        scenarios: scenario_reports,
    })
}

fn resolve_request_competitor(req: &ValidateRequest) -> Result<LoadedCompetitor, ManifestError> {
    let workspace_root = req
        .workspace_root
        .clone()
        .unwrap_or_else(default_workspace_root);
    let registry_dir = req
        .registry_dir
        .clone()
        .unwrap_or_else(|| default_registry_dir(&workspace_root));
    let scaffolds_dir = req
        .scaffolds_dir
        .clone()
        .unwrap_or_else(|| default_scaffolds_dir(&workspace_root));
    match &req.explicit_dir {
        Some(dir) => load_competitor_dir(dir, &workspace_root),
        None => resolve_competitor(&req.target, &registry_dir, &scaffolds_dir, &workspace_root),
    }
}

fn collect_supported_scenarios(
    competitor: &LoadedCompetitor,
    filter: Option<&str>,
) -> Vec<(String, ScenarioCapability)> {
    competitor
        .manifest
        .scenarios
        .iter()
        .filter(|(name, cap)| cap.supported && filter.is_none_or(|f| f == name.as_str()))
        .map(|(name, cap)| (name.clone(), cap.clone()))
        .collect()
}

fn failed_stage_report(competitor: &LoadedCompetitor, violation: String) -> ValidateReport {
    ValidateReport {
        schema_version: VALIDATE_REPORT_SCHEMA_VERSION.to_owned(),
        competitor: competitor.manifest.name.clone(),
        display_name: competitor.manifest.display_name.clone(),
        ecosystem: competitor.manifest.ecosystem.label().to_owned(),
        version: competitor.manifest.version.clone(),
        manifest_ok: true,
        build_ok: false,
        passed: false,
        violations: vec![violation],
        scenarios: Vec::new(),
    }
}

fn run_cold_validation(
    req: &ValidateRequest,
    backend: &dyn HostBackend,
    competitor: &LoadedCompetitor,
    profile: &crate::competitor::ProfileMapping,
    pg: &ProvingGroundHandle,
    supported_scenarios: &[(String, ScenarioCapability)],
    scenario_reports: &mut Vec<ValidateScenarioReport>,
) -> Result<(), MicroError> {
    for (scenario_name, cap) in supported_scenarios {
        pg.reset_observations()?;
        let spec = build_smoke_spec(
            scenario_name,
            pg,
            req.smoke_pages,
            req.compile_axis,
            req.guarantee_axis,
            req.trial_timeout,
        );
        let exec = match run_cold_trial(
            backend,
            competitor,
            profile,
            &spec,
            PageCacheMode::Unchanged,
            &[],
        ) {
            Ok(e) => e,
            Err(err) => {
                scenario_reports.push(execution_error_report(
                    scenario_name,
                    LifecycleKind::Cold,
                    &err,
                ));
                continue;
            }
        };
        let obs = pg.observations()?;
        scenario_reports.push(evaluate_smoke_trial(
            &competitor.manifest.name,
            scenario_name,
            cap,
            &spec,
            &exec,
            &obs,
            pg,
        ));
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "warm validation threads backend, request, competitor, profile, proving ground, and output accumulators"
)]
fn run_warm_validation(
    backend: &dyn HostBackend,
    req: &ValidateRequest,
    competitor: &LoadedCompetitor,
    profile: &crate::competitor::ProfileMapping,
    pg: &ProvingGroundHandle,
    supported_scenarios: &[(String, ScenarioCapability)],
    scenario_reports: &mut Vec<ValidateScenarioReport>,
    violations: &mut Vec<String>,
) -> Result<(), MicroError> {
    match WarmAdapterSession::start(
        backend,
        competitor,
        profile,
        &[],
        PageCacheMode::Unchanged,
        req.trial_timeout,
    ) {
        Ok(mut session) => {
            for (idx, (scenario_name, cap)) in supported_scenarios.iter().enumerate() {
                pg.reset_observations()?;
                let spec = build_smoke_spec(
                    scenario_name,
                    pg,
                    req.smoke_pages,
                    req.compile_axis,
                    req.guarantee_axis,
                    req.trial_timeout,
                );
                let attempt_id = format!("validate-{scenario_name}-{idx}");
                match session.run_trial(&attempt_id, &spec) {
                    Ok(exec) => {
                        let obs = pg.observations()?;
                        scenario_reports.push(evaluate_smoke_trial(
                            &competitor.manifest.name,
                            scenario_name,
                            cap,
                            &spec,
                            &exec,
                            &obs,
                            pg,
                        ));
                    }
                    Err(err) => {
                        scenario_reports.push(execution_error_report(
                            scenario_name,
                            LifecycleKind::Warm,
                            &err,
                        ));
                    }
                }
            }
            let warm_survivors = session.close();
            if warm_survivors > 0 {
                violations.push(format!(
                    "warm session left {warm_survivors} surviving child process(es) after quit"
                ));
            }
        }
        Err(err) => {
            for (scenario_name, _) in supported_scenarios {
                scenario_reports.push(execution_error_report(
                    scenario_name,
                    LifecycleKind::Warm,
                    &err,
                ));
            }
        }
    }
    Ok(())
}

/// Builds the canonical smoke [`AdapterTrialSpec`] for a Layer 3 scenario name
/// against the local Proving ground.
#[must_use]
pub fn build_smoke_spec(
    scenario: &str,
    pg: &ProvingGroundHandle,
    smoke_pages: u64,
    compile_axis: CompileAxis,
    guarantee_axis: GuaranteeAxis,
    timeout: Duration,
) -> AdapterTrialSpec {
    let pages = smoke_pages.max(1);
    let port = pg.address().port();
    let (seed_url, expected_pages, respect_robots, render_js, extract_main_content) = match scenario
    {
        "polite" => (
            format!("http://polite-1.localhost:{port}/sites/{pages}/1"),
            pages,
            true,
            false,
            false,
        ),
        "rendered" => (
            format!("http://rendered.localhost:{port}/sites/{pages}/1"),
            pages,
            false,
            true,
            false,
        ),
        "extraction" => (
            format!("http://article.localhost:{port}/sites/{pages}/1"),
            pages,
            false,
            false,
            true,
        ),
        "browser" => (
            format!("http://page-load.test:{port}/plain"),
            1,
            false,
            true,
            false,
        ),
        "collie" => (
            format!("http://1.actionability.test:{port}/"),
            collie_smoke_actionability_tasks().len() as u64,
            false,
            true,
            false,
        ),
        _ => (
            format!("http://realistic.localhost:{port}/sites/{pages}/1"),
            pages,
            false,
            false,
            false,
        ),
    };

    let mut extra = BTreeMap::new();
    if let Some(dns_addr) = pg.dns_address() {
        extra.insert("dns_server".to_owned(), Value::String(dns_addr.to_string()));
    }
    if let Some(link) = pg.network_link()
        && link.profile.is_shaped()
    {
        extra.insert(
            "network_profile".to_owned(),
            Value::String(link.profile.proving_ground_arg().to_owned()),
        );
        if let Some(mtu) = link.mtu {
            extra.insert("mtu".to_owned(), serde_json::json!(mtu));
        }
    }
    if scenario == "collie" {
        let tasks = collie_smoke_actionability_tasks();
        extra.insert(
            "guard_mode".to_owned(),
            Value::String(CollieGuardMode::GuardOn.label().to_owned()),
        );
        extra.insert("force".to_owned(), Value::Bool(false));
        extra.insert(
            "action_timeout_ms".to_owned(),
            serde_json::json!(COLLIE_ACTION_TIMEOUT_MS),
        );
        if let Ok(plan_json) = serde_json::to_value(&tasks) {
            extra.insert("plan".to_owned(), plan_json);
        }
    }

    AdapterTrialSpec {
        scenario: scenario.to_owned(),
        seed_url,
        proving_ground_addr: pg.address().to_string(),
        expected_pages,
        concurrency: 4,
        compile_axis,
        guarantee_axis,
        profile_name: format!("{}-{}", compile_axis.label(), guarantee_axis.label()),
        respect_robots,
        render_js,
        extract_main_content,
        timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(30_000),
        extra,
    }
}

fn evaluate_smoke_trial(
    competitor_name: &str,
    scenario: &str,
    cap: &ScenarioCapability,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    observations: &Value,
    pg: &ProvingGroundHandle,
) -> ValidateScenarioReport {
    let mut violations = Vec::new();
    let mut same_work_ok = false;
    let mut oracle_ok = false;

    if exec.surviving_children > 0 {
        violations.push(format!(
            "left {} surviving child process(es)",
            exec.surviving_children
        ));
    }

    match exec.termination {
        RunTermination::Exited { code: Some(0) } => {}
        other => violations.push(format!("non-zero or abnormal termination: {other:?}")),
    }

    if let Some(diag) = &exec.diagnostic {
        violations.push(diag.clone());
    }

    let adapter_pages = if let Some(output) = &exec.output {
        if !output.ok {
            violations.push(format!(
                "adapter reported ok=false: {}",
                output.error.as_deref().unwrap_or("unspecified error")
            ));
        }
        let distinct_urls: BTreeSet<&str> = output
            .items
            .iter()
            .filter(|i| i.status == 200)
            .map(|i| i.url.as_str())
            .collect();
        let reported = (distinct_urls.len() as u64).max(output.pages_fetched);
        if scenario == "collie" {
            same_work_ok = check_collie_smoke_same_work(
                competitor_name,
                spec.expected_pages,
                output.collie_actions.as_ref(),
                &mut violations,
            );
        } else if reported >= spec.expected_pages {
            same_work_ok = true;
        } else {
            violations.push(format!(
                "same_work shortfall: adapter reported {reported} pages, expected >= {}",
                spec.expected_pages
            ));
        }
        reported
    } else {
        0
    };

    let observed_requests = ReceivedRequests::read(observations).ok();
    let observed_pages = if let Some(ref received) = observed_requests {
        let mut distinct_targets = BTreeSet::new();
        for req in received.of_the_case() {
            if req.status == Some(200) && matches_scenario_host(scenario, &req.host, &req.target) {
                distinct_targets.insert((req.host.as_str(), req.target.as_str()));
            }
        }
        let count = distinct_targets.len() as u64;
        if count >= spec.expected_pages {
            oracle_ok = true;
        } else {
            violations.push(format!(
                "independent Proving ground oracle observed {count} matching 200 pages, expected >= {}",
                spec.expected_pages
            ));
        }
        count
    } else {
        violations.push("failed to decode Proving ground `GET /observations` requests".to_owned());
        0
    };

    let guarantees_ok = check_guarantees(
        scenario,
        cap,
        spec,
        exec,
        observed_requests.as_ref(),
        pg,
        &mut violations,
    );

    let passed = violations.is_empty()
        && same_work_ok
        && oracle_ok
        && guarantees_ok
        && exec.surviving_children == 0;

    ValidateScenarioReport {
        scenario: scenario.to_owned(),
        lifecycle: exec.lifecycle,
        passed,
        same_work_ok,
        oracle_ok,
        guarantees_ok,
        surviving_children: exec.surviving_children,
        adapter_pages,
        observed_pages,
        violations,
    }
}

fn check_collie_smoke_same_work(
    competitor_name: &str,
    expected_pages: u64,
    collie_actions: Option<&crate::collie_actions::CollieActionSummary>,
    violations: &mut Vec<String>,
) -> bool {
    let expected_mode = if matches!(competitor_name, "collie" | "playwright") {
        CollieGuardMode::GuardOn
    } else {
        CollieGuardMode::GuardOff
    };
    let Some(summary) = collie_actions else {
        violations
            .push("collie scenario output omitted required `collie_actions` summary".to_owned());
        return false;
    };
    let verdict = verify_collie_same_work(competitor_name, expected_mode, expected_pages, summary);
    if let Some(reason) = verdict.reason {
        violations.push(reason);
    }
    verdict.ok
}

fn check_guarantees(
    scenario: &str,
    cap: &ScenarioCapability,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    observed_requests: Option<&ReceivedRequests>,
    pg: &ProvingGroundHandle,
    violations: &mut Vec<String>,
) -> bool {
    let mut guarantees_ok = true;

    let must_check_robots = scenario == "polite"
        || cap
            .guarantees
            .contains(&DeclaredGuarantee::RespectsRobotsTxt);
    if must_check_robots && let Some(received) = observed_requests {
        let saw_robots = received
            .every()
            .any(|r| r.target == "/robots.txt" && r.status == Some(200));
        let saw_private = received
            .of_the_case()
            .any(|r| r.target.ends_with("/private"));
        if !saw_robots {
            guarantees_ok = false;
            violations.push(
                "polite guarantee failed: Proving ground saw no `/robots.txt` fetch".to_owned(),
            );
        }
        if saw_private {
            guarantees_ok = false;
            violations.push(
                "polite guarantee failed: Proving ground observed disallowed `/private` fetch"
                    .to_owned(),
            );
        }
    }

    let must_avoid_browser = matches!(
        scenario,
        "raw" | "polite" | "realistic" | "handled" | "extraction"
    ) || cap.guarantees.contains(&DeclaredGuarantee::NoBrowserOnHttp);
    if must_avoid_browser
        && exec
            .output
            .as_ref()
            .is_some_and(|output| output.browser_launched)
    {
        guarantees_ok = false;
        violations.push(format!(
            "HTTP guarantee failed: adapter launched a browser on static scenario `{scenario}`"
        ));
    }

    let must_check_extraction = scenario == "extraction"
        || cap
            .guarantees
            .contains(&DeclaredGuarantee::ExtractsMainContent);
    if must_check_extraction && let Some(output) = &exec.output {
        match pg.get_json::<ArticleAnswers>(&format!(
            "{}/{}",
            ROUTES.article_answers, spec.expected_pages
        )) {
            Ok(answers) => {
                let matched_titles = answers
                    .pages
                    .iter()
                    .filter(|answer| {
                        output.items.iter().any(|item| {
                            item.url.ends_with(&answer.path)
                                && item
                                    .title
                                    .as_deref()
                                    .is_some_and(|t| t.contains(&answer.title))
                                && item
                                    .main_text
                                    .as_deref()
                                    .is_some_and(|m| !m.trim().is_empty())
                        })
                    })
                    .count() as u64;
                if matched_titles < spec.expected_pages {
                    guarantees_ok = false;
                    violations.push(format!(
                        "extraction oracle matched only {matched_titles}/{} article answers",
                        spec.expected_pages
                    ));
                }
            }
            Err(err) => {
                guarantees_ok = false;
                violations.push(format!("failed loading `/article-answers`: {err}"));
            }
        }
    }

    if !check_js_execution_guarantee(scenario, cap, spec, exec, observed_requests, violations) {
        guarantees_ok = false;
    }

    guarantees_ok
}

fn check_js_execution_guarantee(
    scenario: &str,
    cap: &ScenarioCapability,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    observed_requests: Option<&ReceivedRequests>,
    violations: &mut Vec<String>,
) -> bool {
    let must_execute_js = matches!(scenario, "rendered" | "browser" | "collie")
        || cap
            .guarantees
            .contains(&DeclaredGuarantee::ExecutesJavaScript);
    if !must_execute_js {
        return true;
    }
    let mut ok = true;
    let launched = exec
        .output
        .as_ref()
        .is_some_and(|output| output.browser_launched);
    if !launched {
        ok = false;
        violations.push(format!(
            "JavaScript execution guarantee failed: adapter did not launch a browser on scenario `{scenario}`"
        ));
    }
    if scenario == "rendered"
        && let Some(received) = observed_requests
    {
        let distinct_rendered: BTreeSet<(&str, &str)> = received
            .of_the_case()
            .filter(|r| {
                r.status == Some(200) && matches_scenario_host("rendered", &r.host, &r.target)
            })
            .map(|r| (r.host.as_str(), r.target.as_str()))
            .collect();
        if spec.expected_pages > 1 && distinct_rendered.len() <= 1 {
            ok = false;
            violations.push(format!(
                "JavaScript execution guarantee failed: rendered scenario observed only {} distinct page(s) (no JS-discovered links)",
                distinct_rendered.len()
            ));
        }
    }
    ok
}

pub(crate) fn matches_scenario_host(scenario: &str, host: &str, target: &str) -> bool {
    match scenario {
        "polite" => {
            host.starts_with("polite-")
                && host.ends_with(".localhost")
                && target.starts_with("/sites/")
                && !target.ends_with("/private")
        }
        "rendered" => host == "rendered.localhost" && target.starts_with("/sites/"),
        "extraction" => host == "article.localhost" && target.starts_with("/sites/"),
        "browser" => host == "page-load.test" && (target == "/plain" || target == "/ads"),
        "collie" => host.ends_with(".actionability.test") && target == "/",
        _ => host == "realistic.localhost" && target.starts_with("/sites/"),
    }
}

fn manifest_error_report(target: &str, err: &ManifestError) -> ValidateReport {
    ValidateReport {
        schema_version: VALIDATE_REPORT_SCHEMA_VERSION.to_owned(),
        competitor: target.to_owned(),
        display_name: target.to_owned(),
        ecosystem: "unknown".to_owned(),
        version: "unknown".to_owned(),
        manifest_ok: false,
        build_ok: false,
        passed: false,
        violations: vec![err.to_string()],
        scenarios: Vec::new(),
    }
}

fn execution_error_report(
    scenario: &str,
    lifecycle: LifecycleKind,
    err: &AdapterError,
) -> ValidateScenarioReport {
    ValidateScenarioReport {
        scenario: scenario.to_owned(),
        lifecycle,
        passed: false,
        same_work_ok: false,
        oracle_ok: false,
        guarantees_ok: false,
        surviving_children: 0,
        adapter_pages: 0,
        observed_pages: 0,
        violations: vec![err.to_string()],
    }
}

/// Lists all valid competitors discovered in `registry_dir` (helper for CLI and tests).
#[must_use]
pub fn summarize_competitor(competitor: &LoadedCompetitor) -> String {
    let supported: Vec<&str> = competitor
        .manifest
        .scenarios
        .iter()
        .filter(|(_, c)| c.supported)
        .map(|(k, _)| k.as_str())
        .collect();
    format!(
        "{} ({}, v{}, lifecycles={:?}, scenarios=[{}])",
        competitor.manifest.name,
        competitor.manifest.ecosystem.label(),
        competitor.manifest.version,
        competitor.manifest.lifecycles,
        supported.join(", ")
    )
}
