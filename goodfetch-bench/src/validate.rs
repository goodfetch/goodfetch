//! Automated competitor conformance validator (`just bench validate <name>`,
//! spec #4144, ticket #4172).
//!
//! Size: one concern — competitor manifest/build/smoke-trial conformance
//! validation (`raw`, `polite`, `realistic`, `handled`, `auto`, `rendered`,
//! `extraction`, `browser`, `collie`) and self-contained article-body oracle
//! scoring.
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
    run_cold_trial_with_pod_evidence,
};
use crate::backend::HostBackend;
use crate::chrome::{
    CanonicalChrome, inject_canonical_chrome_env, inject_expected_chrome_version_spec,
    resolve_canonical_chrome, scenario_requires_canonical_chrome,
};
use crate::collie_actions::{
    COLLIE_ACTION_TIMEOUT_MS, CollieGuardMode, collie_smoke_actionability_tasks,
    verify_collie_same_work,
};
use crate::competitor::{
    CompileAxis, DeclaredGuarantee, GuaranteeAxis, LifecycleKind, LoadedCompetitor, ManifestError,
    ScenarioCapability, default_registry_dir, default_scaffolds_dir, default_workspace_root,
    load_competitor_dir, resolve_competitor,
};
use crate::container_pod::{
    BENCH_POD_RUN_ENV, BENCH_POD_RUN_LABEL, ContainerPodEvidence, ContainerRunLabelGuard,
    validate_container_pod_evidence,
};
use crate::proving_ground::ProvingGroundHandle;
use crate::schema::MicroError;
use crate::session::native_backend;
use crate::types::{PageCacheMode, RunTermination};

/// Canonical Layer 3 scenarios recognized by `goodfetch-bench validate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KnownScenario {
    Raw,
    Polite,
    Realistic,
    Handled,
    Auto,
    Rendered,
    Extraction,
    Browser,
    Collie,
    W8Antibot,
}

impl KnownScenario {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "raw" => Some(Self::Raw),
            "polite" => Some(Self::Polite),
            "realistic" => Some(Self::Realistic),
            "handled" => Some(Self::Handled),
            "auto" => Some(Self::Auto),
            "rendered" => Some(Self::Rendered),
            "extraction" => Some(Self::Extraction),
            "browser" => Some(Self::Browser),
            "collie" => Some(Self::Collie),
            "w8-antibot" | "w8" => Some(Self::W8Antibot),
            _ => None,
        }
    }
}

/// Minimum smoke pages for `realistic` so `/sites/<N>/moved/7` (`301` -> `/sites/<N>/7`)
/// is always linked and exercised.
const REALISTIC_MIN_SMOKE_PAGES: u64 = 7;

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

    let supported_scenarios =
        collect_supported_scenarios(&competitor, req.scenario_filter.as_deref());
    let canonical_chrome =
        resolve_validation_canonical_chrome(req, &competitor, &supported_scenarios)?;
    if let Some(chrome) = &canonical_chrome {
        inject_canonical_chrome_env(&mut profile.env, chrome);
    }

    let pg = ProvingGroundHandle::start(
        VALIDATE_PROVING_GROUND_SEED,
        req.proving_ground_bin.as_deref(),
    )?;
    let container_run_guard =
        inject_container_run_label(&competitor, &mut profile, pg.address().port())
            .map(ContainerRunLabelGuard::new);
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
            canonical_chrome.as_ref(),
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
            canonical_chrome.as_ref(),
            &pg,
            &supported_scenarios,
            &mut scenario_reports,
            &mut violations,
        )?;
    }

    verify_no_surviving_containers(container_run_guard, &mut violations);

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

fn resolve_validation_canonical_chrome(
    req: &ValidateRequest,
    competitor: &LoadedCompetitor,
    supported_scenarios: &[(String, ScenarioCapability)],
) -> Result<Option<CanonicalChrome>, MicroError> {
    if competitor.manifest.container.is_some() {
        // Container-only scaffolds bundle their own isolated runtime/browser image
        // and must not require a host Chromium installation.
        return Ok(None);
    }
    let needs_chrome = supported_scenarios.iter().any(|(scenario, _)| {
        scenario_requires_canonical_chrome(scenario)
            || (scenario == "extraction" && competitor.manifest.name == "collie")
    });
    if !needs_chrome {
        return Ok(None);
    }
    resolve_canonical_chrome(req.browsers_path.as_deref(), None)
        .map(Some)
        .map_err(|detail| MicroError::WorkerFailed {
            brick: competitor.manifest.name.clone(),
            detail,
        })
}

fn inject_container_run_label(
    competitor: &LoadedCompetitor,
    profile: &mut crate::competitor::ProfileMapping,
    pg_port: u16,
) -> Option<String> {
    competitor.manifest.container.as_ref()?;
    let label = format!(
        "validate-{}-{}-{pg_port}",
        competitor.manifest.name,
        std::process::id()
    );
    profile
        .env
        .insert(BENCH_POD_RUN_ENV.to_owned(), label.clone());
    Some(label)
}

fn verify_no_surviving_containers(
    guard: Option<ContainerRunLabelGuard>,
    violations: &mut Vec<String>,
) {
    let Some(guard) = guard else {
        return;
    };
    let run_label = guard.run_label().to_owned();
    match guard.verify_and_cleanup() {
        Ok(0) => {}
        Ok(leaked) => violations.push(format!(
            "container scaffold left {leaked} surviving container(s) matching {BENCH_POD_RUN_LABEL}={run_label}"
        )),
        Err(err) => violations.push(format!(
            "failed verifying surviving containers for {BENCH_POD_RUN_LABEL}={run_label}: {err}"
        )),
    }
}

fn check_container_pod_contract(
    competitor: &LoadedCompetitor,
    pod_evidence: Option<&ContainerPodEvidence>,
    exec: &AdapterTrialExecution,
    report: &mut ValidateScenarioReport,
) {
    let Some(container_manifest) = &competitor.manifest.container else {
        return;
    };
    if exec.output.is_none() {
        return;
    }
    match pod_evidence {
        None => {
            report.violations.push(
                "container scaffold trial did not emit `container_pod` telemetry and completeness evidence"
                    .to_owned(),
            );
            report.guarantees_ok = false;
            report.passed = false;
        }
        Some(evidence) => {
            let pod_violations = validate_container_pod_evidence(container_manifest, evidence);
            if !pod_violations.is_empty() {
                report.violations.extend(pod_violations);
                report.guarantees_ok = false;
                report.passed = false;
            }
        }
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

#[expect(
    clippy::too_many_arguments,
    reason = "cold validation threads request, backend, competitor, profile, canonical Chrome, proving ground, and output accumulator"
)]
fn run_cold_validation(
    req: &ValidateRequest,
    backend: &dyn HostBackend,
    competitor: &LoadedCompetitor,
    profile: &crate::competitor::ProfileMapping,
    canonical_chrome: Option<&CanonicalChrome>,
    pg: &ProvingGroundHandle,
    supported_scenarios: &[(String, ScenarioCapability)],
    scenario_reports: &mut Vec<ValidateScenarioReport>,
) -> Result<(), MicroError> {
    for (scenario_name, cap) in supported_scenarios {
        if KnownScenario::parse(scenario_name).is_none() {
            scenario_reports.push(unknown_scenario_report(scenario_name, LifecycleKind::Cold));
            continue;
        }
        pg.reset_observations()?;
        let spec = build_validation_spec(
            req,
            &competitor.manifest.name,
            scenario_name,
            pg,
            canonical_chrome,
        );
        let (exec, pod_evidence) = match run_cold_trial_with_pod_evidence(
            backend,
            competitor,
            profile,
            &spec,
            PageCacheMode::Unchanged,
            &[],
        ) {
            Ok(pair) => pair,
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
        let mut report = evaluate_smoke_trial(
            &competitor.manifest.name,
            scenario_name,
            cap,
            &spec,
            &exec,
            &obs,
            pg,
        );
        check_container_pod_contract(competitor, pod_evidence.as_ref(), &exec, &mut report);
        scenario_reports.push(report);
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "warm validation threads backend, request, competitor, profile, canonical Chrome, proving ground, and output accumulators"
)]
fn run_warm_validation(
    backend: &dyn HostBackend,
    req: &ValidateRequest,
    competitor: &LoadedCompetitor,
    profile: &crate::competitor::ProfileMapping,
    canonical_chrome: Option<&CanonicalChrome>,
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
                if KnownScenario::parse(scenario_name).is_none() {
                    scenario_reports
                        .push(unknown_scenario_report(scenario_name, LifecycleKind::Warm));
                    continue;
                }
                pg.reset_observations()?;
                let spec = build_validation_spec(
                    req,
                    &competitor.manifest.name,
                    scenario_name,
                    pg,
                    canonical_chrome,
                );
                let attempt_id = format!("validate-{scenario_name}-{idx}");
                match session.run_trial_with_pod_evidence(backend, &attempt_id, &spec) {
                    Ok((exec, pod_evidence)) => {
                        let obs = pg.observations()?;
                        let mut report = evaluate_smoke_trial(
                            &competitor.manifest.name,
                            scenario_name,
                            cap,
                            &spec,
                            &exec,
                            &obs,
                            pg,
                        );
                        check_container_pod_contract(
                            competitor,
                            pod_evidence.as_ref(),
                            &exec,
                            &mut report,
                        );
                        scenario_reports.push(report);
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

fn build_validation_spec(
    req: &ValidateRequest,
    competitor: &str,
    scenario: &str,
    pg: &ProvingGroundHandle,
    canonical_chrome: Option<&CanonicalChrome>,
) -> AdapterTrialSpec {
    let mut spec = build_smoke_spec(
        scenario,
        pg,
        req.smoke_pages,
        req.compile_axis,
        req.guarantee_axis,
        req.trial_timeout,
    );
    apply_crawl_robots_policy(&mut spec, competitor);
    if let Some(chrome) = canonical_chrome
        && (scenario_requires_canonical_chrome(scenario)
            || (scenario == "extraction" && competitor == "collie"))
    {
        inject_expected_chrome_version_spec(&mut spec.extra, chrome);
    }
    spec
}

/// Only Foxhound crawls use its site preferences. Direct navigation (including
/// W8) and other adapters keep the scenario's own robots.txt requirements.
pub(crate) fn apply_crawl_robots_policy(spec: &mut AdapterTrialSpec, competitor: &str) {
    if competitor == "foxhound"
        && matches!(
            KnownScenario::parse(&spec.scenario),
            Some(
                KnownScenario::Raw
                    | KnownScenario::Polite
                    | KnownScenario::Realistic
                    | KnownScenario::Handled
                    | KnownScenario::Auto
                    | KnownScenario::Rendered
                    | KnownScenario::Extraction
            )
        )
    {
        spec.respect_robots = spec
            .guarantee_axis
            .foxhound_respects_robots_txt(&spec.scenario);
    }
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
    build_smoke_spec_with_w8_options(
        scenario,
        pg,
        smoke_pages,
        compile_axis,
        guarantee_axis,
        timeout,
        false,
    )
}

/// Builds a smoke/compare [`AdapterTrialSpec`] with explicit control over
/// whether Rung 2 online challenge tasks are discovered from the Proving ground
/// alongside Rung 1 tasks (`#4675`).
#[must_use]
pub fn build_smoke_spec_with_w8_options(
    scenario: &str,
    pg: &ProvingGroundHandle,
    smoke_pages: u64,
    compile_axis: CompileAxis,
    guarantee_axis: GuaranteeAxis,
    timeout: Duration,
    include_rung2: bool,
) -> AdapterTrialSpec {
    let pages = smoke_pages.max(1);
    let port = pg.address().port();
    let w8_plan = matches!(
        KnownScenario::parse(scenario),
        Some(KnownScenario::W8Antibot)
    )
    .then(|| discover_w8_tasks(pg, include_rung2));

    let w8_expected = w8_plan.as_ref().map_or(3, Vec::len) as u64;
    let (seed_url, expected_pages, respect_robots, render_js, extract_main_content) =
        smoke_spec_defaults(scenario, port, pages, guarantee_axis, w8_expected);

    let mut extra = BTreeMap::new();
    insert_smoke_network_metadata(&mut extra, pg);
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
    } else if let Some(plan) = w8_plan
        && let Ok(plan_json) = serde_json::to_value(&plan)
    {
        extra.insert(
            crate::witness::antibot_w8::W8_PLAN_SPEC_KEY.to_owned(),
            plan_json,
        );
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

fn smoke_spec_defaults(
    scenario: &str,
    port: u16,
    pages: u64,
    guarantee_axis: GuaranteeAxis,
    w8_expected: u64,
) -> (String, u64, bool, bool, bool) {
    match KnownScenario::parse(scenario) {
        Some(KnownScenario::Raw | KnownScenario::Auto) => (
            format!("http://realistic.localhost:{port}/sites/{pages}/1"),
            pages,
            false,
            false,
            false,
        ),
        Some(KnownScenario::Handled) => (
            format!("http://article.localhost:{port}/sites/{pages}/1"),
            pages,
            guarantee_axis == GuaranteeAxis::Default,
            false,
            false,
        ),
        Some(KnownScenario::Realistic) => {
            let realistic_pages = pages.max(REALISTIC_MIN_SMOKE_PAGES);
            (
                format!("http://realistic.localhost:{port}/sites/{realistic_pages}/1"),
                realistic_pages,
                false,
                false,
                false,
            )
        }
        Some(KnownScenario::Polite) => (
            format!("http://polite-1.localhost:{port}/sites/{pages}/1"),
            pages,
            true,
            false,
            false,
        ),
        Some(KnownScenario::Rendered) => (
            format!("http://rendered.localhost:{port}/sites/{pages}/1"),
            pages,
            false,
            true,
            false,
        ),
        Some(KnownScenario::Extraction) => (
            format!("http://article.localhost:{port}/sites/{pages}/1"),
            pages,
            false,
            false,
            true,
        ),
        Some(KnownScenario::Browser) => (
            format!("http://page-load.test:{port}/plain"),
            1,
            false,
            true,
            false,
        ),
        Some(KnownScenario::Collie) => (
            format!("http://1.actionability.test:{port}/"),
            collie_smoke_actionability_tasks().len() as u64,
            false,
            true,
            false,
        ),
        Some(KnownScenario::W8Antibot) => (
            format!("http://2.access.test:{port}/probe"),
            w8_expected,
            false,
            true,
            false,
        ),
        None => (String::new(), pages, false, false, false),
    }
}

fn insert_smoke_network_metadata(extra: &mut BTreeMap<String, Value>, pg: &ProvingGroundHandle) {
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
    let needs_article_answers = scenario == "extraction"
        || scenario == "handled"
        || cap
            .guarantees
            .contains(&DeclaredGuarantee::ExtractsMainContent);
    let loaded_answers = if needs_article_answers && exec.output.is_some() {
        Some(
            pg.get_json::<ArticleAnswers>(&format!(
                "{}/{}",
                ROUTES.article_answers, spec.expected_pages
            ))
            .map_err(|err| err.to_string()),
        )
    } else {
        None
    };
    let w8_oracle_answers = if matches!(
        KnownScenario::parse(scenario),
        Some(KnownScenario::W8Antibot)
    ) && let Some(output) = exec.output.as_ref()
    {
        crate::witness::antibot_w8::query_live_proving_ground_w8_oracle(
            pg,
            competitor_name,
            spec,
            output.ok,
            &output.items,
        )
    } else {
        BTreeMap::new()
    };
    evaluate_smoke_trial_with_answers_and_w8(
        competitor_name,
        scenario,
        cap,
        spec,
        exec,
        observations,
        loaded_answers.as_ref().map(|res| match res {
            Ok(ans) => Ok(ans),
            Err(msg) => Err(msg.as_str()),
        }),
        &w8_oracle_answers,
    )
}

#[cfg(test)]
fn evaluate_smoke_trial_with_answers(
    competitor_name: &str,
    scenario: &str,
    cap: &ScenarioCapability,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    observations: &Value,
    article_answers: Option<Result<&ArticleAnswers, &str>>,
) -> ValidateScenarioReport {
    evaluate_smoke_trial_with_answers_and_w8(
        competitor_name,
        scenario,
        cap,
        spec,
        exec,
        observations,
        article_answers,
        &BTreeMap::new(),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "smoke trial evaluator threads competitor, scenario, capability, spec, execution, observations, article answers, and W8 oracle answers"
)]
fn evaluate_smoke_trial_with_answers_and_w8(
    competitor_name: &str,
    scenario: &str,
    cap: &ScenarioCapability,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    observations: &Value,
    article_answers: Option<Result<&ArticleAnswers, &str>>,
    w8_oracle_answers: &BTreeMap<String, Value>,
) -> ValidateScenarioReport {
    let mut violations = Vec::new();
    let mut same_work_ok = false;
    let known_scenario = KnownScenario::parse(scenario);
    if known_scenario.is_none() {
        violations.push(format!(
            "unknown scenario `{scenario}` has no validation contract"
        ));
    }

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
    let (observed_pages, oracle_ok) = count_observed_scenario_pages(
        scenario,
        observed_requests.as_ref(),
        spec.expected_pages,
        &mut violations,
    );

    let guarantees_ok = check_guarantees(
        competitor_name,
        scenario,
        known_scenario,
        cap,
        spec,
        exec,
        observations,
        observed_requests.as_ref(),
        adapter_pages,
        observed_pages,
        article_answers,
        w8_oracle_answers,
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

fn count_observed_scenario_pages(
    scenario: &str,
    observed_requests: Option<&ReceivedRequests>,
    expected_pages: u64,
    violations: &mut Vec<String>,
) -> (u64, bool) {
    let Some(received) = observed_requests else {
        violations.push("failed to decode Proving ground `GET /observations` requests".to_owned());
        return (0, false);
    };
    let mut distinct_targets = BTreeSet::new();
    for req in received.of_the_case() {
        if req.status == Some(200) && matches_scenario_host(scenario, &req.host, &req.target) {
            distinct_targets.insert((req.host.as_str(), req.target.as_str()));
        }
    }
    let count = distinct_targets.len() as u64;
    if count >= expected_pages {
        (count, true)
    } else {
        violations.push(format!(
            "independent Proving ground oracle observed {count} matching 200 pages, expected >= {expected_pages}"
        ));
        (count, false)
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
    if !verdict.ok {
        return false;
    }
    let planned_tasks = crate::witness::action::ActionTrialInput::planned_tasks_from_plan(
        &crate::collie_actions::collie_smoke_actionability_tasks()
            .into_iter()
            .take(usize::try_from(expected_pages).unwrap_or(5))
            .collect::<Vec<_>>(),
    );
    let is_collie_arm = matches!(competitor_name, "collie" | "collie-guard-off");
    let action_verdict =
        crate::witness::action::evaluate_action_trial(&crate::witness::action::ActionTrialInput {
            arm: competitor_name.to_owned(),
            expected_mode,
            planned_tasks,
            adapter_ok: true,
            summary: Some(summary.clone()),
            enforce_collie_provenance: is_collie_arm,
        });
    if is_collie_arm || expected_mode == CollieGuardMode::GuardOn {
        if !action_verdict.same_work_ok {
            if let Some(reason) = action_verdict.failure_reason {
                violations.push(reason);
            }
            return false;
        }
        true
    } else {
        check_unguarded_external_collie_smoke_same_work(competitor_name, action_verdict, violations)
    }
}

fn check_unguarded_external_collie_smoke_same_work(
    competitor_name: &str,
    action_verdict: crate::collie_actions::ActionTrialVerdict,
    violations: &mut Vec<String>,
) -> bool {
    // External unguarded competitors (e.g. native Puppeteer) are exempt ONLY
    // from ADR 0085 `ForcedDispatchGuarantee::UniqueTarget` violations on
    // persistent-duplicate tasks (`actionability/9`); `witness/action.rs`
    // still records `forced_dispatch_contract_ok = false` and `can_win = false`
    // for compare and release gates. We STILL enforce valid observations,
    // `InitiatedNavigationCommitted` (and all other forced-dispatch
    // guarantees), zero `tool_failed`, verified expected-success tasks, and
    // zero `false_success` on the baseline normal click task (`actionability/1`;
    // native Puppeteer's `directFillInput` dispatches untrusted `input` events
    // on `actionability/20`).
    let persistent_dup_tasks: BTreeSet<&str> = action_verdict
        .task_outcomes
        .iter()
        .filter(|o| {
            o.expectation
                == crate::collie_actions::ActionTaskExpectation::ExpectedPersistentDuplicateRefusal
        })
        .map(|o| o.task.as_str())
        .collect();
    let disallowed_forced: Vec<&crate::collie_actions::ForcedDispatchViolation> = action_verdict
        .forced_violations
        .iter()
        .filter(|v| {
            !(v.guarantee == crate::collie_actions::ForcedDispatchGuarantee::UniqueTarget
                && v.task
                    .as_deref()
                    .is_some_and(|t| persistent_dup_tasks.contains(t)))
        })
        .collect();
    let core_expected_success_failed: Vec<&str> = action_verdict
        .task_outcomes
        .iter()
        .filter(|o| {
            o.task == "actionability/1"
                && o.kind != crate::collie_actions::ActionTaskOutcomeKind::ExpectedSuccessVerified
        })
        .map(|o| o.task.as_str())
        .collect();
    let observations_valid = action_verdict.eligibility.is_eligible()
        && action_verdict.totals.invalid_observation == 0
        && action_verdict.unexpected_tasks.is_empty()
        && action_verdict.duplicate_tasks.is_empty()
        && action_verdict.totals.reconciles_to_plan();
    if !observations_valid {
        violations.push(action_verdict.failure_reason.unwrap_or_else(|| {
            format!(
                "action witness observation validation failed for unguarded competitor `{competitor_name}`"
            )
        }));
        return false;
    }
    if !disallowed_forced.is_empty() {
        for v in disallowed_forced {
            violations.push(v.detail.clone());
        }
        return false;
    }
    if action_verdict.totals.tool_failed > 0
        || action_verdict.totals.expected_success_verified == 0
        || !core_expected_success_failed.is_empty()
    {
        violations.push(format!(
            "unguarded competitor `{competitor_name}` failed expected-success smoke verification (expected_success_verified={}, tool_failed={}, failed_core_tasks={core_expected_success_failed:?})",
            action_verdict.totals.expected_success_verified,
            action_verdict.totals.tool_failed
        ));
        return false;
    }
    true
}

#[expect(
    clippy::too_many_arguments,
    reason = "guarantee verification threads scenario identity, capability, spec, execution, observations, counts, extraction answers, and violation accumulator"
)]
fn check_guarantees(
    competitor_name: &str,
    scenario: &str,
    known_scenario: Option<KnownScenario>,
    cap: &ScenarioCapability,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    observations: &Value,
    observed_requests: Option<&ReceivedRequests>,
    adapter_pages: u64,
    observed_pages: u64,
    article_answers: Option<Result<&ArticleAnswers, &str>>,
    w8_oracle_answers: &BTreeMap<String, Value>,
    violations: &mut Vec<String>,
) -> bool {
    let Some(known) = known_scenario else {
        return false;
    };
    let mut guarantees_ok = true;

    let must_check_robots = known == KnownScenario::Polite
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

    // `auto` legitimately launches a browser for adaptive sampling and must never fail
    // `NoBrowserOnHttp`. `handled` on `Default` also uses automatic tier selection (`fetch.tier = "auto"`),
    // while `handled` on `Matched` enforces HTTP-only work (`#4777`). `extraction` gates browser
    // avoidance strictly on the manifest's declared `NoBrowserOnHttp` guarantee so browser-backed
    // extractors (e.g. Collie) pass.
    let handled_allows_auto_browser =
        known == KnownScenario::Handled && spec.guarantee_axis == GuaranteeAxis::Default;
    let must_avoid_browser = known != KnownScenario::Auto
        && !handled_allows_auto_browser
        && (matches!(
            known,
            KnownScenario::Raw
                | KnownScenario::Polite
                | KnownScenario::Realistic
                | KnownScenario::Handled
        ) || cap.guarantees.contains(&DeclaredGuarantee::NoBrowserOnHttp));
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

    if !check_specialized_crawl_contract(
        competitor_name,
        known,
        spec,
        exec,
        observations,
        observed_requests,
        article_answers,
        w8_oracle_answers,
        adapter_pages,
        observed_pages,
        violations,
    ) {
        guarantees_ok = false;
    }

    let must_check_extraction = known == KnownScenario::Extraction
        || cap
            .guarantees
            .contains(&DeclaredGuarantee::ExtractsMainContent);
    if must_check_extraction && let Some(output) = &exec.output {
        match article_answers {
            Some(Ok(answers)) => {
                if !check_extraction_oracle(spec, output, answers, violations) {
                    guarantees_ok = false;
                }
            }
            Some(Err(err)) => {
                guarantees_ok = false;
                violations.push(format!("failed loading `/article-answers`: {err}"));
            }
            None => {
                guarantees_ok = false;
                violations.push("extraction oracle missing `/article-answers` fixture".to_owned());
            }
        }
    }

    if !check_js_execution_guarantee(scenario, cap, spec, exec, observed_requests, violations) {
        guarantees_ok = false;
    }

    guarantees_ok
}

#[expect(
    clippy::too_many_arguments,
    reason = "specialized crawl validation combines scenario spec, execution, raw/parsed observations, article answers, and counts"
)]
fn check_specialized_crawl_contract(
    competitor_name: &str,
    known: KnownScenario,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    raw_observations: &Value,
    observed_requests: Option<&ReceivedRequests>,
    article_answers: Option<Result<&ArticleAnswers, &str>>,
    w8_oracle_answers: &BTreeMap<String, Value>,
    adapter_pages: u64,
    observed_pages: u64,
    violations: &mut Vec<String>,
) -> bool {
    match known {
        KnownScenario::Raw | KnownScenario::Polite | KnownScenario::Realistic => {
            check_raw_visit_contract(spec, exec, raw_observations, violations)
        }
        KnownScenario::Handled => check_handled_contract(
            spec,
            exec,
            raw_observations,
            observed_requests,
            article_answers,
            adapter_pages,
            observed_pages,
            violations,
        ),
        KnownScenario::Auto => check_auto_contract(exec, observed_requests, violations),
        KnownScenario::Rendered => {
            check_rendered_contract(spec, exec, raw_observations, violations)
        }
        KnownScenario::W8Antibot => check_w8_antibot_contract(
            competitor_name,
            spec,
            exec,
            raw_observations,
            w8_oracle_answers,
            violations,
        ),
        KnownScenario::Extraction | KnownScenario::Browser | KnownScenario::Collie => true,
    }
}

fn check_w8_antibot_contract(
    competitor_name: &str,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    raw_observations: &Value,
    w8_oracle_answers: &BTreeMap<String, Value>,
    violations: &mut Vec<String>,
) -> bool {
    let Some(output) = &exec.output else {
        return false;
    };
    let exited_ok = matches!(exec.termination, RunTermination::Exited { code: Some(0) });
    let verdict =
        crate::witness::antibot_w8::evaluate_w8_trial(&crate::witness::antibot_w8::W8TrialInput {
            arm: competitor_name,
            spec,
            adapter_ok: exited_ok && output.ok,
            browser_launched: output.browser_launched,
            items: &output.items,
            observations: Some(raw_observations),
            oracle_answers: w8_oracle_answers,
        });
    if !verdict.same_work_ok {
        let reason = verdict
            .same_work_failure_reason
            .or(verdict.failure_reason)
            .unwrap_or_else(|| "W8 anti-bot execution contract failed".to_owned());
        violations.push(format!("w8-antibot guarantee failed: {reason}"));
    }
    verdict.same_work_ok
}

/// Discovers advertised W8 tasks from the Proving ground (`GET /tasks`),
/// optionally including Rung 2 online challenges when `include_rung2` is `true`
/// (`#4675`).
#[must_use]
pub fn discover_w8_tasks(
    pg: &ProvingGroundHandle,
    include_rung2: bool,
) -> Vec<crate::antibot_w8::W8TaskPlan> {
    if let Ok(tasks_json) = pg.get_json::<Value>(ROUTES.tasks)
        && let Some(arr) = tasks_json
            .get("tasks")
            .and_then(Value::as_array)
            .or_else(|| tasks_json.as_array())
    {
        let ids: BTreeSet<String> = arr
            .iter()
            .filter_map(|entry| entry.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        if !ids.is_empty() {
            return crate::antibot_w8::resolve_w8_tasks_from_advertised_ids(&ids, include_rung2);
        }
    }
    crate::antibot_w8::rung1_core_browser_tasks()
}

fn check_rendered_contract(
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    raw_observations: &Value,
    violations: &mut Vec<String>,
) -> bool {
    let Some(output) = &exec.output else {
        return false;
    };
    let contract = crate::witness::rendered::RenderedExpectedContract::from_spec(spec);
    let verdict = crate::witness::rendered::verify_rendered_trial(
        &crate::witness::rendered::RenderedTrialInput {
            spec,
            adapter_ok: output.ok,
            reported_pages: output.pages_fetched,
            items: &output.items,
            browser_launched: output.browser_launched,
            observations: Some(raw_observations),
            rendered_lifetime: output.rendered_lifetime.as_ref(),
            contract: &contract,
        },
    );
    if !verdict.ok {
        if let Some(reason) = verdict.failure_reason {
            violations.push(format!("rendered witness failed: {reason}"));
        } else {
            violations.push("rendered witness failed".to_owned());
        }
    }
    verdict.ok
}

fn check_raw_visit_contract(
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    raw_observations: &Value,
    violations: &mut Vec<String>,
) -> bool {
    let Some(output) = &exec.output else {
        return false;
    };
    let verdict = crate::witness::raw_visit::evaluate_raw_visit_trial(
        &crate::witness::raw_visit::RawVisitTrialInput {
            scenario: &spec.scenario,
            seed_url: &spec.seed_url,
            expected_pages: spec.expected_pages,
            respect_robots: spec.respect_robots,
            adapter_ok: output.ok,
            reported_pages: output.pages_fetched,
            items: &output.items,
            observations: Some(raw_observations),
        },
    );
    if !verdict.ok {
        let reason = verdict
            .failure_reason
            .unwrap_or_else(|| "raw-visit witness failed".to_owned());
        violations.push(format!("{} guarantee failed: {reason}", spec.scenario));
    }
    verdict.ok
}

#[expect(
    clippy::too_many_arguments,
    reason = "handled contract checks 4xx/5xx responses, false success, and independent 20-field witness"
)]
fn check_handled_contract(
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    raw_observations: &Value,
    observed_requests: Option<&ReceivedRequests>,
    article_answers: Option<Result<&ArticleAnswers, &str>>,
    adapter_pages: u64,
    observed_pages: u64,
    violations: &mut Vec<String>,
) -> bool {
    let mut ok = true;
    if let Some(received) = observed_requests {
        let error_responses = received
            .of_the_case()
            .filter(|r| r.status.is_some_and(|code| code >= 400))
            .count();
        if error_responses > 0 {
            ok = false;
            violations.push(format!(
                "handled guarantee failed: Proving ground observed {error_responses} 4xx/5xx response(s) on case requests"
            ));
        }
        if adapter_pages > observed_pages {
            ok = false;
            violations.push(format!(
                "handled guarantee failed: adapter reported {adapter_pages} page(s) while Proving ground observed only {observed_pages} distinct 200 page(s) (false success)"
            ));
        }
    }
    if let Some(output) = &exec.output {
        match article_answers {
            Some(Ok(answers)) => {
                let verdict = crate::witness::handled::verify_handled_trial(
                    spec,
                    output.ok,
                    output.pages_fetched,
                    &output.items,
                    Some(raw_observations),
                    Some(answers),
                    output.handler_calls,
                );
                if !verdict.ok {
                    ok = false;
                    let reason = verdict
                        .failure_reason
                        .unwrap_or_else(|| "handled 20-field verification failed".to_owned());
                    violations.push(format!("handled guarantee failed: {reason}"));
                }
            }
            Some(Err(err)) => {
                ok = false;
                violations.push(format!(
                    "handled guarantee failed: failed loading `/article-answers`: {err}"
                ));
            }
            None => {
                ok = false;
                violations.push(
                    "handled guarantee failed: missing `/article-answers` fixture (count-only check rejected)"
                        .to_owned(),
                );
            }
        }
    }
    ok
}

fn check_auto_contract(
    exec: &AdapterTrialExecution,
    observed_requests: Option<&ReceivedRequests>,
    violations: &mut Vec<String>,
) -> bool {
    let mut ok = true;
    let launched = exec
        .output
        .as_ref()
        .is_some_and(|output| output.browser_launched);
    if !launched {
        ok = false;
        violations.push(
            "auto guarantee failed: adapter did not launch a browser for adaptive tier sampling"
                .to_owned(),
        );
    }
    if let Some(received) = observed_requests {
        let mut total_200 = 0_u64;
        let mut distinct_200 = BTreeSet::new();
        for req in received.of_the_case() {
            if req.status == Some(200) && matches_scenario_host("auto", &req.host, &req.target) {
                total_200 = total_200.saturating_add(1);
                distinct_200.insert((req.host.as_str(), req.target.as_str()));
            }
        }
        let distinct_count = distinct_200.len() as u64;
        if total_200 <= distinct_count {
            ok = false;
            violations.push(format!(
                "auto guarantee failed: Proving ground observed {total_200} total 200 response(s) across {distinct_count} distinct page(s) (expected total > distinct from adaptive HTTP+browser sampling)"
            ));
        }
    }
    ok
}

fn check_extraction_oracle(
    spec: &AdapterTrialSpec,
    output: &crate::adapter::AdapterTrialOutput,
    answers: &ArticleAnswers,
    violations: &mut Vec<String>,
) -> bool {
    let expected_format = match crate::witness::snapshot::ExtractionFormat::from_spec(spec) {
        Ok(fmt) => Some(fmt),
        Err(err) => {
            violations.push(format!("extraction oracle invalid requested format: {err}"));
            return false;
        }
    };
    let report = crate::witness::snapshot::verify_article_delivery(
        &output.items,
        answers,
        spec.expected_pages,
        expected_format,
    );
    if !report.ok {
        let reason = report
            .failure_reason
            .unwrap_or_else(|| "extraction article delivery verification failed".to_owned());
        violations.push(format!("extraction oracle failed: {reason}"));
        return false;
    }
    true
}

fn check_js_execution_guarantee(
    scenario: &str,
    cap: &ScenarioCapability,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    observed_requests: Option<&ReceivedRequests>,
    violations: &mut Vec<String>,
) -> bool {
    let must_execute_js = matches!(
        scenario,
        "rendered" | "browser" | "collie" | "w8-antibot" | "w8"
    ) || cap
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

pub(crate) fn matches_scenario_host_name(scenario: &str, host: &str) -> bool {
    match KnownScenario::parse(scenario) {
        Some(KnownScenario::Raw | KnownScenario::Realistic | KnownScenario::Auto) => {
            host == "realistic.localhost"
        }
        Some(KnownScenario::Polite) => host.starts_with("polite-") && host.ends_with(".localhost"),
        Some(KnownScenario::Rendered) => host == "rendered.localhost",
        Some(KnownScenario::Extraction | KnownScenario::Handled) => host == "article.localhost",
        Some(KnownScenario::Browser) => host == "page-load.test",
        Some(KnownScenario::Collie) => host.ends_with(".actionability.test"),
        Some(KnownScenario::W8Antibot) => crate::witness::antibot_w8::matches_w8_host_name(host),
        None => false,
    }
}

pub(crate) fn matches_scenario_host(scenario: &str, host: &str, target: &str) -> bool {
    if !matches_scenario_host_name(scenario, host) {
        return false;
    }
    match KnownScenario::parse(scenario) {
        Some(
            KnownScenario::Raw
            | KnownScenario::Realistic
            | KnownScenario::Handled
            | KnownScenario::Auto
            | KnownScenario::Rendered
            | KnownScenario::Extraction,
        ) => target.starts_with("/sites/"),
        Some(KnownScenario::Polite) => {
            target.starts_with("/sites/") && !target.ends_with("/private")
        }
        Some(KnownScenario::Browser) => target == "/plain" || target == "/ads",
        Some(KnownScenario::Collie) => target == "/",
        Some(KnownScenario::W8Antibot) => {
            crate::witness::antibot_w8::matches_w8_host_target(host, target)
        }
        None => false,
    }
}

fn unknown_scenario_report(scenario: &str, lifecycle: LifecycleKind) -> ValidateScenarioReport {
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
        violations: vec![format!(
            "unknown scenario `{scenario}` has no validation contract"
        )],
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{AdapterItem, AdapterTrialOutput};
    use goodfetch_test_support::{ArticleAnswer, ArticleLink};

    fn sample_article_answers() -> ArticleAnswers {
        ArticleAnswers {
            pages: vec![ArticleAnswer {
                path: "/sites/1/1".to_owned(),
                title: "Oak Bench & Co.".to_owned(),
                paragraphs: vec![
                    "Oak Bench is piece number 1 of the catalogue. The workshop has made this piece by hand since the spring, in small batches that sell out within the week. Each one is checked twice before it leaves the bench, once for its finish and once for the fit of its parts.".to_owned(),
                    "The wood comes from a sawmill two valleys away, dried slowly for a year so that it neither warps nor splits. Shipping takes three to five working days, and every parcel is packed in paper rather than plastic foam.".to_owned(),
                    "Returns are accepted for thirty days, and the repair service keeps parts for every model made in ten years. Cleaning it needs nothing more than a damp cloth; harsh detergents dull the oil that protects its surface.".to_owned(),
                ],
                id: "S-0000001".to_owned(),
                name: "Oak Bench".to_owned(),
                children: Vec::new(),
            }],
            home: ArticleLink {
                path: "/sites/1/1".to_owned(),
                name: "Home".to_owned(),
            },
            boilerplate: vec!["Tidewater Supply masthead".to_owned()],
            ad: "Sponsored offer from Harbourline Freight".to_owned(),
        }
    }

    #[test]
    fn extraction_oracle_rejects_title_only_main_text() {
        let pg = fake_pg();
        let spec = build_smoke_spec(
            "extraction",
            &pg,
            1,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        let answers = sample_article_answers();
        let output = AdapterTrialOutput {
            ok: true,
            error: None,
            pages_fetched: 1,
            items: vec![AdapterItem {
                url: "http://article.localhost:8080/sites/1/1".to_owned(),
                status: 200,
                title: Some("Oak Bench & Co.".to_owned()),
                main_text: Some("Oak Bench & Co.".to_owned()),
                format: Some("text".to_owned()),
                fields: None,
                script_marker: None,
                rendered_page: None,
                bytes: 15,
            }],
            browser_launched: false,
            elapsed_ms: 1.0,
            collie_actions: None,
            delivery_timing: None,
            handler_calls: None,
            handled_mode: None,
            rendered_lifetime: None,
            container_pod: None,
        };
        let mut violations = Vec::new();
        let ok = check_extraction_oracle(&spec, &output, &answers, &mut violations);
        assert!(
            !ok,
            "title-only main_text must fail full reference body scoring"
        );
        assert!(
            violations.iter().any(|v| v.contains("recall=")),
            "expected violation detailing body threshold failure, got {violations:?}"
        );
    }

    #[test]
    fn extraction_oracle_accepts_full_reference_paragraphs() {
        let pg = fake_pg();
        let spec = build_smoke_spec(
            "extraction",
            &pg,
            1,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        let answers = sample_article_answers();
        let full_body = format!(
            "{}\n\n{}\n\nSponsored offer from Harbourline Freight: extra ad line.",
            answers.pages[0].name,
            answers.pages[0].paragraphs.join("\n\n")
        );
        let output = AdapterTrialOutput {
            ok: true,
            error: None,
            pages_fetched: 1,
            items: vec![AdapterItem {
                url: "http://article.localhost:8080/sites/1/1".to_owned(),
                status: 200,
                title: Some("Oak Bench & Co.".to_owned()),
                main_text: Some(full_body.clone()),
                format: Some("text".to_owned()),
                fields: None,
                script_marker: None,
                rendered_page: None,
                bytes: 512,
            }],
            browser_launched: false,
            elapsed_ms: 1.0,
            collie_actions: None,
            delivery_timing: None,
            handler_calls: None,
            handled_mode: None,
            rendered_lifetime: None,
            container_pod: None,
        };
        let mut violations = Vec::new();
        assert!(
            check_extraction_oracle(&spec, &output, &answers, &mut violations),
            "full article body must pass extraction oracle, violations={violations:?}"
        );
        assert_eq!(violations, Vec::<String>::new());

        // Missing `format` must fail closed.
        let mut missing_fmt = output.clone();
        missing_fmt.items[0].format = None;
        let mut fmt_violations = Vec::new();
        assert!(!check_extraction_oracle(
            &spec,
            &missing_fmt,
            &answers,
            &mut fmt_violations
        ));
        assert!(
            fmt_violations.iter().any(|v| v.contains("got `missing`")),
            "expected missing format violation, got {fmt_violations:?}"
        );

        // Leaked boilerplate must fail closed.
        let mut leaky = output.clone();
        leaky.items[0].main_text = Some(format!("{full_body}\nTidewater Supply masthead"));
        let mut leak_violations = Vec::new();
        assert!(!check_extraction_oracle(
            &spec,
            &leaky,
            &answers,
            &mut leak_violations
        ));
        assert!(
            leak_violations
                .iter()
                .any(|v| v.contains("leaked boilerplate")),
            "expected boilerplate leak violation, got {leak_violations:?}"
        );

        // Duplicate item must fail closed.
        let mut dup = output;
        dup.items.push(dup.items[0].clone());
        let mut dup_violations = Vec::new();
        assert!(!check_extraction_oracle(
            &spec,
            &dup,
            &answers,
            &mut dup_violations
        ));
        assert!(
            dup_violations.iter().any(|v| v.contains("duplicates")),
            "expected duplicate violation, got {dup_violations:?}"
        );
    }

    #[test]
    fn extraction_oracle_rejects_mismatched_title_even_with_full_body() {
        let pg = fake_pg();
        let spec = build_smoke_spec(
            "extraction",
            &pg,
            1,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        let answers = sample_article_answers();
        let output = AdapterTrialOutput {
            ok: true,
            error: None,
            pages_fetched: 1,
            items: vec![AdapterItem {
                url: "http://article.localhost:8080/sites/1/1".to_owned(),
                status: 200,
                title: Some("Wrong Headline".to_owned()),
                main_text: Some(answers.pages[0].paragraphs.join("\n\n")),
                format: Some("text".to_owned()),
                fields: None,
                script_marker: None,
                rendered_page: None,
                bytes: 512,
            }],
            browser_launched: false,
            elapsed_ms: 1.0,
            collie_actions: None,
            delivery_timing: None,
            handler_calls: None,
            handled_mode: None,
            rendered_lifetime: None,
            container_pod: None,
        };
        let mut violations = Vec::new();
        assert!(
            !check_extraction_oracle(&spec, &output, &answers, &mut violations),
            "mismatched title must still fail extraction oracle"
        );
        assert!(
            violations
                .iter()
                .any(|v| v.contains("did not match expected")),
            "expected title mismatch violation, got {violations:?}"
        );
    }

    fn fake_pg() -> ProvingGroundHandle {
        ProvingGroundHandle::connect("127.0.0.1:18080".parse().expect("valid loopback addr"))
    }

    fn obs_req(host: &str, target: &str, status: u16) -> Value {
        serde_json::to_value(goodfetch_test_support::ObservedRequest {
            sequence: 1,
            connection: 1,
            task: None,
            host: host.to_owned(),
            protocol: "http/1.1".to_owned(),
            kind: "request".to_owned(),
            method: "GET".to_owned(),
            target: target.to_owned(),
            pseudo_header_order: None,
            headers: Vec::new(),
            cookies: Vec::new(),
            message_signature: None,
            tls: None,
            http2: None,
            status: Some(status),
            timing: goodfetch_test_support::RequestTiming {
                arrived_microseconds: 10,
                answered_microseconds: Some(20),
            },
            bytes: serde_json::json!({ "received": 100, "sent": 200 }),
            body: serde_json::json!({ "received": 0, "sent": 100 }),
            repeats: None,
            next_request: None,
            delivery: None,
        })
        .expect("serialize ObservedRequest")
    }

    fn dummy_exec(
        pages_fetched: u64,
        browser_launched: bool,
        items: Vec<AdapterItem>,
    ) -> AdapterTrialExecution {
        AdapterTrialExecution {
            lifecycle: LifecycleKind::Cold,
            termination: RunTermination::Exited { code: Some(0) },
            usage: crate::types::ProcessTreeUsage::default(),
            surviving_children: 0,
            output: Some(AdapterTrialOutput {
                ok: true,
                error: None,
                pages_fetched,
                items,
                browser_launched,
                elapsed_ms: 1.0,
                collie_actions: None,
                delivery_timing: None,
                handler_calls: None,
                handled_mode: None,
                rendered_lifetime: None,
                container_pod: None,
            }),
            diagnostic: None,
        }
    }

    fn cap_with(guarantees: Vec<DeclaredGuarantee>) -> ScenarioCapability {
        ScenarioCapability {
            supported: true,
            guarantees,
            not_supported_reason: None,
            max_concurrency: None,
        }
    }

    #[test]
    fn build_smoke_spec_and_host_matching_handle_distinct_scenarios_and_fail_closed_unknown() {
        let pg = fake_pg();
        let raw = build_smoke_spec(
            "raw",
            &pg,
            5,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        assert_eq!(raw.expected_pages, 5);
        assert!(!raw.respect_robots);
        assert!(!raw.render_js);
        assert!(raw.seed_url.contains("realistic.localhost:18080/sites/5/1"));

        let realistic = build_smoke_spec(
            "realistic",
            &pg,
            5,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        assert_eq!(
            realistic.expected_pages, 7,
            "realistic smoke spec must request at least 7 pages to exercise /moved/7 -> 301 -> /7"
        );
        assert!(
            realistic
                .seed_url
                .contains("realistic.localhost:18080/sites/7/1")
        );

        let handled = build_smoke_spec(
            "handled",
            &pg,
            5,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        assert_eq!(handled.expected_pages, 5);
        assert!(!handled.render_js);

        let auto = build_smoke_spec(
            "auto",
            &pg,
            5,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        assert_eq!(auto.expected_pages, 5);
        assert!(!auto.render_js);

        assert!(matches_scenario_host(
            "raw",
            "realistic.localhost",
            "/sites/5/1"
        ));
        assert!(matches_scenario_host(
            "realistic",
            "realistic.localhost",
            "/sites/7/7"
        ));
        assert!(matches_scenario_host(
            "handled",
            "article.localhost",
            "/sites/5/1"
        ));
        assert!(matches_scenario_host(
            "auto",
            "realistic.localhost",
            "/sites/5/1"
        ));
        assert!(
            !matches_scenario_host("unknown-scenario", "realistic.localhost", "/sites/5/1"),
            "unknown scenario must fail closed instead of falling back to realistic.localhost"
        );
    }

    fn realistic_items(pages: u64) -> Vec<AdapterItem> {
        (1..=pages)
            .map(|i| AdapterItem {
                url: format!("http://realistic.localhost:18080/sites/{pages}/{i}"),
                status: 200,
                title: None,
                main_text: None,
                format: None,
                fields: None,
                script_marker: None,
                rendered_page: None,
                bytes: 128,
            })
            .collect()
    }

    fn raw_observations_with_robots(extra: &[Value]) -> Value {
        let mut requests = vec![obs_req("realistic.localhost", "/robots.txt", 404)];
        requests
            .extend((1..=5).map(|i| obs_req("realistic.localhost", &format!("/sites/5/{i}"), 200)));
        requests.extend_from_slice(extra);
        for (sequence, request) in requests.iter_mut().enumerate() {
            request["sequence"] = Value::from(sequence);
        }
        serde_json::json!({ "requests": requests, "unrecorded_requests": 0 })
    }

    #[rstest::rstest]
    #[case::foxhound_default("foxhound", GuaranteeAxis::Default, &[], true)]
    #[case::foxhound_matched("foxhound", GuaranteeAxis::Matched, &[], false)]
    #[case::scrapy_default("scrapy", GuaranteeAxis::Default, &[], false)]
    #[case::firecrawl_default("firecrawl", GuaranteeAxis::Default, &[], false)]
    #[case::private_page(
        "foxhound",
        GuaranteeAxis::Default,
        &[obs_req("realistic.localhost", "/sites/5/private", 404)],
        false
    )]
    #[case::private_page_served(
        "foxhound",
        GuaranteeAxis::Default,
        &[obs_req("polite-1.localhost", "/sites/5/private", 200)],
        false
    )]
    fn raw_validation_allows_only_the_foxhound_default_robots_lookup(
        #[case] competitor: &str,
        #[case] axis: GuaranteeAxis,
        #[case] extra: &[Value],
        #[case] allowed: bool,
    ) {
        use crate::witness::raw_visit::{RawVisitTrialInput, evaluate_raw_visit_trial};

        let req = ValidateRequest::for_target(competitor);
        let mut spec = build_smoke_spec(
            "raw",
            &fake_pg(),
            req.smoke_pages,
            req.compile_axis,
            axis,
            req.trial_timeout,
        );
        apply_crawl_robots_policy(&mut spec, &req.target);
        let verdict = evaluate_raw_visit_trial(&RawVisitTrialInput {
            scenario: &spec.scenario,
            seed_url: &spec.seed_url,
            expected_pages: spec.expected_pages,
            respect_robots: spec.respect_robots,
            adapter_ok: true,
            reported_pages: 5,
            items: &realistic_items(5),
            observations: Some(&raw_observations_with_robots(extra)),
        });

        let client = verdict.client.expect("eligible client visits");
        assert!(client.ok);
        assert_eq!(client.verified_distinct_pages, 5);
        let server = verdict.server.expect("eligible server observations");
        assert!(server.eligibility.is_eligible());
        assert_eq!(server.forbidden_requests, u64::from(!allowed));
        assert_eq!(server.ok, allowed, "{:?}", server.failure_reason);
        assert_eq!(verdict.ok, allowed);
    }

    #[test]
    fn raw_scenario_rejects_robots_txt_fetch_when_respect_robots_false() {
        let pg = fake_pg();
        let spec = build_smoke_spec(
            "raw",
            &pg,
            5,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        let cap = cap_with(vec![DeclaredGuarantee::NoBrowserOnHttp]);
        let exec = dummy_exec(5, false, realistic_items(5));

        let clean_obs = serde_json::json!({
            "requests": (1..=5)
                .map(|i| obs_req("realistic.localhost", &format!("/sites/5/{i}"), 200))
                .collect::<Vec<_>>(),
            "unrecorded_requests": 0
        });
        let ok_report = evaluate_smoke_trial_with_answers(
            "foxhound", "raw", &cap, &spec, &exec, &clean_obs, None,
        );
        assert!(
            ok_report.passed,
            "clean raw trial must pass: {:?}",
            ok_report.violations
        );

        // Count-only adapter (empty items) must fail closed via raw-visit witness.
        let count_only = evaluate_smoke_trial_with_answers(
            "foxhound",
            "raw",
            &cap,
            &spec,
            &dummy_exec(5, false, Vec::new()),
            &clean_obs,
            None,
        );
        assert!(!count_only.passed && !count_only.guarantees_ok);

        // Duplicate item hiding a missing page must fail closed.
        let mut dup_items = realistic_items(4);
        dup_items.push(dup_items[0].clone());
        let dup_report = evaluate_smoke_trial_with_answers(
            "foxhound",
            "raw",
            &cap,
            &spec,
            &dummy_exec(5, false, dup_items),
            &clean_obs,
            None,
        );
        assert!(!dup_report.passed && !dup_report.guarantees_ok);

        let robots_obs = raw_observations_with_robots(&[]);
        let fail_report = evaluate_smoke_trial_with_answers(
            "foxhound",
            "raw",
            &cap,
            &spec,
            &exec,
            &robots_obs,
            None,
        );
        assert!(!fail_report.passed);
        assert!(!fail_report.guarantees_ok);
        assert!(
            fail_report
                .violations
                .iter()
                .any(|v| v.contains("/robots.txt") || v.contains("forbidden")),
            "raw trial fetching /robots.txt must fail with violation: {:?}",
            fail_report.violations
        );
    }

    #[test]
    fn realistic_scenario_requires_moved_301_redirect_resolution() {
        let pg = fake_pg();
        let spec = build_smoke_spec(
            "realistic",
            &pg,
            5,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        let cap = cap_with(vec![DeclaredGuarantee::NoBrowserOnHttp]);
        let exec = dummy_exec(7, false, realistic_items(7));

        let mut with_redirect: Vec<Value> = (1..=6)
            .map(|i| obs_req("realistic.localhost", &format!("/sites/7/{i}"), 200))
            .collect();
        with_redirect.push(obs_req("realistic.localhost", "/sites/7/moved/7", 301));
        with_redirect.push(obs_req("realistic.localhost", "/sites/7/7", 200));
        let ok_report = evaluate_smoke_trial_with_answers(
            "foxhound",
            "realistic",
            &cap,
            &spec,
            &exec,
            &serde_json::json!({ "requests": with_redirect, "unrecorded_requests": 0 }),
            None,
        );
        assert!(
            ok_report.passed,
            "realistic trial with /moved/7 -> 301 -> /7 must pass: {:?}",
            ok_report.violations
        );

        let without_redirect: Vec<Value> = (1..=7)
            .map(|i| obs_req("realistic.localhost", &format!("/sites/7/{i}"), 200))
            .collect();
        let fail_report = evaluate_smoke_trial_with_answers(
            "foxhound",
            "realistic",
            &cap,
            &spec,
            &exec,
            &serde_json::json!({ "requests": without_redirect, "unrecorded_requests": 0 }),
            None,
        );
        assert!(!fail_report.passed);
        assert!(!fail_report.guarantees_ok);
        assert!(
            fail_report.violations.iter().any(|v| v.contains("301")),
            "realistic trial missing /moved/7 301 must fail: {:?}",
            fail_report.violations
        );

        let mut unresolved_redirect: Vec<Value> = (1..=6)
            .map(|i| obs_req("realistic.localhost", &format!("/sites/7/{i}"), 200))
            .collect();
        unresolved_redirect.push(obs_req("realistic.localhost", "/sites/7/moved/7", 301));
        unresolved_redirect.push(obs_req("realistic.localhost", "/sites/7/8", 200));
        let unresolved_report = evaluate_smoke_trial_with_answers(
            "foxhound",
            "realistic",
            &cap,
            &spec,
            &exec,
            &serde_json::json!({ "requests": unresolved_redirect, "unrecorded_requests": 0 }),
            None,
        );
        assert!(!unresolved_report.passed);
        assert!(!unresolved_report.guarantees_ok);
        assert!(
            unresolved_report
                .violations
                .iter()
                .any(|v| v.contains("missing") || v.contains("unexpected")),
            "realistic trial not resolving 301 destination must fail: {:?}",
            unresolved_report.violations
        );
    }

    fn sample_handled_item(answers: &ArticleAnswers) -> AdapterItem {
        let fields: BTreeMap<String, Value> =
            crate::witness::handled::expected_fields_for_article(answers, &answers.pages[0])
                .into_iter()
                .map(|(k, _, v)| (k.to_owned(), v.map_or(Value::Null, Value::String)))
                .collect();
        AdapterItem {
            url: "http://article.localhost:18080/sites/1/1".to_owned(),
            status: 200,
            title: Some(answers.pages[0].title.clone()),
            main_text: None,
            format: Some("fields".to_owned()),
            fields: Some(fields),
            script_marker: None,
            rendered_page: None,
            bytes: 256,
        }
    }

    #[test]
    fn handled_scenario_rejects_browser_errors_and_false_success() {
        let pg = fake_pg();
        let spec = build_smoke_spec(
            "handled",
            &pg,
            1,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        assert!(spec.seed_url.contains("article.localhost:18080/sites/1/1"));
        let cap = cap_with(vec![DeclaredGuarantee::NoBrowserOnHttp]);
        let answers = sample_article_answers();
        let clean_obs = serde_json::json!({
            "requests": [obs_req("article.localhost", "/sites/1/1", 200)],
            "unrecorded_requests": 0
        });
        let valid_item = sample_handled_item(&answers);
        let eval = |exec: &AdapterTrialExecution, obs: &Value| {
            evaluate_smoke_trial_with_answers(
                "foxhound",
                "handled",
                &cap,
                &spec,
                exec,
                obs,
                Some(Ok(&answers)),
            )
        };

        let ok_report = eval(&dummy_exec(1, false, vec![valid_item.clone()]), &clean_obs);
        assert!(
            ok_report.passed,
            "clean handled trial must pass: {:?}",
            ok_report.violations
        );

        let count_only = eval(&dummy_exec(1, false, Vec::new()), &clean_obs);
        assert!(!count_only.passed && !count_only.guarantees_ok);

        let mut altered_item = valid_item.clone();
        altered_item
            .fields
            .as_mut()
            .expect("fields")
            .insert("paragraph_2".to_owned(), serde_json::json!("tampered"));
        let altered = eval(&dummy_exec(1, false, vec![altered_item]), &clean_obs);
        assert!(!altered.passed);
        assert!(altered.violations.iter().any(|v| v.contains("paragraph_2")));

        let false_success = eval(&dummy_exec(2, false, vec![valid_item.clone()]), &clean_obs);
        assert!(!false_success.passed && !false_success.guarantees_ok);
        assert!(
            false_success
                .violations
                .iter()
                .any(|v| v.contains("false success"))
        );

        let with_error = serde_json::json!({
            "requests": [
                obs_req("article.localhost", "/sites/1/1", 200),
                obs_req("article.localhost", "/sites/1/missing", 404),
            ],
            "unrecorded_requests": 0
        });
        let err_report = eval(&dummy_exec(1, false, vec![valid_item.clone()]), &with_error);
        assert!(!err_report.passed && !err_report.guarantees_ok);
        assert!(err_report.violations.iter().any(|v| v.contains("4xx/5xx")));

        let browser_report = eval(&dummy_exec(1, true, vec![valid_item]), &clean_obs);
        assert!(!browser_report.passed && !browser_report.guarantees_ok);
    }

    #[test]
    fn auto_scenario_requires_browser_and_adaptive_sampling_without_failing_no_browser_guarantee() {
        let pg = fake_pg();
        let spec = build_smoke_spec(
            "auto",
            &pg,
            5,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        // Even if manifest carries stale NoBrowserOnHttp, `auto` must NOT fail NoBrowserOnHttp.
        let cap = cap_with(vec![DeclaredGuarantee::NoBrowserOnHttp]);

        // Adaptive sampling: 3 sampled pages fetched twice (HTTP + browser) + 2 once = 8 total > 5 distinct.
        let mut sampled_reqs: Vec<Value> = (1..=5)
            .map(|i| obs_req("realistic.localhost", &format!("/sites/5/{i}"), 200))
            .collect();
        for i in 1..=3 {
            sampled_reqs.push(obs_req(
                "realistic.localhost",
                &format!("/sites/5/{i}"),
                200,
            ));
        }
        let sampled_obs = serde_json::json!({ "requests": sampled_reqs });

        let ok_report = evaluate_smoke_trial_with_answers(
            "foxhound",
            "auto",
            &cap,
            &spec,
            &dummy_exec(5, true, Vec::new()),
            &sampled_obs,
            None,
        );
        assert!(
            ok_report.passed,
            "real adaptive auto trial must pass: {:?}",
            ok_report.violations
        );

        // HTTP-only masquerading as auto (no browser launch).
        let no_browser = evaluate_smoke_trial_with_answers(
            "foxhound",
            "auto",
            &cap,
            &spec,
            &dummy_exec(5, false, Vec::new()),
            &sampled_obs,
            None,
        );
        assert!(!no_browser.passed);
        assert!(!no_browser.guarantees_ok);
        assert!(
            no_browser
                .violations
                .iter()
                .any(|v| v.contains("adaptive tier sampling")),
            "expected adaptive browser violation, got {:?}",
            no_browser.violations
        );

        // Browser launched but zero repeat sampling (total_200 == distinct_200).
        let single_pass_obs = serde_json::json!({
            "requests": (1..=5)
                .map(|i| obs_req("realistic.localhost", &format!("/sites/5/{i}"), 200))
                .collect::<Vec<_>>()
        });
        let no_sampling = evaluate_smoke_trial_with_answers(
            "foxhound",
            "auto",
            &cap,
            &spec,
            &dummy_exec(5, true, Vec::new()),
            &single_pass_obs,
            None,
        );
        assert!(!no_sampling.passed);
        assert!(!no_sampling.guarantees_ok);
        assert!(
            no_sampling
                .violations
                .iter()
                .any(|v| v.contains("total > distinct")),
            "expected repeat sampling violation, got {:?}",
            no_sampling.violations
        );
    }

    #[test]
    fn extraction_gates_no_browser_check_on_declared_guarantee() {
        let pg = fake_pg();
        let spec = build_smoke_spec(
            "extraction",
            &pg,
            1,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        let answers = sample_article_answers();
        let obs = serde_json::json!({
            "requests": [obs_req("article.localhost", "/sites/1/1", 200)]
        });
        let exec_with_browser = dummy_exec(
            1,
            true,
            vec![AdapterItem {
                url: "http://article.localhost:18080/sites/1/1".to_owned(),
                status: 200,
                title: Some("Oak Bench & Co.".to_owned()),
                main_text: Some(format!(
                    "{}\n\n{}",
                    answers.pages[0].name,
                    answers.pages[0].paragraphs.join("\n\n")
                )),
                format: Some("text".to_owned()),
                fields: None,
                script_marker: None,
                rendered_page: None,
                bytes: 512,
            }],
        );

        // Browser-backed extractor (e.g. Collie) does not declare NoBrowserOnHttp -> passes.
        let browser_cap = cap_with(vec![DeclaredGuarantee::ExtractsMainContent]);
        let ok_report = evaluate_smoke_trial_with_answers(
            "collie",
            "extraction",
            &browser_cap,
            &spec,
            &exec_with_browser,
            &obs,
            Some(Ok(&answers)),
        );
        assert!(
            ok_report.passed,
            "browser-backed extraction without NoBrowserOnHttp must pass: {:?}",
            ok_report.violations
        );

        // HTTP extractor declaring NoBrowserOnHttp -> fails if browser launched.
        let http_cap = cap_with(vec![
            DeclaredGuarantee::NoBrowserOnHttp,
            DeclaredGuarantee::ExtractsMainContent,
        ]);
        let fail_report = evaluate_smoke_trial_with_answers(
            "foxhound",
            "extraction",
            &http_cap,
            &spec,
            &exec_with_browser,
            &obs,
            Some(Ok(&answers)),
        );
        assert!(!fail_report.passed);
        assert!(!fail_report.guarantees_ok);
    }

    #[test]
    fn unknown_scenario_fails_closed() {
        let pg = fake_pg();
        let spec = build_smoke_spec(
            "bogus-scenario",
            &pg,
            5,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        let cap = cap_with(Vec::new());
        let obs = serde_json::json!({
            "requests": (1..=5)
                .map(|i| obs_req("realistic.localhost", &format!("/sites/5/{i}"), 200))
                .collect::<Vec<_>>()
        });
        let report = evaluate_smoke_trial_with_answers(
            "foxhound",
            "bogus-scenario",
            &cap,
            &spec,
            &dummy_exec(5, false, Vec::new()),
            &obs,
            None,
        );
        assert!(!report.passed);
        assert!(!report.oracle_ok);
        assert!(!report.guarantees_ok);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("unknown scenario")),
            "expected unknown scenario violation, got {:?}",
            report.violations
        );
    }

    fn actionability_page_result(
        task: &str,
        oracle_outcome: &str,
        actions: u64,
        extra_effects: u64,
        findings: u64,
    ) -> crate::collie_actions::ActionabilityPageResult {
        crate::collie_actions::ActionabilityPageResult {
            task: task.to_owned(),
            tool_succeeded: true,
            oracle_outcome: oracle_outcome.to_owned(),
            verified: oracle_outcome == "verified",
            actions_attempted: actions,
            actions_succeeded: actions,
            tool_error_code: None,
            oracle_observation_valid: true,
            oracle_observation_error: None,
            oracle_missing_effects: 0,
            oracle_extra_effects: extra_effects,
            oracle_findings: findings,
            initiated_navigation: None,
            navigation_committed: None,
            unique_target_enforced: None,
        }
    }

    fn unguarded_actionability_summary_clicking_duplicate(
        provenance_unguarded_actions: Option<u64>,
    ) -> crate::collie_actions::CollieActionSummary {
        use crate::collie_actions::{CollieActionSummary, CollieGuardMode};

        let results = vec![
            actionability_page_result("actionability/1", "verified", 1, 0, 0),
            actionability_page_result("actionability/2", "verified", 1, 0, 0),
            actionability_page_result("actionability/8", "false_success", 1, 0, 1),
            actionability_page_result("actionability/9", "false_success", 1, 1, 1),
            actionability_page_result("actionability/20", "verified", 4, 0, 0),
        ];
        CollieActionSummary {
            guard_mode: CollieGuardMode::GuardOff,
            force: true,
            actions_attempted: 8,
            actions_succeeded: 8,
            actionability_pages_ran: 5,
            actionability_pages_right: 3,
            actionability_results: results,
            provenance_unguarded_actions,
            provenance_forced_missing_unguarded: 0,
            cdp_commands: None,
        }
    }

    #[test]
    fn collie_smoke_same_work_allows_external_unguarded_competitor_without_unique_target_enforcement()
     {
        let summary = unguarded_actionability_summary_clicking_duplicate(None);
        let mut violations = Vec::new();
        assert!(
            check_collie_smoke_same_work("puppeteer-stagehand", 5, Some(&summary), &mut violations),
            "external unguarded competitor with valid observations must pass validate same_work: {violations:?}"
        );
        assert_eq!(violations, Vec::<String>::new());

        // Compare/release-gate action witness must still withhold win eligibility and
        // record the forced-dispatch UniqueTarget violation.
        let planned_tasks = crate::witness::action::ActionTrialInput::planned_tasks_from_plan(
            &crate::collie_actions::collie_smoke_actionability_tasks(),
        );
        let verdict = crate::witness::action::evaluate_action_trial(
            &crate::witness::action::ActionTrialInput {
                arm: "puppeteer-stagehand".to_owned(),
                expected_mode: CollieGuardMode::GuardOff,
                planned_tasks,
                adapter_ok: true,
                summary: Some(summary.clone()),
                enforce_collie_provenance: false,
            },
        );
        assert!(!verdict.forced_dispatch_contract_ok);
        assert!(!verdict.can_win);

        // Invalid oracle observation on an external unguarded competitor must still fail closed.
        let mut invalid_obs = summary;
        invalid_obs.actionability_results[3].oracle_observation_valid = false;
        let mut invalid_violations = Vec::new();
        assert!(
            !check_collie_smoke_same_work(
                "puppeteer-stagehand",
                5,
                Some(&invalid_obs),
                &mut invalid_violations
            ),
            "invalid oracle observation must still fail validate for external unguarded competitor"
        );
        assert_ne!(invalid_violations, Vec::<String>::new());
    }

    #[test]
    fn collie_smoke_same_work_rejects_collie_guard_off_unique_target_violation() {
        let summary = unguarded_actionability_summary_clicking_duplicate(Some(8));
        let mut violations = Vec::new();
        assert!(
            !check_collie_smoke_same_work("collie-guard-off", 5, Some(&summary), &mut violations),
            "collie-guard-off must still fail validate when ADR 0085 UniqueTarget is violated"
        );
        assert!(
            violations
                .iter()
                .any(|v| v.contains("actionability/9") || v.contains("unique_target")),
            "expected forced-dispatch violation naming actionability/9 or unique_target, got {violations:?}"
        );
    }

    #[test]
    fn collie_smoke_same_work_rejects_broken_or_nav_violating_external_unguarded_adapter() {
        use crate::collie_actions::{
            ActionabilityPageResult, CollieActionSummary, CollieGuardMode,
        };

        // 1. 0/5 failing external adapter (tool_succeeded=false, oracle_outcome="failed") MUST fail.
        let all_failed = CollieActionSummary {
            guard_mode: CollieGuardMode::GuardOff,
            force: true,
            actions_attempted: 5,
            actions_succeeded: 0,
            actionability_pages_ran: 5,
            actionability_pages_right: 0,
            actionability_results: [1, 2, 8, 9, 20]
                .into_iter()
                .map(|n| ActionabilityPageResult {
                    task: format!("actionability/{n}"),
                    tool_succeeded: false,
                    oracle_outcome: "failed".to_owned(),
                    verified: false,
                    actions_attempted: 1,
                    actions_succeeded: 0,
                    tool_error_code: Some("action_error".to_owned()),
                    oracle_observation_valid: true,
                    oracle_observation_error: None,
                    oracle_missing_effects: 1,
                    oracle_extra_effects: 0,
                    oracle_findings: 0,
                    initiated_navigation: None,
                    navigation_committed: None,
                    unique_target_enforced: None,
                })
                .collect(),
            provenance_unguarded_actions: None,
            provenance_forced_missing_unguarded: 0,
            cdp_commands: None,
        };
        let mut fail_violations = Vec::new();
        assert!(
            !check_collie_smoke_same_work(
                "puppeteer-stagehand",
                5,
                Some(&all_failed),
                &mut fail_violations
            ),
            "0/5 failing external unguarded adapter must fail check_collie_smoke_same_work"
        );
        assert_ne!(fail_violations, Vec::<String>::new());

        // 2. External unguarded adapter violating InitiatedNavigationCommitted MUST fail
        //    even when expected-success tasks otherwise passed.
        let mut nav_broken = unguarded_actionability_summary_clicking_duplicate(None);
        nav_broken.actionability_results[0].initiated_navigation = Some(true);
        nav_broken.actionability_results[0].navigation_committed = Some(false);
        let mut nav_violations = Vec::new();
        assert!(
            !check_collie_smoke_same_work(
                "puppeteer-stagehand",
                5,
                Some(&nav_broken),
                &mut nav_violations
            ),
            "InitiatedNavigationCommitted violation must fail external unguarded validate"
        );
        assert!(
            nav_violations
                .iter()
                .any(|v| v.contains("navigation") || v.contains("actionability/1")),
            "expected navigation commitment diagnostic, got {nav_violations:?}"
        );

        // 3. External unguarded adapter with false_success on normal expected-success task
        //    (`actionability/1`) MUST fail.
        let mut normal_false_success = unguarded_actionability_summary_clicking_duplicate(None);
        normal_false_success.actionability_results[0] =
            actionability_page_result("actionability/1", "false_success", 1, 0, 1);
        normal_false_success.actionability_pages_right = 2;
        let mut fs_violations = Vec::new();
        assert!(
            !check_collie_smoke_same_work(
                "puppeteer-stagehand",
                5,
                Some(&normal_false_success),
                &mut fs_violations
            ),
            "false_success on normal expected-success task must fail external unguarded validate"
        );
        assert_ne!(fs_violations, Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test reads child-mode env marker when re-executed with fake podman on PATH"
    )]
    fn verify_no_surviving_containers_cleans_up_leaked_containers_and_records_violation() {
        use crate::container_pod::{
            ContainerRunLabelGuard, tests::run_test_with_fake_podman_on_path,
        };

        const CHILD_ENV: &str = "GF_TEST_VALIDATE_CONTAINER_GUARD_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            let guard = ContainerRunLabelGuard::new("validate-firecrawl-99-8080");
            let mut violations = Vec::new();
            verify_no_surviving_containers(Some(guard), &mut violations);

            assert_eq!(
                violations.len(),
                1,
                "expected leak violation: {violations:?}"
            );
            assert!(
                violations[0].contains("2 surviving container(s)")
                    && violations[0].contains("validate-firecrawl-99-8080"),
                "unexpected violation: {:?}",
                violations[0]
            );
            return;
        }

        let calls = run_test_with_fake_podman_on_path(
            "validate::tests::verify_no_surviving_containers_cleans_up_leaked_containers_and_records_violation",
            (CHILD_ENV, "1"),
            &["cid-val-1", "cid-val-2"],
            "pod-val-1",
        );
        assert!(
            calls
                .iter()
                .any(|line| line == "rm -f --volumes -t 0 cid-val-1 cid-val-2"),
            "validate must force-remove leaked containers with --volumes; calls={calls:?}"
        );
        assert!(
            calls.iter().any(|line| line == "pod rm -f -t 0 pod-val-1"),
            "validate must force-remove leaked pods; calls={calls:?}"
        );
    }
}
