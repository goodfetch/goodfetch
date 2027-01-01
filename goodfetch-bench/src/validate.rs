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
use std::time::{Duration, Instant};

use goodfetch_protocol::settings::BROWSERS_PATH_VARIABLE;
use goodfetch_test_support::{ArticleAnswers, ROUTES, ReceivedRequests};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapter::{
    AdapterTrialExecution, AdapterTrialSpec, WarmAdapterSession, build_competitor,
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
    ProfileMapping, ScenarioCapability, default_registry_dir, default_scaffolds_dir,
    default_workspace_root, load_competitor_dir, resolve_competitor,
};
use crate::container_pod::{
    BENCH_POD_RUN_ENV, BENCH_POD_RUN_LABEL, ContainerPodEvidence, ContainerRunLabelGuard,
    validate_container_pod_evidence,
};
use crate::proving_ground::{ProvingGroundHandle, ProvingGroundLaunchOptions};
use crate::schema::MicroError;
use crate::session::native_backend;
use crate::types::{PageCacheMode, RenderedLifetimeEvidence, RunTermination};
use crate::witness::raw_visit::PoliteSession;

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

pub(crate) const EXECUTABLE_PAGE_CACHE: &str = "executable_page_cache";

/// Effective task controls that both validation and the trial ledger disclose.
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
        EXECUTABLE_PAGE_CACHE,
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

pub(crate) fn is_known_scenario(name: &str) -> bool {
    KnownScenario::parse(name).is_some()
}

/// Both validation and comparison use compact Proving ground observations
/// from this many pages, when every selected scenario has a counter witness.
pub const HIGH_RPS_BENCHMARK_OBSERVATIONS_PAGE_THRESHOLD: u64 = 1_000;

pub(crate) fn use_benchmark_observations<'a>(
    pages: u64,
    mut scenarios: impl Iterator<Item = &'a str>,
) -> bool {
    pages >= HIGH_RPS_BENCHMARK_OBSERVATIONS_PAGE_THRESHOLD
        && scenarios.all(|scenario| {
            matches!(
                KnownScenario::parse(scenario),
                Some(
                    KnownScenario::Raw
                        | KnownScenario::Realistic
                        | KnownScenario::Polite
                        | KnownScenario::Handled
                        | KnownScenario::Extraction
                        | KnownScenario::Rendered
                        | KnownScenario::Browser
                )
            )
        })
}

/// Minimum smoke pages for `realistic` so `/sites/<N>/moved/7` (`301` -> `/sites/<N>/7`)
/// is always linked and exercised.
pub(crate) const REALISTIC_MIN_SMOKE_PAGES: u64 = 7;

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
    /// Worker limit for validation, subject to the same caps as comparison.
    pub concurrency: u32,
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
            concurrency: 4,
            trial_timeout: Duration::from_secs(30),
            build_timeout: Duration::from_secs(180),
            compile_axis: CompileAxis::Base,
            guarantee_axis: GuaranteeAxis::Matched,
            proving_ground_bin: None,
            scenario_filter: None,
            browsers_path: None,
        }
    }

    fn start_proving_ground(
        &self,
        scenarios: &[(String, ScenarioCapability)],
    ) -> Result<ProvingGroundHandle, MicroError> {
        let options = ProvingGroundLaunchOptions {
            benchmark_observations: use_benchmark_observations(
                self.smoke_pages,
                scenarios.iter().map(|(name, _)| name.as_str()),
            ),
            ..ProvingGroundLaunchOptions::default()
        };
        ProvingGroundHandle::start_with_options(
            VALIDATE_PROVING_GROUND_SEED,
            self.proving_ground_bin.as_deref(),
            &options,
        )
    }

    fn check_limits(&self) -> Result<(), MicroError> {
        if self.smoke_pages == 0 || self.concurrency == 0 || self.trial_timeout.as_millis() == 0 {
            return Err(MicroError::InvalidArgument(
                "smoke pages, concurrency and trial timeout in milliseconds must be positive"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// Requested controls before scenario-specific limits and task selection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidateSettings {
    /// Requested number of pages per crawl.
    pub requested_pages: u64,
    /// Requested worker ceiling before applying adapter capabilities.
    pub requested_concurrency: u32,
    /// Build selected from the competitor manifest.
    pub compile_axis: CompileAxis,
    /// Guarantee profile requested for all jobs.
    pub guarantee_axis: GuaranteeAxis,
    /// Seed of the local test site.
    pub seed: u64,
}

impl From<&ValidateRequest> for ValidateSettings {
    fn from(req: &ValidateRequest) -> Self {
        Self {
            requested_pages: req.smoke_pages,
            requested_concurrency: req.concurrency,
            compile_axis: req.compile_axis,
            guarantee_axis: req.guarantee_axis,
            seed: VALIDATE_PROVING_GROUND_SEED,
        }
    }
}

/// Effective settings and independent observations for one validation job.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ValidateJob {
    /// Scenario-specific task count.
    pub expected_pages: u64,
    /// Worker ceiling delivered to the driver.
    pub concurrency: u32,
    /// Deadline passed to the adapter in milliseconds.
    pub timeout_ms: u64,
    /// Whether this job asks the adapter to honor each origin's robots policy.
    pub respect_robots: bool,
    /// Whether the requested task depends on JavaScript rendering.
    pub render_js: bool,
    /// Scenario-specific controls also recorded by the campaign.
    pub controls: BTreeMap<String, Value>,
    /// Whether the shared site DNS route was checked before dispatch.
    pub fixture_dns_verified: bool,
    /// Adapter's completion verdict, absent if it returned no result.
    pub adapter_reported_success: Option<bool>,
    /// Page count reported by the adapter before any independent checks.
    pub adapter_reported_pages: Option<u64>,
    /// Admitted page dispatches and effective native client settings.
    pub http_client: Option<Box<crate::types::HttpClientEvidence>>,
    /// Item records delivered, including duplicates and unsuccessful responses.
    pub adapter_items: Option<u64>,
    /// Number of client callbacks reported for a handled job.
    pub handler_calls: Option<u64>,
    /// Browser launch declared by the adapter, distinct from process evidence.
    pub adapter_reported_browser_launch: Option<bool>,
    /// Process identities, browser build, sandbox, cache and reuse evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rendered_lifetime: Option<RenderedLifetimeEvidence>,
    /// Successful pages observed at the site for this job.
    pub observed_pages: u64,
    /// Request counts and peaks at the site, when observable.
    pub traffic: Option<crate::types::SiteTraffic>,
}

impl ValidateJob {
    fn capture(
        spec: &AdapterTrialSpec,
        exec: &AdapterTrialExecution,
        observations: &Value,
        observed_pages: u64,
        prior: Option<(&PoliteSession, Instant)>,
    ) -> Self {
        let output = exec.output.as_ref();
        Self {
            expected_pages: spec.expected_pages,
            concurrency: spec.concurrency,
            timeout_ms: spec.timeout_ms,
            respect_robots: spec.respect_robots,
            render_js: spec.render_js,
            controls: shared_controls(spec),
            fixture_dns_verified: spec
                .extra
                .get("fixture_dns_verified")
                .and_then(Value::as_bool)
                == Some(true),
            adapter_reported_success: output.map(|o| o.ok),
            adapter_reported_pages: output.map(|o| o.pages_fetched),
            http_client: output.and_then(|o| o.http_client.clone()),
            adapter_items: output.map(|o| o.items.len() as u64),
            handler_calls: output.and_then(|o| o.handler_calls),
            adapter_reported_browser_launch: output.map(|o| o.browser_launched),
            rendered_lifetime: output.and_then(|o| o.rendered_lifetime.clone()),
            observed_pages,
            traffic: crate::witness::traffic::site_traffic(observations, prior),
        }
    }
}

/// Verification result for one `(scenario, allocator, lifecycle)` smoke check.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the report exposes delivery, oracle, guarantees and strict comparison results separately"
)]
pub struct ValidateScenarioReport {
    /// Scenario name (for example `raw`, `polite`, `extraction`).
    pub scenario: String,
    /// Lifecycle exercised (`cold` or `warm`).
    pub lifecycle: LifecycleKind,
    /// Allocator of the selected build, as declared in the manifest.
    pub allocator: String,
    /// Whether this build is the designated representative for the workload.
    pub primary_allocator: bool,
    /// Number of completed adapter jobs, including the second warm dispatch.
    pub jobs_checked: u32,
    /// Jobs in execution order, with independent server observations for each.
    pub jobs: Vec<ValidateJob>,
    /// Overall pass/fail for this `(scenario, lifecycle)` cell.
    pub passed: bool,
    /// Delivery, site, process and lifecycle checks passed independently of
    /// an observed browser profile that prevents strict comparison.
    pub functional_smoke_ok: bool,
    /// Specific known browser profile differences that prevent comparison.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub comparison_ineligible: Vec<String>,
    /// Whether the arm delivered the expected work, including browser resources.
    pub same_work_ok: bool,
    /// Whether the independent Proving ground oracle confirmed the work.
    pub oracle_ok: bool,
    /// Whether all declared behavioral guarantees passed.
    pub guarantees_ok: bool,
    /// Surviving child process count after teardown (`0` required).
    pub surviving_children: u32,
    /// Smallest delivered page count across the checked jobs.
    pub adapter_pages: u64,
    /// Smallest successful page count observed by the Proving ground per job.
    pub observed_pages: u64,
    /// Detailed failure violations (empty when `passed == true`).
    pub violations: Vec<String>,
}

/// Complete conformance report emitted by `goodfetch-bench validate`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ValidateReport {
    /// Report schema version.
    pub schema_version: String,
    /// Requested settings, retained even on a manifest or build failure.
    pub settings: ValidateSettings,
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
    /// Per `(scenario, allocator, lifecycle)` smoke-trial results.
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
    req.check_limits()?;
    let competitor = match resolve_request_competitor(req) {
        Ok(c) => c,
        Err(err) => return Ok(manifest_error_report(req, &err)),
    };
    let mut profiles =
        competitor
            .manifest
            .resolve_cell_profiles(req.compile_axis, req.guarantee_axis, true);
    if profiles.is_empty() {
        return Ok(failed_stage_report(
            req,
            &competitor,
            format!(
                "profile `{}-{}` is not defined in competitor.toml",
                req.compile_axis.label(),
                req.guarantee_axis.label()
            ),
        ));
    }
    let supported_scenarios =
        collect_supported_scenarios(&competitor, req.scenario_filter.as_deref());
    let canonical_chrome =
        resolve_validation_canonical_chrome(req, &competitor, &supported_scenarios)?;
    for profile in &mut profiles {
        if let Err(err) = build_competitor(&competitor, profile, req.build_timeout) {
            return Ok(failed_stage_report(
                req,
                &competitor,
                format!("{}: {err}", profile.allocator),
            ));
        }
        if let Some(browsers_path) = &req.browsers_path {
            profile.env.insert(
                BROWSERS_PATH_VARIABLE.to_owned(),
                browsers_path.to_string_lossy().into_owned(),
            );
        }
        if let Some(chrome) = &canonical_chrome {
            inject_canonical_chrome_env(&mut profile.env, chrome);
        }
    }

    let pg = req.start_proving_ground(&supported_scenarios)?;
    let mut violations = Vec::new();
    if supported_scenarios.is_empty() {
        violations.push("no supported scenarios matched for validation".to_owned());
    }
    let site = ValidationSite {
        req,
        backend,
        competitor: &competitor,
        chrome: canonical_chrome.as_ref(),
        pg: &pg,
    };
    let mut scenario_reports = Vec::new();
    for mut profile in profiles {
        let guard = inject_container_run_label(&competitor, &mut profile, pg.address().port())
            .map(ContainerRunLabelGuard::new);
        for &lifecycle in &competitor.manifest.lifecycles {
            for (scenario, cap) in &supported_scenarios {
                scenario_reports.push(site.check(
                    &profile,
                    scenario,
                    cap,
                    lifecycle,
                    &mut violations,
                )?);
            }
        }
        verify_no_surviving_containers(guard, &mut violations);
    }

    let passed = violations.is_empty()
        && !scenario_reports.is_empty()
        && scenario_reports.iter().all(|r| r.passed);

    Ok(ValidateReport {
        schema_version: VALIDATE_REPORT_SCHEMA_VERSION.to_owned(),
        settings: req.into(),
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
    let needs_chrome = supported_scenarios
        .iter()
        .any(|(scenario, _)| uses_chrome(competitor, scenario, req.guarantee_axis));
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
            report.functional_smoke_ok = false;
            report.passed = false;
        }
        Some(evidence) => {
            let pod_violations =
                validate_container_pod_evidence(container_manifest, evidence, &report.scenario);
            if !pod_violations.is_empty() {
                report.violations.extend(pod_violations);
                report.guarantees_ok = false;
                report.functional_smoke_ok = false;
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

fn failed_stage_report(
    req: &ValidateRequest,
    competitor: &LoadedCompetitor,
    violation: String,
) -> ValidateReport {
    ValidateReport {
        schema_version: VALIDATE_REPORT_SCHEMA_VERSION.to_owned(),
        settings: req.into(),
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

struct ValidationSite<'a> {
    req: &'a ValidateRequest,
    backend: &'a dyn HostBackend,
    competitor: &'a LoadedCompetitor,
    chrome: Option<&'a CanonicalChrome>,
    pg: &'a ProvingGroundHandle,
}

#[derive(Clone, Copy)]
struct SmokeArm<'a> {
    name: &'a str,
    service: bool,
    allocator: &'a str,
    primary_allocator: bool,
    prior: Option<(&'a PoliteSession, Instant)>,
}

impl ValidationSite<'_> {
    fn check(
        &self,
        profile: &ProfileMapping,
        scenario: &str,
        cap: &ScenarioCapability,
        lifecycle: LifecycleKind,
        violations: &mut Vec<String>,
    ) -> Result<ValidateScenarioReport, MicroError> {
        let manifest = &self.competitor.manifest;
        let arm = SmokeArm {
            name: &manifest.name,
            service: manifest.container.is_some(),
            allocator: &profile.allocator,
            primary_allocator: self.req.compile_axis != CompileAxis::Peak
                || manifest
                    .documented_primary_allocator(scenario)
                    .is_none_or(|name| name == profile.allocator),
            prior: None,
        };
        if KnownScenario::parse(scenario).is_none() {
            return Ok(arm.failure(
                scenario,
                lifecycle,
                format!("unknown scenario `{scenario}` has no validation contract"),
            ));
        }
        let profile = self.competitor.scenario_profile(profile, scenario);
        let spec =
            build_validation_spec(self.req, self.competitor, scenario, self.pg, self.chrome)?;
        let evaluate = |arm: SmokeArm<'_>,
                        exec: &AdapterTrialExecution,
                        obs: &Value,
                        pod: Option<&ContainerPodEvidence>| {
            let mut report = evaluate_smoke_trial(arm, scenario, cap, &spec, exec, obs, self.pg);
            check_container_pod_contract(self.competitor, pod, exec, &mut report);
            report
        };
        if lifecycle == LifecycleKind::Cold {
            self.pg.reset_observations()?;
            return Ok(
                match run_cold_trial_with_pod_evidence(
                    self.backend,
                    self.competitor,
                    &profile,
                    &spec,
                    PageCacheMode::Unchanged,
                    &[],
                ) {
                    Ok((exec, pod)) => evaluate(arm, &exec, &self.pg.observations()?, pod.as_ref()),
                    Err(err) => arm.failure(scenario, lifecycle, err.to_string()),
                },
            );
        }

        let mut session = match WarmAdapterSession::start(
            self.backend,
            self.competitor,
            &profile,
            &[],
            PageCacheMode::Unchanged,
            self.req.trial_timeout,
        ) {
            Ok(session) => session,
            Err(err) => return Ok(arm.failure(scenario, lifecycle, err.to_string())),
        };
        let mut cache = spec
            .tracks_policy_origins(lifecycle)
            .then(PoliteSession::default);
        let clock = goodfetch_engine::clock::Clock::system();
        let result = check_warm_jobs(arm.name, scenario, |attempt| {
            self.pg.reset_observations()?;
            let began = clock.now().into_std();
            let (exec, pod) =
                match session.run_trial_with_pod_evidence(self.backend, attempt, &spec) {
                    Ok(pair) => pair,
                    Err(err) => return Ok(arm.failure(scenario, lifecycle, err.to_string())),
                };
            let obs = self.pg.observations()?;
            let trial = SmokeArm {
                prior: cache.as_ref().map(|cache| (cache, began)),
                ..arm
            };
            let report = evaluate(trial, &exec, &obs, pod.as_ref());
            if report.passed
                && let Some(cache) = &mut cache
            {
                cache.learn(&obs, began);
            }
            Ok(report)
        });
        let survivors = match session.close() {
            Ok(survivors) => survivors,
            Err(error) => return Ok(arm.failure(scenario, lifecycle, error.to_string())),
        };
        if survivors > 0 {
            violations.push(format!(
                "warm {scenario} session left {survivors} surviving child process(es) after quit"
            ));
        }
        result
    }
}

fn check_warm_jobs(
    arm: &str,
    scenario: &str,
    mut run: impl FnMut(&str) -> Result<ValidateScenarioReport, MicroError>,
) -> Result<ValidateScenarioReport, MicroError> {
    let mut report = run(&format!("validate-{scenario}-warm-1"))?;
    // Access checks have their own task budget. Workload validation must
    // also verify the next job in the same process, after a site reset.
    if scenario == "w8-antibot" || report.jobs_checked == 0 {
        return Ok(report);
    }
    let next = run(&format!("validate-{scenario}-warm-2"))?;
    report.jobs_checked += next.jobs_checked;
    report.jobs.extend(next.jobs);
    report.adapter_pages = report.adapter_pages.min(next.adapter_pages);
    report.observed_pages = report.observed_pages.min(next.observed_pages);
    report.surviving_children = report
        .surviving_children
        .saturating_add(next.surviving_children);
    report.oracle_ok &= next.oracle_ok;
    report.guarantees_ok &= next.guarantees_ok;
    report.functional_smoke_ok &= next.functional_smoke_ok;
    for reason in next.comparison_ineligible {
        if !report.comparison_ineligible.contains(&reason) {
            report.comparison_ineligible.push(reason);
        }
    }
    report.same_work_ok &= next.same_work_ok;
    report.passed &= next.passed;
    report.violations.extend(
        next.violations
            .into_iter()
            .map(|message| format!("job 2: {message}")),
    );
    if !matches!(scenario, "browser" | "rendered") {
        return Ok(report);
    }
    let violations = if let [first, second] = report.jobs.as_slice()
        && let (Some(a), Some(b)) = (&first.rendered_lifetime, &second.rendered_lifetime)
    {
        use crate::witness::rendered::{expected_lifetime_condition, verify_lifecycle_sequence};
        verify_lifecycle_sequence(
            LifecycleKind::Warm,
            &[a, b],
            expected_lifetime_condition(arm, LifecycleKind::Warm),
        )
        .violations
    } else {
        vec!["could not verify both warm browser jobs".to_owned()]
    };
    if !violations.is_empty() {
        report.guarantees_ok = false;
        report.same_work_ok = false;
        report.functional_smoke_ok = false;
        report.passed = false;
        report.violations.extend(violations);
    }
    Ok(report)
}

pub(crate) fn uses_chrome(
    comp: &LoadedCompetitor,
    scenario: &str,
    guarantee: GuaranteeAxis,
) -> bool {
    if comp.manifest.container.is_some() || comp.manifest.name == "camoufox" {
        return false;
    }
    scenario_requires_canonical_chrome(scenario)
        || (scenario == "extraction" && comp.manifest.name == "collie")
        || (scenario == "handled"
            && comp.manifest.name == "foxhound"
            && guarantee == GuaranteeAxis::Default)
}
fn build_validation_spec(
    req: &ValidateRequest,
    competitor: &LoadedCompetitor,
    scenario: &str,
    pg: &ProvingGroundHandle,
    canonical_chrome: Option<&CanonicalChrome>,
) -> Result<AdapterTrialSpec, MicroError> {
    let mut spec = build_smoke_spec(
        scenario,
        pg,
        req.smoke_pages,
        req.compile_axis,
        req.guarantee_axis,
        req.trial_timeout,
    );
    if spec.expected_pages == 0 {
        return Err(MicroError::InvalidArgument(format!(
            "no verified workload advertised by the Proving ground for {scenario}"
        )));
    }
    let manifest = &competitor.manifest;
    prepare_fixture_route(&mut spec, pg)?;
    spec.concurrency =
        scenario_concurrency(scenario, req.concurrency, manifest.scenarios.get(scenario));
    apply_competitor_controls(&mut spec, &manifest.name);
    if let Some(chrome) = canonical_chrome
        && uses_chrome(competitor, scenario, req.guarantee_axis)
    {
        inject_expected_chrome_version_spec(&mut spec.extra, chrome);
    }
    Ok(spec)
}

/// Public selector recipe shared by the ranked Layer 3 text crawls. This
/// measures an implementation on a known template, not unseen-site accuracy.
pub(crate) const ARTICLE_FIELDS: &str = "title, article.item > p";

/// Apply the same product-specific controls in both validation and comparison.
pub(crate) fn apply_competitor_controls(spec: &mut AdapterTrialSpec, competitor: &str) {
    if spec.scenario == "extraction" {
        let method = match competitor {
            "firecrawl" | "firecrawl-local" | "webclaw" => {
                "service HTML, article paragraphs without ads"
            }
            "collie" | "foxhound" if spec.guarantee_axis == GuaranteeAxis::Default => "automatic",
            _ => ARTICLE_FIELDS,
        };
        spec.extra.insert("extraction_method".into(), method.into());
        spec.extra.insert(
            "format".into(),
            crate::witness::snapshot::ExtractionFormat::Text
                .label()
                .into(),
        );
    }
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

    let w8_expected = w8_plan.as_ref().map_or(0, Vec::len) as u64;
    let (seed_url, expected_pages, respect_robots, render_js, extract_main_content) =
        smoke_spec_defaults(scenario, port, pages, w8_expected);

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

    let mut spec = AdapterTrialSpec {
        scenario: scenario.to_owned(),
        seed_url,
        proving_ground_addr: pg.address().to_string(),
        expected_pages,
        concurrency: scenario_concurrency(scenario, 4, None),
        compile_axis,
        guarantee_axis,
        profile_name: format!("{}-{}", compile_axis.label(), guarantee_axis.label()),
        respect_robots,
        render_js,
        extract_main_content,
        timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(30_000),
        extra,
    };
    apply_profile_controls(&mut spec);
    spec
}

/// Reapply all settings that depend on the guarantee axis when a campaign
/// clones a scenario template. In particular Default retains its own Session.
pub(crate) fn apply_profile_controls(spec: &mut AdapterTrialSpec) {
    match spec.scenario.as_str() {
        "handled" => spec.respect_robots = spec.guarantee_axis == GuaranteeAxis::Default,
        "rendered" if spec.guarantee_axis == GuaranteeAxis::Matched => {
            spec.extra.insert(
                "identity_profile".to_owned(),
                Value::from(crate::types::RenderedIdentityProfile::SharedPublicIdentity.as_str()),
            );
        }
        "rendered" => {
            spec.extra.remove("identity_profile");
        }
        _ => {}
    }
}

/// A cap is a maximum, even for an adapter which accepts a higher argument.
/// A single navigation or sequential action plan uses one worker.
pub(crate) fn scenario_concurrency(
    scenario: &str,
    requested: u32,
    capability: Option<&ScenarioCapability>,
) -> u32 {
    if matches!(
        KnownScenario::parse(scenario),
        Some(KnownScenario::Browser | KnownScenario::Collie | KnownScenario::W8Antibot)
    ) {
        return 1;
    }
    let maximum = capability
        .and_then(|cap| cap.max_concurrency)
        .unwrap_or(u32::MAX);
    requested.min(maximum).max(1)
}

pub(crate) fn smoke_spec_defaults(
    scenario: &str,
    port: u16,
    pages: u64,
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
            false,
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

/// Resolve the scenario once, before the worker clock starts. Every worker
/// receives the same checked PG address. Sending the resolver itself would
/// make only drivers that know about it pay for an additional TCP query.
pub(crate) fn prepare_fixture_route(
    spec: &mut AdapterTrialSpec,
    pg: &ProvingGroundHandle,
) -> Result<(), MicroError> {
    let verified = pg.dns_address().is_some();
    if verified
        || pg
            .network_link()
            .is_some_and(|link| link.profile.is_shaped())
    {
        let host = crate::witness::raw_visit::NormalizedIdentity::parse_url(&spec.seed_url)
            .map_err(MicroError::InvalidArgument)?
            .host;
        if pg.resolve_fixture_host(&host)?.as_slice() != [pg.address().ip()] {
            return Err(MicroError::WorkerFailed {
                brick: "proving-ground-dns".into(),
                detail: format!("shared DNS for {host} does not match the Proving ground route"),
            });
        }
    }
    spec.extra.remove("dns_server");
    spec.extra
        .insert("fixture_dns_verified".into(), Value::Bool(verified));
    Ok(())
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
    arm: SmokeArm<'_>,
    scenario: &str,
    cap: &ScenarioCapability,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    observations: &Value,
    pg: &ProvingGroundHandle,
) -> ValidateScenarioReport {
    let competitor_name = arm.name;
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
        arm,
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
pub(crate) fn evaluate_smoke_trial_with_answers(
    competitor_name: &str,
    scenario: &str,
    cap: &ScenarioCapability,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    observations: &Value,
    article_answers: Option<Result<&ArticleAnswers, &str>>,
) -> ValidateScenarioReport {
    evaluate_smoke_trial_with_answers_and_w8(
        SmokeArm {
            name: competitor_name,
            service: false,
            allocator: "system",
            primary_allocator: true,
            prior: None,
        },
        scenario,
        cap,
        spec,
        exec,
        observations,
        article_answers,
        &BTreeMap::new(),
    )
}

fn smoke_page_count(
    competitor_name: &str,
    scenario: &str,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    violations: &mut Vec<String>,
) -> (u64, bool) {
    let mut same_work_ok = false;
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
                violations,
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
    (adapter_pages, same_work_ok)
}

#[expect(
    clippy::too_many_arguments,
    reason = "smoke trial evaluator threads competitor, scenario, capability, spec, execution, observations, article answers, and W8 oracle answers"
)]
fn evaluate_smoke_trial_with_answers_and_w8(
    arm: SmokeArm<'_>,
    scenario: &str,
    cap: &ScenarioCapability,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    observations: &Value,
    article_answers: Option<Result<&ArticleAnswers, &str>>,
    w8_oracle_answers: &BTreeMap<String, Value>,
) -> ValidateScenarioReport {
    let competitor_name = arm.name;
    let mut violations = Vec::new();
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

    let (adapter_pages, same_work_ok) =
        smoke_page_count(competitor_name, scenario, spec, exec, &mut violations);

    let observed_requests = ReceivedRequests::read(observations).ok();
    let (observed_pages, oracle_ok) = count_observed_scenario_pages(
        scenario,
        observed_requests.as_ref(),
        observations,
        spec.expected_pages,
        &mut violations,
    );

    let mut comparison_ineligible = Vec::new();
    let functional_guarantees = check_guarantees(
        arm,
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
        &mut comparison_ineligible,
    );

    // Keep the two page counts for diagnosis. The scenario witness must
    // also confirm the task, including redirects, callbacks or article text.
    // Profile differences are recorded separately from delivery.
    let same_work_ok =
        same_work_ok && functional_guarantees && exec.output.as_ref().is_some_and(|o| o.ok);
    let oracle_ok = oracle_ok && functional_guarantees;
    let functional_smoke_ok =
        violations.is_empty() && same_work_ok && oracle_ok && exec.surviving_children == 0;
    if let Some(job) = crate::witness::traffic::HttpJob::for_adapter(spec, arm.name, arm.service)
        && let Some(reason) = job.discrepancy(
            exec.output.as_ref().and_then(|o| o.http_client.as_deref()),
            same_work_ok && oracle_ok,
        )
    {
        comparison_ineligible.push(reason.to_owned());
    }
    let guarantees_ok = functional_guarantees && comparison_ineligible.is_empty();
    violations.extend(comparison_ineligible.iter().cloned());

    ValidateScenarioReport {
        scenario: scenario.to_owned(),
        lifecycle: exec.lifecycle,
        allocator: arm.allocator.to_owned(),
        primary_allocator: arm.primary_allocator,
        jobs_checked: 1,
        jobs: vec![ValidateJob::capture(
            spec,
            exec,
            observations,
            observed_pages,
            arm.prior,
        )],
        passed: functional_smoke_ok && guarantees_ok,
        functional_smoke_ok,
        comparison_ineligible,
        same_work_ok,
        oracle_ok,
        guarantees_ok,
        surviving_children: exec.surviving_children,
        adapter_pages,
        observed_pages,
        violations,
    }
}

/// A diagnostic count of successful case requests. Robots and automatic
/// icons are out of scope. Scenario witnesses verify identities and repeats.
pub(crate) fn count_observed_200_requests(scenario: &str, observations: Option<&Value>) -> u64 {
    let Some(hosts) = observations
        .filter(|obs| obs.get("mode").and_then(Value::as_str) == Some("benchmark_counters"))
        .and_then(|obs| obs.get("hosts"))
        .and_then(Value::as_object)
    else {
        return 0;
    };
    hosts
        .iter()
        .filter(|(host, _)| matches_scenario_host_name(scenario, host))
        .filter_map(|(_, snap)| snap.get("case_200_requests")?.as_u64())
        .fold(0, u64::saturating_add)
}

fn count_observed_scenario_pages(
    scenario: &str,
    observed_requests: Option<&ReceivedRequests>,
    observations: &Value,
    expected_pages: u64,
    violations: &mut Vec<String>,
) -> (u64, bool) {
    let count = if let Some(received) = observed_requests {
        received
            .of_the_case()
            .filter(|req| {
                req.status == Some(200) && matches_scenario_host(scenario, &req.host, &req.target)
            })
            .map(|req| (req.host.as_str(), req.target.as_str()))
            .collect::<BTreeSet<_>>()
            .len() as u64
    } else if scenario == "browser" {
        use crate::witness::raw_visit::{ExpectedRawGraph, verify_raw_server_observations};
        // The 151 responses include 150 resources. Only the complete graph
        // proves that one browser page was served in counter mode.
        let server =
            verify_raw_server_observations(&ExpectedRawGraph::page_load(), Some(observations));
        u64::from(server.ok)
    } else if matches!(scenario, "handled" | "extraction") {
        let requests = count_observed_200_requests(scenario, Some(observations));
        // The article host records bounded repeats separately. Keep the
        // requests in site traffic while counting the distinct pages here.
        let revisits = observations
            .pointer("/hosts/article.localhost/article_revisits")
            .and_then(Value::as_array);
        if revisits.is_none() && requests > expected_pages {
            violations.push("extra article requests lack distinct visit evidence".to_owned());
            return (0, false);
        }
        requests.saturating_sub(revisits.map_or(0, |pages| pages.len() as u64))
    } else if matches!(scenario, "raw" | "realistic" | "polite" | "rendered") {
        count_observed_200_requests(scenario, Some(observations))
    } else {
        violations.push("failed to decode Proving ground `GET /observations` requests".to_owned());
        return (0, false);
    };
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

fn check_smoke_robots(
    known: KnownScenario,
    cap: &ScenarioCapability,
    observed_requests: Option<&ReceivedRequests>,
    violations: &mut Vec<String>,
) -> bool {
    let mut guarantees_ok = true;
    // The per-origin polite witness also verifies the order of requests
    // and accepts only fresh proofs from the same warm Default process.
    let must_check_robots = known != KnownScenario::Polite
        && cap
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
    guarantees_ok
}

#[expect(
    clippy::too_many_arguments,
    reason = "guarantee verification threads scenario identity, capability, spec, execution, observations, counts, extraction answers, and violation accumulator"
)]
fn check_guarantees(
    arm: SmokeArm<'_>,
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
    comparison_ineligible: &mut Vec<String>,
) -> bool {
    let competitor_name = arm.name;
    let Some(known) = known_scenario else {
        return false;
    };
    let mut guarantees_ok = check_smoke_robots(known, cap, observed_requests, violations);

    // `auto` legitimately launches a browser for adaptive sampling and must never fail
    // `NoBrowserOnHttp`. `handled` on `Default` also uses automatic tier selection (`fetch.tier = "auto"`),
    // while `handled` on `Matched` enforces HTTP-only work (`#4777`). Only Collie
    // runs the separate browser-backed extraction control.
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
        ) || (known == KnownScenario::Extraction
            && !matches!(competitor_name, "collie" | "collie@previous"))
            || cap.guarantees.contains(&DeclaredGuarantee::NoBrowserOnHttp));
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
        arm,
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
        comparison_ineligible,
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

    if matches!(known, KnownScenario::Browser | KnownScenario::Rendered)
        && let Some(output) = &exec.output
        && let Err(error) = crate::witness::browser::verify_browser_processes(
            competitor_name,
            exec.lifecycle,
            spec,
            output,
        )
    {
        violations.push(format!("browser process evidence failed: {error}"));
        guarantees_ok = false;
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
    arm: SmokeArm<'_>,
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
    comparison_ineligible: &mut Vec<String>,
) -> bool {
    let competitor_name = arm.name;
    match known {
        KnownScenario::Raw | KnownScenario::Polite | KnownScenario::Realistic => {
            check_raw_visit_contract(spec, exec, raw_observations, arm.prior, violations)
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
        KnownScenario::Auto | KnownScenario::Browser => {
            let Some(output) = &exec.output else {
                return false;
            };
            let result = if known == KnownScenario::Browser {
                crate::witness::browser::verify_page_load(
                    competitor_name,
                    spec,
                    output,
                    Some(raw_observations),
                )
            } else {
                crate::witness::browser::verify_adaptive_sampling(
                    spec,
                    output,
                    Some(raw_observations),
                )
            };
            if let Err(crate::witness::browser::BrowserEvidenceError::IncompatibleProfile(reason)) =
                result
            {
                comparison_ineligible.push(reason);
            } else if let Err(error) = result {
                violations.push(format!("{} guarantee failed: {error}", spec.scenario));
                return false;
            }
            true
        }
        KnownScenario::Rendered => check_rendered_contract(
            competitor_name,
            spec,
            exec,
            raw_observations,
            violations,
            comparison_ineligible,
        ),
        KnownScenario::W8Antibot => check_w8_antibot_contract(
            competitor_name,
            spec,
            exec,
            raw_observations,
            w8_oracle_answers,
            violations,
        ),
        KnownScenario::Extraction => {
            let server =
                crate::witness::raw_visit::verify_extraction_requests(spec, Some(raw_observations));
            if let Some(reason) = server.failure_reason {
                violations.push(format!("extraction site witness failed: {reason}"));
            }
            server.ok
        }
        KnownScenario::Collie => true,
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
        if crate::antibot_w8::rung1_core_browser_tasks()
            .iter()
            .all(|task| ids.contains(&task.task_id))
        {
            return crate::antibot_w8::resolve_w8_tasks_from_advertised_ids(&ids, include_rung2);
        }
    }
    Vec::new()
}

fn check_rendered_contract(
    arm: &str,
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    raw_observations: &Value,
    violations: &mut Vec<String>,
    comparison_ineligible: &mut Vec<String>,
) -> bool {
    let Some(output) = &exec.output else {
        return false;
    };
    let contract = crate::witness::rendered::RenderedExpectedContract::from_spec(spec);
    let verdict = crate::witness::rendered::verify_rendered_trial(
        &crate::witness::rendered::RenderedTrialInput {
            arm,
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
    if verdict.delivery_ok
        && let Some(reason) = verdict.eligibility.reason()
    {
        comparison_ineligible.push(reason.to_owned());
    } else if !verdict.ok() {
        if let Some(reason) = verdict.failure_reason {
            violations.push(format!("rendered witness failed: {reason}"));
        } else {
            violations.push("rendered witness failed".to_owned());
        }
    }
    verdict.delivery_ok
}

fn check_raw_visit_contract(
    spec: &AdapterTrialSpec,
    exec: &AdapterTrialExecution,
    raw_observations: &Value,
    prior: Option<(&PoliteSession, Instant)>,
    violations: &mut Vec<String>,
) -> bool {
    let Some(output) = &exec.output else {
        return false;
    };
    let verdict = crate::witness::raw_visit::evaluate_raw_visit_with_cache(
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
        prior,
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
        &spec.seed_url,
    );
    if output.pages_fetched != spec.expected_pages {
        violations.push(format!(
            "extraction reported {} page(s), expected {}",
            output.pages_fetched, spec.expected_pages
        ));
        return false;
    }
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

impl SmokeArm<'_> {
    fn failure(
        self,
        scenario: &str,
        lifecycle: LifecycleKind,
        reason: String,
    ) -> ValidateScenarioReport {
        ValidateScenarioReport {
            scenario: scenario.to_owned(),
            lifecycle,
            allocator: self.allocator.to_owned(),
            primary_allocator: self.primary_allocator,
            jobs_checked: 0,
            jobs: Vec::new(),
            passed: false,
            functional_smoke_ok: false,
            comparison_ineligible: Vec::new(),
            same_work_ok: false,
            oracle_ok: false,
            guarantees_ok: false,
            surviving_children: 0,
            adapter_pages: 0,
            observed_pages: 0,
            violations: vec![reason],
        }
    }
}

fn manifest_error_report(req: &ValidateRequest, err: &ManifestError) -> ValidateReport {
    ValidateReport {
        schema_version: VALIDATE_REPORT_SCHEMA_VERSION.to_owned(),
        settings: req.into(),
        competitor: req.target.clone(),
        display_name: req.target.clone(),
        ecosystem: "unknown".to_owned(),
        version: "unknown".to_owned(),
        manifest_ok: false,
        build_ok: false,
        passed: false,
        violations: vec![err.to_string()],
        scenarios: Vec::new(),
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
                url: spec.seed_url.clone(),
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
            http_client: None,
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
            "{}\n\n{}",
            answers.pages[0].name,
            answers.pages[0].paragraphs.join("\n\n")
        );
        let output = AdapterTrialOutput {
            ok: true,
            error: None,
            pages_fetched: 1,
            items: vec![AdapterItem {
                url: spec.seed_url.clone(),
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
            http_client: None,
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
        leaky.items[0].main_text = Some(format!(
            "{full_body}\n\nSponsored offer from Harbourline Freight: extra ad line."
        ));
        let mut ads = Vec::new();
        assert!(!check_extraction_oracle(&spec, &leaky, &answers, &mut ads));
        assert!(ads.iter().any(|v| v.contains("leaked boilerplate")));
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
                url: spec.seed_url.clone(),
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
            http_client: None,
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

    #[test]
    fn unavailable_task_inventory_does_not_invent_a_w8_workload() {
        let offline = ProvingGroundHandle::connect("127.0.0.1:0".parse().expect("address"));
        let spec = build_smoke_spec(
            "w8-antibot",
            &offline,
            3,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(3),
        );
        assert_eq!(spec.expected_pages, 0);
        assert_eq!(discover_w8_tasks(&offline, false), Vec::new());
    }

    #[rstest::rstest]
    #[case::modified_browser("camoufox", "browser", false)]
    #[case::normal_browser("playwright", "browser", true)]
    #[case::automatic_handler("foxhound", "handled", true)]
    #[case::http_only("foxhound", "raw", false)]
    fn validation_pins_chrome_only_for_the_expected_engine(
        #[case] name: &str,
        #[case] scenario: &str,
        #[case] should_pin: bool,
    ) {
        let root = default_workspace_root();
        let comp =
            load_competitor_dir(&default_registry_dir(&root).join(name), &root).expect("registry");
        let mut req = ValidateRequest::for_target(name);
        req.guarantee_axis = GuaranteeAxis::Default;
        let chrome = CanonicalChrome {
            executable: std::path::PathBuf::from("chrome"),
            browsers_path: None,
            version_string: "159.0.8154.6".into(),
        };
        let spec =
            build_validation_spec(&req, &comp, scenario, &fake_pg(), Some(&chrome)).expect("spec");
        assert_eq!(
            spec.extra
                .contains_key(crate::chrome::EXPECTED_CHROME_VERSION_SPEC_KEY),
            should_pin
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
            launch_unix_micros: None,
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
                http_client: None,
            }),
            diagnostic: None,
        }
    }

    fn dummy_http_exec(count: u64, items: Vec<AdapterItem>) -> AdapterTrialExecution {
        let mut exec = dummy_exec(count, false, items);
        exec.output.as_mut().unwrap().http_client =
            Some(crate::types::HttpClientEvidence::fixture(4, 30_000));
        exec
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
    fn only_matched_rendered_requests_one_shared_public_identity() {
        let pg = fake_pg();
        for (scenario, axis, required) in [
            ("rendered", GuaranteeAxis::Matched, true),
            ("rendered", GuaranteeAxis::Default, false),
            ("browser", GuaranteeAxis::Matched, false),
        ] {
            let spec = build_smoke_spec(
                scenario,
                &pg,
                5,
                CompileAxis::Base,
                axis,
                Duration::from_secs(30),
            );
            assert_eq!(
                spec.extra.get("identity_profile").and_then(Value::as_str),
                required.then_some("shared_public_identity")
            );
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

    #[rstest::rstest]
    #[case::recent(1, true)]
    #[case::expired(24, false)]
    fn validation_reports_only_fresh_policy_reuse_from_the_previous_warm_job(
        #[case] hours: u64,
        #[case] authorized: bool,
    ) {
        let pg = fake_pg();
        let spec = build_smoke_spec(
            "polite",
            &pg,
            1,
            CompileAxis::Peak,
            GuaranteeAxis::Default,
            Duration::from_secs(30),
        );
        let mut items = realistic_items(1);
        items[0].url.clone_from(&spec.seed_url);
        let mut exec = dummy_exec(1, false, items);
        exec.lifecycle = LifecycleKind::Warm;
        let start = goodfetch_engine::clock::Clock::system().now().into_std();
        let mut cache = PoliteSession::default();
        cache.learn(
            &serde_json::json!({"requests": [
                obs_req("polite-1.localhost", "/robots.txt", 200),
                obs_req("polite-2.localhost", "/robots.txt", 200)
            ]}),
            start,
        );
        let report = evaluate_smoke_trial(
            SmokeArm {
                name: "foxhound",
                service: false,
                allocator: "mimalloc",
                primary_allocator: true,
                prior: Some((&cache, start + Duration::from_hours(hours))),
            },
            "polite",
            &cap_with(vec![DeclaredGuarantee::RespectsRobotsTxt]),
            &spec,
            &exec,
            &serde_json::json!({"requests": [obs_req("polite-1.localhost", "/sites/1/1", 200)]}),
            &pg,
        );
        assert_eq!(report.passed, authorized, "{report:#?}");
        let traffic = report.jobs[0].traffic.as_ref().unwrap();
        assert_eq!(traffic.prior_policy_origins.len(), usize::from(authorized));
        let json = serde_json::to_value(traffic).unwrap();
        assert_eq!(
            json.get("prior_robots_lookups"),
            json.get("prior_policy_origins")
        );
        assert_eq!(
            traffic.prior_policy_origins.contains("polite-1.localhost"),
            authorized
        );
    }

    #[test]
    fn warm_http_delivery_must_survive_the_second_dispatch() {
        let pg = fake_pg();
        let spec = build_smoke_spec(
            "raw",
            &pg,
            1,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        let mut exec = dummy_http_exec(1, realistic_items(1));
        exec.lifecycle = LifecycleKind::Warm;
        let result = check_warm_jobs("scrapy", "raw", |attempt| {
            let observations = if attempt.ends_with("-1") {
                serde_json::json!({"requests": [obs_req("realistic.localhost", "/sites/1/1", 200)]})
            } else {
                serde_json::json!({"requests": []})
            };
            Ok(evaluate_smoke_trial_with_answers(
                "scrapy",
                "raw",
                &cap_with(vec![]),
                &spec,
                &exec,
                &observations,
                None,
            ))
        })
        .unwrap();
        assert_eq!(result.jobs_checked, 2);
        assert!(!result.passed && !result.oracle_ok);
        assert_ne!(result.violations, Vec::<String>::new());
        assert!(result.violations.iter().all(|v| v.starts_with("job 2: ")));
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
        apply_competitor_controls(&mut spec, &req.target);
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
    fn single_document_validation_labels_only_the_one_worker_it_can_use() {
        let spec = build_smoke_spec(
            "browser",
            &fake_pg(),
            1_000,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        assert_eq!((spec.expected_pages, spec.concurrency), (1, 1));
    }

    #[rstest::rstest]
    #[case::below_threshold(999, "raw", false)]
    #[case::at_threshold(1_000, "realistic", true)]
    #[case::above_threshold(1_001, "polite", true)]
    #[case::browser_resources(1_000, "browser", true)]
    #[case::adaptive_sampling(1_000, "auto", false)]
    #[case::individual_actions(1_000, "collie", false)]
    #[case::individual_tasks(1_000, "w8-antibot", false)]
    #[case::unknown_evidence(1_000, "unsupported", false)]
    fn compact_observations_require_a_counter_witness_for_every_scenario(
        #[case] pages: u64,
        #[case] scenario: &str,
        #[case] compact: bool,
    ) {
        assert_eq!(
            use_benchmark_observations(pages, ["raw", scenario].into_iter()),
            compact,
        );
    }

    #[test]
    fn compact_validation_excludes_a_successful_robots_request_from_page_counts() {
        let observations = serde_json::json!({
            "mode": "benchmark_counters",
            "hosts": {"polite-1.localhost": {
                "requests": 3, "case_requests": 2, "case_200_requests": 1,
                "robots_requests": 1, "statuses": {"200": 2, "500": 1}
            }}
        });
        assert_eq!(
            count_observed_200_requests("polite", Some(&observations)),
            1
        );
    }

    #[test]
    fn compact_validation_distinguishes_article_samples_from_distinct_pages() {
        let spec = build_smoke_spec(
            "handled",
            &fake_pg(),
            1_000,
            CompileAxis::Base,
            GuaranteeAxis::Default,
            Duration::from_secs(30),
        );
        let observations = serde_json::json!({
            "mode": "benchmark_counters", "total_requests": 1_003, "case_requests": 1_003,
            "hosts": {"article.localhost": {
                "requests": 1_003, "case_requests": 1_003, "case_200_requests": 1_003,
                "robots_requests": 0, "statuses": {"200": 1_003}, "article_revisits": [1,2,3]
            }}
        });

        let report = evaluate_smoke_trial_with_answers(
            "foxhound",
            "handled",
            &cap_with(Vec::new()),
            &spec,
            &dummy_exec(1_000, true, vec![]),
            &observations,
            None,
        );

        let job = &report.jobs[0];
        assert_eq!(job.observed_pages, 1_000);
        assert_eq!(job.traffic.as_ref().unwrap().case_requests, 1_003);
        // A plausible count cannot establish delivery without items and callbacks.
        assert!(!report.passed && !report.guarantees_ok);
    }

    #[test]
    fn compact_validation_counts_only_the_page_in_a_complete_browser_load() {
        use crate::witness::raw_visit::{ExpectedRawGraph, format_digest_lanes};
        let spec = build_smoke_spec(
            "browser",
            &fake_pg(),
            1_000,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        let digest = ExpectedRawGraph::page_load().expected_total_200_digest;
        let observations = serde_json::json!({
            "mode": "benchmark_counters", "case_requests": 151, "case_200_requests": 151,
            "case_200_visit_digest": digest, "case_error_requests": 0,
            "robots_requests": 0, "private_requests": 0,
            "hosts": {"page-load.test": {
                "requests": 151, "case_requests": 151, "case_non_get_requests": 0,
                "case_200_requests": 151, "case_200_visit_digest": digest,
                "case_301_requests": 0, "case_301_visit_digest": format_digest_lanes([0; 4]),
                "robots_requests": 0, "statuses": {"200": 151}
            }}
        });

        let report = evaluate_smoke_trial_with_answers(
            "collie",
            "browser",
            &cap_with(vec![DeclaredGuarantee::ExecutesJavaScript]),
            &spec,
            &dummy_exec(1, true, vec![]),
            &observations,
            None,
        );

        assert_eq!(report.jobs[0].observed_pages, 1);
        // The server count alone cannot prove delivery of the rendered DOM.
        assert!(!report.passed && !report.oracle_ok);
    }

    #[test]
    fn browser_success_requires_a_delivered_page_after_javascript_load() {
        let spec = build_smoke_spec(
            "browser",
            &fake_pg(),
            10,
            CompileAxis::Base,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        let observations = serde_json::json!({
            "requests": [obs_req("page-load.test", "/plain", 200)],
            "unrecorded_requests": 0
        });
        let report = evaluate_smoke_trial_with_answers(
            "collie",
            "browser",
            &cap_with(vec![DeclaredGuarantee::ExecutesJavaScript]),
            &spec,
            &dummy_exec(1, true, vec![]),
            &observations,
            None,
        );
        assert!(!report.guarantees_ok);
        assert!(!report.passed);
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
        let exec = dummy_http_exec(5, realistic_items(5));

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
        let exec = dummy_http_exec(7, realistic_items(7));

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
    fn smoke_does_not_replace_a_client_attempt_with_a_site_or_callback_count() {
        let pg = fake_pg();
        let mut spec = build_smoke_spec(
            "raw",
            &pg,
            2,
            CompileAxis::Peak,
            GuaranteeAxis::Matched,
            Duration::from_secs(30),
        );
        spec.concurrency = 4;
        let mut exec = dummy_exec(0, false, Vec::new());
        let payload = serde_json::json!({
            "ok": false,
            "browser_launched": false,
            "error": "partial crawl",
            "http_client": {
                "page_attempts": 2,
                "budget_rejections": 1,
                "settings": {
                    "worker_limit": 4,
                    "page_budget": 2,
                    "request_timeout_ms": 1500,
                    "retry_limit": 0,
                    "transport_retry_limit": null,
                    "client_scope": "job",
                    "policy_scope": "disabled",
                    "document_cache": "bypassed"
                }
            }
        });
        exec.output = Some(serde_json::from_value(payload.clone()).unwrap());
        let report = evaluate_smoke_trial(
            SmokeArm {
                name: "crawlee-js",
                service: false,
                allocator: "v8",
                primary_allocator: true,
                prior: None,
            },
            "raw",
            &cap_with(vec![DeclaredGuarantee::NoBrowserOnHttp]),
            &spec,
            &exec,
            &serde_json::json!({
                "requests": [obs_req("realistic.localhost", "/sites/2/1", 200)],
                "unrecorded_requests": 0
            }),
            &pg,
        );
        assert!(!report.passed);
        let job = serde_json::to_value(&report.jobs[0]).unwrap();
        assert_eq!(job["http_client"], payload["http_client"]);
        assert_eq!(job["traffic"]["total_requests"], 1);
        assert_eq!(job["adapter_reported_pages"], 0);
    }

    #[test]
    fn validation_job_preserves_failed_delivery_and_duplicate_callbacks() {
        let spec = build_smoke_spec(
            "handled",
            &fake_pg(),
            1,
            CompileAxis::Base,
            GuaranteeAxis::Default,
            Duration::from_secs(30),
        );
        let answers = sample_article_answers();
        let mut exec = dummy_exec(1, true, vec![sample_handled_item(&answers)]);
        let output = exec.output.as_mut().expect("adapter output");
        output.ok = false;
        output.handler_calls = Some(2);
        let observations = serde_json::json!({
            "requests": [obs_req("article.localhost", "/sites/1/1", 200)],
            "unrecorded_requests": 0
        });

        let report = evaluate_smoke_trial_with_answers(
            "foxhound",
            "handled",
            &cap_with(Vec::new()),
            &spec,
            &exec,
            &observations,
            Some(Ok(&answers)),
        );

        assert!(!report.passed && !report.guarantees_ok);
        let jobs = serde_json::to_value(report.jobs).unwrap();
        let job = &jobs[0];
        assert_eq!(job["respect_robots"], true);
        assert_eq!(job["render_js"], false);
        assert_eq!(job["controls"], serde_json::json!({}));
        assert_eq!(job["handler_calls"], 2);
        assert_eq!(job["adapter_reported_pages"], 1);
        assert_eq!(job["adapter_items"], 1);
        assert_eq!(job["adapter_reported_success"], false);
        assert_eq!(job["adapter_reported_browser_launch"], true);
        assert_eq!(job["observed_pages"], 1);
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

        let mut complete = dummy_http_exec(1, vec![valid_item.clone()]);
        assert!(!eval(&complete, &clean_obs).guarantees_ok);
        complete
            .output
            .as_mut()
            .expect("handled output")
            .handler_calls = Some(1);
        let ok_report = eval(&complete, &clean_obs);
        assert!(
            ok_report.passed,
            "clean handled trial must pass: {:?}",
            ok_report.violations
        );

        let count_only = eval(&dummy_exec(1, false, Vec::new()), &clean_obs);
        assert!(!count_only.passed && !count_only.guarantees_ok);
        assert!(!count_only.same_work_ok && !count_only.oracle_ok);

        let mut altered_item = valid_item.clone();
        altered_item
            .fields
            .as_mut()
            .expect("fields")
            .insert("paragraph_2".to_owned(), serde_json::json!("tampered"));
        let altered = eval(&dummy_exec(1, false, vec![altered_item]), &clean_obs);
        assert!(!altered.passed);
        assert!(!altered.same_work_ok && !altered.oracle_ok);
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
            &dummy_exec(5, true, realistic_items(5)),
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
        let run = |arm: &str, observations: &serde_json::Value| {
            evaluate_smoke_trial_with_answers(
                arm,
                "extraction",
                &browser_cap,
                &spec,
                &exec_with_browser,
                observations,
                Some(Ok(&answers)),
            )
        };
        let duplicate = serde_json::json!({"requests": [obs["requests"][0], obs["requests"][0]]});
        assert!(!run("collie", &duplicate).guarantees_ok);
        assert!(!run("foxhound", &obs).guarantees_ok);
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
