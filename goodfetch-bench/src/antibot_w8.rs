//! Level 3 anti-bot `W8` workload cell domain model, Proving ground Rung 1 (#4628)
//! and Rung 2 (#4629) challenge tier catalogs, Access dimensions, build-age grading,
//! cell aggregation, and ADR 0150 wording compliance verification (ADR 0025,
//! ADR 0035, ADR 0064, ADR 0150; Spec #4667, ticket #4675).
//!
//! Size: one concern — the W8 workload cell's typed Access dimensions, Rung 1/2
//! task & vendor catalogs, factual trial/cell verification summaries, and
//! fail-closed ADR 0150 wording scanner.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::competitor::GuaranteeAxis;

/// Canonical scenario name for the Level 3 anti-bot `W8` workload cell.
pub const W8_SCENARIO_NAME: &str = "w8-antibot";

/// Short alias accepted for the Level 3 anti-bot `W8` workload cell.
pub const W8_SCENARIO_ALIAS: &str = "w8";

/// Host suffix served by the Proving ground Rung 1 `access` family (`<n>.access.test`).
pub const W8_RUNG1_HOST_SUFFIX: &str = ".access.test";

/// Secure-context local host served by the Proving ground Rung 1 `access` family.
pub const W8_RUNG1_LOCAL_HOST: &str = "access.localhost";

/// Host served by the Proving ground Rung 2 `challenges` family.
pub const W8_RUNG2_HOST: &str = "challenges.test";

/// Reference date at which browser build age is graded (aligned with
/// `proving-ground/src/access/versions.rs`).
pub const W8_BUILD_AGE_AS_OF: &str = "2026-12-08";

/// Chrome Stable major release dates (aligned with `proving-ground/src/access/versions.rs`).
const CHROME_STABLE: [(u32, &str); 35] = [
    (136, "2025-04-29"),
    (137, "2025-05-27"),
    (138, "2025-06-24"),
    (139, "2025-08-05"),
    (140, "2025-09-02"),
    (141, "2025-09-30"),
    (142, "2025-10-28"),
    (143, "2025-12-02"),
    (144, "2026-01-13"),
    (145, "2026-02-10"),
    (146, "2026-03-10"),
    (147, "2026-04-07"),
    (148, "2026-05-05"),
    (149, "2026-06-02"),
    (150, "2026-06-30"),
    (151, "2026-07-28"),
    (152, "2026-08-25"),
    (153, "2026-09-08"),
    (154, "2026-09-22"),
    (155, "2026-10-06"),
    (156, "2026-10-20"),
    (157, "2026-11-03"),
    (158, "2026-11-17"),
    (159, "2026-12-08"),
    (160, "2027-01-05"),
    (161, "2027-01-19"),
    (162, "2027-02-02"),
    (163, "2027-02-16"),
    (164, "2027-03-02"),
    (165, "2027-03-16"),
    (166, "2027-03-30"),
    (167, "2027-04-13"),
    (168, "2027-04-27"),
    (169, "2027-05-11"),
    (170, "2027-05-25"),
];

/// Firefox Stable major release dates (aligned with `proving-ground/src/access/versions.rs`).
const FIREFOX_STABLE: [(u32, &str); 35] = [
    (138, "2025-04-29"),
    (139, "2025-05-27"),
    (140, "2025-06-24"),
    (141, "2025-07-22"),
    (142, "2025-08-19"),
    (143, "2025-09-16"),
    (144, "2025-10-14"),
    (145, "2025-11-11"),
    (146, "2025-12-09"),
    (147, "2026-01-13"),
    (148, "2026-02-24"),
    (149, "2026-03-24"),
    (150, "2026-04-21"),
    (151, "2026-05-19"),
    (152, "2026-06-16"),
    (153, "2026-07-21"),
    (154, "2026-08-18"),
    (155, "2026-09-01"),
    (156, "2026-09-15"),
    (157, "2026-09-29"),
    (158, "2026-10-13"),
    (159, "2026-10-27"),
    (160, "2026-11-10"),
    (161, "2026-11-24"),
    (162, "2026-12-08"),
    (163, "2027-01-12"),
    (164, "2027-01-26"),
    (165, "2027-02-09"),
    (166, "2027-02-23"),
    (167, "2027-03-09"),
    (168, "2027-03-23"),
    (169, "2027-04-06"),
    (170, "2027-04-20"),
    (171, "2027-05-04"),
    (172, "2027-05-18"),
];

/// Returns `true` when `scenario` names the Level 3 `W8` anti-bot / access cell.
#[must_use]
pub fn is_w8_scenario(scenario: &str) -> bool {
    let lower = scenario.trim().to_ascii_lowercase();
    lower == W8_SCENARIO_ALIAS
        || lower == W8_SCENARIO_NAME
        || lower.starts_with("w8-")
        || lower.starts_with("w8_")
        || lower == "access"
        || lower == "antibot"
        || lower == "anti-bot"
}

/// How a Session's browser presents its Identity profile (mirrors `proving-ground` ADR 0035).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FingerprintMethod {
    /// No fingerprint intervention (stock browser defaults).
    None,
    /// JavaScript property/prototype injection.
    JsInjection,
    /// Basic launch-flag / user-agent / client-hint configuration.
    Basic,
    /// Native engine-level fingerprint consistency (e.g. Goodfetch Chromium / Patchright / Camoufox).
    Engine,
}

impl FingerprintMethod {
    /// Stable kebab-case wire label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::JsInjection => "js-injection",
            Self::Basic => "basic",
            Self::Engine => "engine",
        }
    }
}

impl fmt::Display for FingerprintMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Browser engine executing the W8 workload trial (mirrors `proving-ground` `BrowserEngine`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserEngine {
    Chromium,
    Firefox,
    Webkit,
}

impl BrowserEngine {
    /// Stable `snake_case` wire label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Chromium => "chromium",
            Self::Firefox => "firefox",
            Self::Webkit => "webkit",
        }
    }
}

impl fmt::Display for BrowserEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// How a Session presents itself to sites (mirrors `proving-ground` `AccessMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    Standard,
    Identified,
    Stealth,
}

impl AccessMode {
    /// Stable `snake_case` wire label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Identified => "identified",
            Self::Stealth => "stealth",
        }
    }
}

impl fmt::Display for AccessMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Stock Chrome control classification paired against W8 arms (ADR 0035).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessControlKind {
    StockHeadless,
    StockHeadful,
}

impl AccessControlKind {
    /// Stable `snake_case` wire label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::StockHeadless => "stock_headless",
            Self::StockHeadful => "stock_headful",
        }
    }
}

/// Browser build age grade relative to the engine's Stable release schedule (ADR 0035).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildAgeLevel {
    /// Stable's major or newer.
    Current,
    /// 1 major behind Stable.
    Info,
    /// 2 or 3 majors behind Stable.
    Notice,
    /// 4 or more majors behind Stable.
    Warning,
}

impl BuildAgeLevel {
    /// Stable `snake_case` wire label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Info => "info",
            Self::Notice => "notice",
            Self::Warning => "warning",
        }
    }
}

/// Graded browser build age recorded on every W8 trial (mirrors `proving-ground` `BuildAge`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BuildAgeRecord {
    /// Reference grading date (`YYYY-MM-DD`, aligned with Proving ground `versions::AS_OF`).
    pub as_of: String,
    /// Browser major version reported by the arm.
    pub browser_major: u32,
    /// Engine Stable major on `as_of` (`None` for WebKit, which ADR 0035 leaves ungraded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stable_major: Option<u32>,
    /// How many majors behind Stable (`None` when ungraded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub versions_behind: Option<u32>,
    /// Build age grade (`current`, `info`, `notice`, `warning`; `None` when ungraded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<BuildAgeLevel>,
}

/// Computes deterministic build-age grading for `(engine, browser_major)` on `as_of`.
#[must_use]
pub fn grade_build_age_on(
    engine: BrowserEngine,
    as_of: &str,
    browser_major: u32,
) -> BuildAgeRecord {
    let table: &[(u32, &str)] = match engine {
        BrowserEngine::Chromium => &CHROME_STABLE,
        BrowserEngine::Firefox => &FIREFOX_STABLE,
        BrowserEngine::Webkit => {
            return BuildAgeRecord {
                as_of: as_of.to_owned(),
                browser_major,
                stable_major: None,
                versions_behind: None,
                level: None,
            };
        }
    };
    let stable_major = table
        .iter()
        .filter(|(_, date)| *date <= as_of)
        .map(|(major, _)| *major)
        .max()
        .unwrap_or(159);
    let versions_behind = stable_major.saturating_sub(browser_major);
    let level = match versions_behind {
        0 => BuildAgeLevel::Current,
        1 => BuildAgeLevel::Info,
        2 | 3 => BuildAgeLevel::Notice,
        _ => BuildAgeLevel::Warning,
    };
    BuildAgeRecord {
        as_of: as_of.to_owned(),
        browser_major,
        stable_major: Some(stable_major),
        versions_behind: Some(versions_behind),
        level: Some(level),
    }
}

/// Computes deterministic build-age grading on [`W8_BUILD_AGE_AS_OF`].
#[must_use]
pub fn grade_build_age(engine: BrowserEngine, browser_major: u32) -> BuildAgeRecord {
    grade_build_age_on(engine, W8_BUILD_AGE_AS_OF, browser_major)
}

/// Extracts `(BrowserEngine, major)` from a browser User-Agent or `--version` string.
#[must_use]
pub fn claimed_browser_from_version_string(raw: &str) -> Option<(BrowserEngine, u32)> {
    for marker in [
        "Chrome/",
        "Chromium ",
        "Google Chrome for Testing ",
        "Google Chrome ",
    ] {
        if let Some((_, rest)) = raw.split_once(marker)
            && let Some(major) = parse_leading_u32(rest)
        {
            return Some((BrowserEngine::Chromium, major));
        }
    }
    for marker in ["Firefox/", "Firefox "] {
        if let Some((_, rest)) = raw.split_once(marker)
            && let Some(major) = parse_leading_u32(rest)
        {
            return Some((BrowserEngine::Firefox, major));
        }
    }
    None
}

fn parse_leading_u32(text: &str) -> Option<u32> {
    let digits = text
        .trim_start()
        .split(|c: char| !c.is_ascii_digit())
        .next()?;
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

/// Full Access dimensions recorded on every W8 trial in raw `trials.ndjson` (ADR 0035, #4675).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct W8AccessDimensions {
    /// Fingerprint method (`none`, `js-injection`, `basic`, `engine`).
    pub fingerprint_method: FingerprintMethod,
    /// Browser engine (`chromium`, `firefox`, `webkit`).
    pub engine: BrowserEngine,
    /// Access mode (`standard`, `identified`, `stealth`).
    pub access_mode: AccessMode,
    /// Browser major version exercised in the trial.
    pub browser_major: u32,
    /// Deterministic build-age grading relative to engine Stable schedule.
    pub build_age: BuildAgeRecord,
    /// Stock Chrome control classification when this arm is a control baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<AccessControlKind>,
}

impl W8AccessDimensions {
    /// Constructs [`W8AccessDimensions`] with deterministic build-age grading.
    #[must_use]
    pub fn new(
        fingerprint_method: FingerprintMethod,
        engine: BrowserEngine,
        access_mode: AccessMode,
        browser_major: u32,
        control: Option<AccessControlKind>,
    ) -> Self {
        Self {
            fingerprint_method,
            engine,
            access_mode,
            browser_major,
            build_age: grade_build_age(engine, browser_major),
            control,
        }
    }

    /// Serializes the Proving ground `POST /oracle` `access` JSON payload.
    #[must_use]
    pub fn to_oracle_access_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert(
            "fingerprint_method".to_owned(),
            json!(self.fingerprint_method.label()),
        );
        map.insert("engine".to_owned(), json!(self.engine.label()));
        map.insert("access_mode".to_owned(), json!(self.access_mode.label()));
        map.insert("browser_major".to_owned(), json!(self.browser_major));
        if let Some(control) = self.control {
            map.insert("control".to_owned(), json!(control.label()));
        }
        Value::Object(map)
    }
}

/// Proving ground challenge tier rung exercised by a W8 task (#4628, #4629).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChallengeRung {
    /// Rung 1: fully hermetic local Proving ground detectors and probes (`*.access.test`, #4628).
    Rung1Local,
    /// Rung 2: online self-hosted & commercial vendor challenge tiers (`challenges.test`, #4629).
    Rung2Online,
}

impl ChallengeRung {
    /// Stable `snake_case` wire label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Rung1Local => "rung1_local",
            Self::Rung2Online => "rung2_online",
        }
    }
}

/// Static descriptor of one planned Proving ground W8 task (Rung 1 or Rung 2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct W8TaskPlan {
    /// Proving ground task ID (`access/2`, `access/6`, `challenges/1`, etc.).
    pub task_id: String,
    /// Challenge tier rung (`rung1_local` or `rung2_online`).
    pub rung: ChallengeRung,
    /// Proving ground hostname serving the task (e.g. `2.access.test`, `challenges.test`).
    pub host: String,
    /// Relative HTTP path on `host` (e.g. `/probe`, `/detectors/botd`, `/turnstile`).
    pub path: String,
    /// Optional Rung 2 vendor slug (e.g. `turnstile`, `altcha`, `anubis`, `botid`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    /// Optional Rung 1 detector or probe slug (e.g. `probe`, `cdp-probe`, `fpscanner`, `botd`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detector: Option<String>,
    /// Whether this task requires browser JavaScript execution.
    pub requires_browser: bool,
    /// True for QA-only (`hcaptcha`) or internal telemetry-only (`castle`) tasks
    /// excluded from automated published pass rates per Proving ground policy.
    #[serde(default)]
    pub qa_or_telemetry_only: bool,
}

/// Returns the core local Rung 1 browser probe tasks always present on every
/// local Proving ground build (`access/2`, `access/3`, `access/4`).
#[must_use]
pub fn rung1_core_browser_tasks() -> Vec<W8TaskPlan> {
    vec![
        W8TaskPlan {
            task_id: "access/2".to_owned(),
            rung: ChallengeRung::Rung1Local,
            host: "2.access.test".to_owned(),
            path: "/probe".to_owned(),
            vendor: None,
            detector: Some("probe".to_owned()),
            requires_browser: true,
            qa_or_telemetry_only: false,
        },
        W8TaskPlan {
            task_id: "access/3".to_owned(),
            rung: ChallengeRung::Rung1Local,
            host: "3.access.test".to_owned(),
            path: "/cdp-probe".to_owned(),
            vendor: None,
            detector: Some("cdp-probe".to_owned()),
            requires_browser: true,
            qa_or_telemetry_only: false,
        },
        W8TaskPlan {
            task_id: "access/4".to_owned(),
            rung: ChallengeRung::Rung1Local,
            host: "4.access.test".to_owned(),
            path: "/version".to_owned(),
            vendor: None,
            detector: Some("version".to_owned()),
            requires_browser: true,
            qa_or_telemetry_only: false,
        },
    ]
}

/// Returns the five vendored MIT client-side detector tasks delivered by Spec `#4628`
/// (`access/6`..`access/10`: `fpscanner`, `BotD`, `CreepJS`, `FingerprintJS`, `ThumbmarkJS`).
#[must_use]
pub fn rung1_mit_detector_tasks() -> Vec<W8TaskPlan> {
    [
        (6_u32, "fpscanner", "/detectors/fpscanner"),
        (7_u32, "botd", "/detectors/botd"),
        (8_u32, "creepjs", "/detectors/creepjs"),
        (9_u32, "fingerprintjs", "/detectors/fingerprintjs"),
        (10_u32, "thumbmarkjs", "/detectors/thumbmarkjs"),
    ]
    .into_iter()
    .map(|(ordinal, slug, path)| W8TaskPlan {
        task_id: format!("access/{ordinal}"),
        rung: ChallengeRung::Rung1Local,
        host: format!("{ordinal}.access.test"),
        path: path.to_owned(),
        vendor: None,
        detector: Some(slug.to_owned()),
        requires_browser: true,
        qa_or_telemetry_only: false,
    })
    .collect()
}

/// Returns the complete Rung 1 local task catalog (`access/1`..`access/10`, Spec `#4628`).
#[must_use]
pub fn rung1_full_catalog() -> Vec<W8TaskPlan> {
    let mut tasks = vec![W8TaskPlan {
        task_id: "access/1".to_owned(),
        rung: ChallengeRung::Rung1Local,
        host: "1.access.test".to_owned(),
        path: "/consistency/1".to_owned(),
        vendor: None,
        detector: Some("consistency".to_owned()),
        requires_browser: true,
        qa_or_telemetry_only: false,
    }];
    tasks.extend(rung1_core_browser_tasks());
    tasks.push(W8TaskPlan {
        task_id: "access/5".to_owned(),
        rung: ChallengeRung::Rung1Local,
        host: "5.access.test".to_owned(),
        path: "/corpus".to_owned(),
        vendor: None,
        detector: Some("block-corpus".to_owned()),
        requires_browser: false,
        qa_or_telemetry_only: false,
    });
    tasks.extend(rung1_mit_detector_tasks());
    tasks
}

/// Returns the append-only Rung 2 online challenge vendor catalog (`challenges/1`..`challenges/27`,
/// Specs `#4628` and `#4629`).
#[must_use]
pub fn rung2_vendor_catalog() -> Vec<W8TaskPlan> {
    const VENDORS: [(&str, bool); 27] = [
        ("turnstile", false),
        ("recaptcha", false),
        ("hcaptcha", true), // QA-only per Proving ground policy
        ("cap", false),
        ("altcha", false),
        ("anubis", false),
        ("cloudflare_bot_score", false),
        ("aws_waf", false),
        ("botid", false),
        ("onetrust", false),
        ("cookiebot", false),
        ("cookieyes", false),
        ("klaro", false),
        ("castle", true), // internal telemetry-only per Proving ground policy
        ("ai_labyrinth", false),
        ("friendly_captcha", false),
        ("altcha_his", false),
        ("anubis_metarefresh", false),
        ("anubis_preact", false),
        ("goaway", false),
        ("coraza", false),
        ("cerberus", false),
        ("caddy_defender", false),
        ("iocaine", false),
        ("hellpot", false),
        ("crowdsec", false),
        ("bunkerweb", false),
    ];
    VENDORS
        .into_iter()
        .enumerate()
        .map(|(idx, (vendor, qa_or_telemetry_only))| W8TaskPlan {
            task_id: format!("challenges/{}", idx + 1),
            rung: ChallengeRung::Rung2Online,
            host: W8_RUNG2_HOST.to_owned(),
            path: format!("/{vendor}"),
            vendor: Some(vendor.to_owned()),
            detector: None,
            requires_browser: true,
            qa_or_telemetry_only,
        })
        .collect()
}

/// Resolves the W8 task plan from the active Proving ground `/tasks` list when
/// available, always preserving the deterministic core Rung 1 browser probes and
/// appending `#4628` MIT detectors (`access/6`..`access/10`) and any configured
/// non-QA Rung 2 vendors (`challenges/*`) advertised by the server.
#[must_use]
pub fn resolve_w8_tasks_from_advertised_ids(
    advertised_task_ids: &BTreeSet<String>,
    include_rung2: bool,
) -> Vec<W8TaskPlan> {
    let mut plan = rung1_core_browser_tasks();
    for detector_task in rung1_mit_detector_tasks() {
        if advertised_task_ids.contains(&detector_task.task_id) {
            plan.push(detector_task);
        }
    }
    if include_rung2 {
        for vendor_task in rung2_vendor_catalog() {
            if !vendor_task.qa_or_telemetry_only
                && advertised_task_ids.contains(&vendor_task.task_id)
            {
                plan.push(vendor_task);
            }
        }
    }
    plan
}

/// Factual verification outcome for one W8 Proving ground task.
///
/// Strictly follows ADR 0025 and ADR 0064: an unreachable or quota-exhausted
/// Rung 2 vendor is recorded as [`Self::Inconclusive`], never [`Self::Verified`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum W8VerificationOutcome {
    /// Proving ground oracle independently confirmed `verified` (and vendor verdict `passed` on Rung 2).
    Verified,
    /// Proving ground oracle refuted the attempt (probe/detector finding, failed vendor verdict, or false success).
    Refuted,
    /// Rung 2 vendor was unreachable, out of quota, misconfigured, or returned an inconclusive verdict (never a pass).
    Inconclusive,
    /// Task or vendor was unavailable / unsupported on this arm or run configuration.
    Unavailable,
}

impl W8VerificationOutcome {
    /// Stable `snake_case` wire label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Refuted => "refuted",
            Self::Inconclusive => "inconclusive",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Returns `true` when a Proving ground Rung 2 vendor verdict reason indicates an
/// unreachable, quota-exhausted, or vendor-side error that MUST be classified as
/// [`W8VerificationOutcome::Inconclusive`] rather than passing (ADR 0064, #4675).
#[must_use]
pub fn is_inconclusive_vendor_reason(reason: &str) -> bool {
    let lower = reason.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "unreachable"
            | "out_of_quota"
            | "quota_exhausted"
            | "rate_limited"
            | "malformed_answer"
            | "not_from_edge"
            | "no_edge_verdict"
            | "malformed_edge_verdict"
            | "not_through_anubis"
            | "missing-input-secret"
            | "invalid-input-secret"
            | "sitekey-secret-mismatch"
            | "invalid-keys"
            | "bad-request"
            | "internal-error"
            | "timeout"
            | "vendor_error"
    ) || lower.contains("quota")
        || lower.contains("unreachable")
        || lower.contains("rate_limit")
        || lower.contains("limit_exceeded")
        || lower.starts_with("http_5")
}

/// Factual verification outcome for one Rung 1 or Rung 2 W8 task recorded in `trials.ndjson`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct W8TaskOutcome {
    /// Proving ground task ID (`access/2`, `access/6`, `challenges/1`, etc.).
    pub task_id: String,
    /// Challenge tier rung (`rung1_local` or `rung2_online`).
    pub rung: ChallengeRung,
    /// Optional Rung 2 vendor slug (`turnstile`, `altcha`, `anubis`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    /// Optional Rung 1 detector/probe slug (`probe`, `cdp-probe`, `fpscanner`, `botd`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detector: Option<String>,
    /// Normalized factual verification outcome (`verified`, `refuted`, `inconclusive`, `unavailable`).
    pub outcome: W8VerificationOutcome,
    /// Raw Proving ground oracle outcome string (`verified`, `failed`, `false_success`, `incomplete`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oracle_outcome: Option<String>,
    /// Raw Rung 2 vendor verdict outcome string (`passed`, `failed`, `inconclusive`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_verdict_outcome: Option<String>,
    /// Factual machine-readable reason when not verified (for example `unreachable`, `out_of_quota`, `headless_user_agent`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Factual check names recorded in Proving ground `findings`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<String>,
}

/// Explicit disclosure note for a Rung 2 vendor marked inconclusive (unreachable / quota-exhausted).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct W8InconclusiveVendorNote {
    /// Vendor identifier (for example `turnstile`, `recaptcha`, `friendly_captcha`).
    pub vendor: String,
    /// Proving ground task identifier (for example `challenges/1`).
    pub task_id: String,
    /// Factual inconclusive reason (`unreachable`, `out_of_quota`, etc.).
    pub reason: String,
}

/// Complete W8 trial evidence stored on [`crate::trial_schema::Layer3TrialRecord`]
/// in raw `trials.ndjson` (AC 3, #4675).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntibotW8TrialEvidence {
    /// Active Access dimensions (Fingerprint method, engine, Access mode, browser major, build age, control).
    pub dimensions: W8AccessDimensions,
    /// Proving ground challenge rungs exercised by this trial.
    pub rungs: Vec<ChallengeRung>,
    /// Total planned W8 tasks in this trial.
    pub tasks_planned: u64,
    /// Independently verified W8 tasks.
    pub tasks_verified: u64,
    /// Refuted W8 tasks (eligible misses — detector findings, failed vendor verdicts, or false successes).
    pub tasks_refuted: u64,
    /// Inconclusive W8 tasks (unreachable / quota-exhausted Rung 2 vendors; never counted as verified).
    pub tasks_inconclusive: u64,
    /// Unavailable / unsupported W8 tasks (published separately from eligible misses).
    pub tasks_unavailable: u64,
    /// Rung 1 local verified task count.
    pub rung1_verified: u64,
    /// Rung 1 local total task count.
    pub rung1_total: u64,
    /// Rung 2 online verified task count.
    pub rung2_verified: u64,
    /// Rung 2 online refuted task count.
    pub rung2_refuted: u64,
    /// Rung 2 online inconclusive task count (unreachable / quota-exhausted; never a pass).
    pub rung2_inconclusive: u64,
    /// Rung 2 online unavailable task count.
    pub rung2_unavailable: u64,
    /// Per-task factual Proving ground verification outcomes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_outcomes: Vec<W8TaskOutcome>,
}

impl AntibotW8TrialEvidence {
    /// Builds [`AntibotW8TrialEvidence`] canonically from `dimensions` and per-task factual outcomes.
    #[must_use]
    pub fn from_task_outcomes(
        dimensions: W8AccessDimensions,
        mut task_outcomes: Vec<W8TaskOutcome>,
    ) -> Self {
        task_outcomes.sort_by(|a, b| a.task_id.cmp(&b.task_id));
        let mut rungs_set = BTreeSet::new();
        let mut tasks_verified = 0_u64;
        let mut tasks_refuted = 0_u64;
        let mut tasks_inconclusive = 0_u64;
        let mut tasks_unavailable = 0_u64;
        let mut rung1_verified = 0_u64;
        let mut rung1_total = 0_u64;
        let mut rung2_verified = 0_u64;
        let mut rung2_refuted = 0_u64;
        let mut rung2_inconclusive = 0_u64;
        let mut rung2_unavailable = 0_u64;

        for item in &task_outcomes {
            rungs_set.insert(item.rung);
            match item.outcome {
                W8VerificationOutcome::Verified => tasks_verified += 1,
                W8VerificationOutcome::Refuted => tasks_refuted += 1,
                W8VerificationOutcome::Inconclusive => tasks_inconclusive += 1,
                W8VerificationOutcome::Unavailable => tasks_unavailable += 1,
            }
            match item.rung {
                ChallengeRung::Rung1Local => {
                    rung1_total += 1;
                    if item.outcome == W8VerificationOutcome::Verified {
                        rung1_verified += 1;
                    }
                }
                ChallengeRung::Rung2Online => match item.outcome {
                    W8VerificationOutcome::Verified => rung2_verified += 1,
                    W8VerificationOutcome::Refuted => rung2_refuted += 1,
                    W8VerificationOutcome::Inconclusive => rung2_inconclusive += 1,
                    W8VerificationOutcome::Unavailable => rung2_unavailable += 1,
                },
            }
        }

        let tasks_planned = task_outcomes.len() as u64;
        Self {
            dimensions,
            rungs: rungs_set.into_iter().collect(),
            tasks_planned,
            tasks_verified,
            tasks_refuted,
            tasks_inconclusive,
            tasks_unavailable,
            rung1_verified,
            rung1_total,
            rung2_verified,
            rung2_refuted,
            rung2_inconclusive,
            rung2_unavailable,
            task_outcomes,
        }
    }

    /// Returns `true` when this trial exercised Rung 2 online vendors and every
    /// attempted Rung 2 vendor was inconclusive (unreachable or out of quota)
    /// with zero verified Rung 1 or Rung 2 outcomes.
    #[must_use]
    pub const fn is_inconclusive_only(&self) -> bool {
        self.tasks_inconclusive > 0 && self.tasks_verified == 0 && self.tasks_refuted == 0
    }

    /// Returns every Rung 2 vendor recorded as inconclusive in this trial.
    #[must_use]
    pub fn inconclusive_rung2_vendors(&self) -> Vec<W8InconclusiveVendorNote> {
        let mut notes: Vec<W8InconclusiveVendorNote> = self
            .task_outcomes
            .iter()
            .filter(|t| {
                t.rung == ChallengeRung::Rung2Online
                    && t.outcome == W8VerificationOutcome::Inconclusive
            })
            .map(|t| W8InconclusiveVendorNote {
                vendor: t.vendor.clone().unwrap_or_else(|| t.task_id.clone()),
                task_id: t.task_id.clone(),
                reason: t
                    .reason
                    .clone()
                    .unwrap_or_else(|| "inconclusive".to_owned()),
            })
            .collect();
        notes.sort();
        notes.dedup();
        notes
    }

    /// Factual verification rate across non-unavailable tasks (`verified / (verified + refuted + inconclusive)`).
    ///
    /// Returns `None` when zero tasks were planned or when every attempted task was
    /// inconclusive/unavailable so unreachable or quota-exhausted Rung 2 vendors
    /// can never appear as passing.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "task counts per trial fit comfortably in f64"
    )]
    pub fn factual_verification_rate(&self) -> Option<f64> {
        let attempted = self.tasks_verified + self.tasks_refuted + self.tasks_inconclusive;
        if attempted == 0 || self.is_inconclusive_only() {
            return None;
        }
        Some((self.tasks_verified as f64 / attempted as f64).clamp(0.0, 1.0))
    }
}

/// Aggregated W8 summary carried on [`crate::views::CellThreePlusOneViews`] and
/// consumed by Level 4 6D Pareto and the Benchmark Nutrition Label (#4675).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct W8CellSummary {
    /// Representative Access dimensions for this cell (Fingerprint method, engine, Access mode, build age).
    pub dimensions: W8AccessDimensions,
    /// Distinct challenge rungs observed across active trials in this cell.
    pub rungs: Vec<ChallengeRung>,
    /// Cumulative verified W8 task outcomes across active trials.
    pub tasks_verified: u64,
    /// Cumulative refuted W8 task outcomes (eligible misses) across active trials.
    pub tasks_refuted: u64,
    /// Cumulative inconclusive W8 task outcomes (unreachable / quota-exhausted Rung 2 vendors).
    pub tasks_inconclusive: u64,
    /// Cumulative unavailable W8 task outcomes (published separately from eligible misses).
    pub tasks_unavailable: u64,
    /// Cumulative Rung 1 local verified / total task counts.
    pub rung1_verified: u64,
    pub rung1_total: u64,
    /// Cumulative Rung 2 online verified / refuted / inconclusive / unavailable counts.
    pub rung2_verified: u64,
    pub rung2_refuted: u64,
    pub rung2_inconclusive: u64,
    pub rung2_unavailable: u64,
    /// Factual verification rate (`None` when inconclusive-only or zero attempted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub factual_verification_rate: Option<f64>,
    /// `true` when every attempted W8 task was inconclusive (never treated as passing).
    pub inconclusive_only: bool,
    /// Distinct Rung 2 vendors recorded as inconclusive (unreachable / quota-exhausted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inconclusive_vendors: Vec<W8InconclusiveVendorNote>,
}

impl W8CellSummary {
    /// Aggregates active trial [`AntibotW8TrialEvidence`] records into one deterministic [`W8CellSummary`].
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "aggregated task counts fit cleanly in f64"
    )]
    pub fn aggregate(evidence: &[&AntibotW8TrialEvidence]) -> Option<Self> {
        let first = *evidence.first()?;
        let mut rungs = BTreeSet::new();
        let mut tasks_verified = 0_u64;
        let mut tasks_refuted = 0_u64;
        let mut tasks_inconclusive = 0_u64;
        let mut tasks_unavailable = 0_u64;
        let mut rung1_verified = 0_u64;
        let mut rung1_total = 0_u64;
        let mut rung2_verified = 0_u64;
        let mut rung2_refuted = 0_u64;
        let mut rung2_inconclusive = 0_u64;
        let mut rung2_unavailable = 0_u64;
        let mut inconclusive_set = BTreeSet::new();

        for ev in evidence {
            for &r in &ev.rungs {
                rungs.insert(r);
            }
            tasks_verified = tasks_verified.saturating_add(ev.tasks_verified);
            tasks_refuted = tasks_refuted.saturating_add(ev.tasks_refuted);
            tasks_inconclusive = tasks_inconclusive.saturating_add(ev.tasks_inconclusive);
            tasks_unavailable = tasks_unavailable.saturating_add(ev.tasks_unavailable);
            rung1_verified = rung1_verified.saturating_add(ev.rung1_verified);
            rung1_total = rung1_total.saturating_add(ev.rung1_total);
            rung2_verified = rung2_verified.saturating_add(ev.rung2_verified);
            rung2_refuted = rung2_refuted.saturating_add(ev.rung2_refuted);
            rung2_inconclusive = rung2_inconclusive.saturating_add(ev.rung2_inconclusive);
            rung2_unavailable = rung2_unavailable.saturating_add(ev.rung2_unavailable);
            for note in ev.inconclusive_rung2_vendors() {
                inconclusive_set.insert(note);
            }
        }

        let inconclusive_only = tasks_inconclusive > 0 && tasks_verified == 0 && tasks_refuted == 0;
        let attempted = tasks_verified + tasks_refuted + tasks_inconclusive;
        let factual_verification_rate = if attempted == 0 || inconclusive_only {
            None
        } else {
            Some((tasks_verified as f64 / attempted as f64).clamp(0.0, 1.0))
        };

        Some(Self {
            dimensions: first.dimensions.clone(),
            rungs: rungs.into_iter().collect(),
            tasks_verified,
            tasks_refuted,
            tasks_inconclusive,
            tasks_unavailable,
            rung1_verified,
            rung1_total,
            rung2_verified,
            rung2_refuted,
            rung2_inconclusive,
            rung2_unavailable,
            factual_verification_rate,
            inconclusive_only,
            inconclusive_vendors: inconclusive_set.into_iter().collect(),
        })
    }
}

/// Resolves canonical [`W8AccessDimensions`] for an arm on `(guarantee_axis, browser_major)`
/// so Goodfetch Access modes / Fingerprint methods, late-2026 comparators (`patchright`,
/// `camoufox`), stock headless/headful Chrome controls, and containerized subjects
/// record exact, auditable dimensions on every W8 trial.
#[must_use]
pub fn default_dimensions_for_arm(
    arm: &str,
    guarantee_axis: GuaranteeAxis,
    browser_major: Option<u32>,
) -> W8AccessDimensions {
    let lower = arm.trim().to_ascii_lowercase();
    let default_chrome_major = browser_major.unwrap_or(159);
    let default_firefox_major = browser_major.unwrap_or(162);

    match lower.as_str() {
        "collie-stealth-engine" | "foxhound-stealth-engine" | "patchright" => {
            W8AccessDimensions::new(
                FingerprintMethod::Engine,
                BrowserEngine::Chromium,
                AccessMode::Stealth,
                default_chrome_major,
                None,
            )
        }
        "collie-stealth-basic" | "foxhound-stealth-basic" => W8AccessDimensions::new(
            FingerprintMethod::Basic,
            BrowserEngine::Chromium,
            AccessMode::Stealth,
            default_chrome_major,
            None,
        ),
        "collie-stealth-js" | "foxhound-stealth-js" => W8AccessDimensions::new(
            FingerprintMethod::JsInjection,
            BrowserEngine::Chromium,
            AccessMode::Stealth,
            default_chrome_major,
            None,
        ),
        "collie-identified" | "foxhound-identified" => W8AccessDimensions::new(
            FingerprintMethod::None,
            BrowserEngine::Chromium,
            AccessMode::Identified,
            default_chrome_major,
            None,
        ),
        "collie" | "foxhound" => {
            let (method, mode) = match guarantee_axis {
                GuaranteeAxis::Default => (FingerprintMethod::Engine, AccessMode::Stealth),
                GuaranteeAxis::Matched => (FingerprintMethod::None, AccessMode::Standard),
            };
            W8AccessDimensions::new(
                method,
                BrowserEngine::Chromium,
                mode,
                default_chrome_major,
                None,
            )
        }
        "camoufox" => W8AccessDimensions::new(
            FingerprintMethod::Engine,
            BrowserEngine::Firefox,
            AccessMode::Stealth,
            default_firefox_major,
            None,
        ),
        "stock-headful-chrome" => W8AccessDimensions::new(
            FingerprintMethod::None,
            BrowserEngine::Chromium,
            AccessMode::Standard,
            default_chrome_major,
            Some(AccessControlKind::StockHeadful),
        ),
        "stock-headless-chrome"
        | "playwright"
        | "puppeteer"
        | "playwright-mcp"
        | "playwright-cli"
        | "chrome-devtools-mcp"
        | "browser-use"
        | "agent-browser" => W8AccessDimensions::new(
            FingerprintMethod::None,
            BrowserEngine::Chromium,
            AccessMode::Standard,
            default_chrome_major,
            Some(AccessControlKind::StockHeadless),
        ),
        _ => W8AccessDimensions::new(
            FingerprintMethod::None,
            BrowserEngine::Chromium,
            AccessMode::Standard,
            default_chrome_major,
            None,
        ),
    }
}

/// Returns `true` when `arm` is a first-party Goodfetch W8 arm variant
/// (`collie-stealth-engine`, `collie-stealth-basic`, `collie-stealth-js`,
/// `collie-identified`, or `foxhound-*` equivalents).
#[must_use]
pub fn is_first_party_w8_arm(arm: &str) -> bool {
    matches!(
        arm.trim().to_ascii_lowercase().as_str(),
        "collie-stealth-engine"
            | "collie-stealth-basic"
            | "collie-stealth-js"
            | "collie-identified"
            | "foxhound-stealth-engine"
            | "foxhound-stealth-basic"
            | "foxhound-stealth-js"
            | "foxhound-identified"
    )
}

/// Extracts [`W8AccessDimensions`] from an `AdapterTrialSpec::extra` map when
/// explicitly specified, falling back to [`default_dimensions_for_arm`].
#[must_use]
pub fn resolve_dimensions_from_extra(
    arm: &str,
    guarantee_axis: GuaranteeAxis,
    extra: &BTreeMap<String, Value>,
) -> W8AccessDimensions {
    if let Some(raw) = extra.get("w8_access_dimensions")
        && let Ok(parsed) = serde_json::from_value::<W8AccessDimensions>(raw.clone())
    {
        return parsed;
    }
    let expected_major = extra
        .get("expected_chrome_version")
        .and_then(Value::as_str)
        .and_then(claimed_browser_from_version_string)
        .map(|(_, major)| major);
    default_dimensions_for_arm(arm, guarantee_axis, expected_major)
}

/// One ADR 0150 wording compliance violation discovered in W8 trial data or report prose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Adr0150Violation {
    /// ADR 0150 family identifier (`forbidden_term`, `block_avoidance`, `defense_defeat`, `vendor_target`).
    pub family: String,
    /// Matched forbidden phrase.
    pub matched: String,
    /// Location or field name where the violation appeared.
    pub location: String,
}

const SINGLE_PREFIX_FORBIDDEN: [&str; 2] = ["bypass", "unblock"];
const SINGLE_EXACT_FORBIDDEN: [&str; 2] = ["undetectable", "undetected"];
const MULTI_PHRASE_FORBIDDEN: [(&[&str], bool); 2] = [
    (&["solve", "any", "captcha"], false),
    (&["captcha", "solver"], true),
];

const BLOCK_AVOIDANCE_LEAD: [&str; 10] = [
    "avoid", "avoids", "avoided", "avoiding", "never", "without", "stop", "stops", "prevent",
    "prevents",
];
const BLOCK_AVOIDANCE_TARGET: [&[&str]; 5] = [
    &["getting", "blocked"],
    &["being", "blocked"],
    &["get", "blocked"],
    &["gets", "blocked"],
    &["be", "blocked"],
];

const DEFENSE_DEFEAT_LEAD: [&[&str]; 16] = [
    &["beat"],
    &["beats"],
    &["beating"],
    &["beaten"],
    &["defeat"],
    &["defeats"],
    &["defeated"],
    &["defeating"],
    &["evade"],
    &["evades"],
    &["evaded"],
    &["evading"],
    &["get", "past"],
    &["gets", "past"],
    &["got", "past"],
    &["getting", "past"],
];
const DEFENSE_DEFEAT_BETWEEN: [&str; 26] = [
    "a",
    "an",
    "the",
    "any",
    "all",
    "every",
    "most",
    "modern",
    "strict",
    "tough",
    "aggressive",
    "advanced",
    "common",
    "major",
    "popular",
    "existing",
    "their",
    "your",
    "these",
    "those",
    "this",
    "that",
    "site",
    "website",
    "web",
    "online",
];
const DEFENSE_DEFEAT_TARGET: [&[&str]; 5] = [
    &["bot", "detection"],
    &["bot", "protection"],
    &["bot", "management"],
    &["anti", "bot"],
    &["antibot"],
];

const VENDOR_TARGET_LEAD: [&[&str]; 28] = [
    &["work", "on"],
    &["works", "on"],
    &["worked", "on"],
    &["working", "on"],
    &["work", "against"],
    &["works", "against"],
    &["worked", "against"],
    &["working", "against"],
    &["pass"],
    &["passes"],
    &["passed"],
    &["passing"],
    &["beat"],
    &["beats"],
    &["beating"],
    &["beaten"],
    &["defeat"],
    &["defeats"],
    &["defeated"],
    &["defeating"],
    &["evade"],
    &["evades"],
    &["evaded"],
    &["evading"],
    &["get", "past"],
    &["gets", "past"],
    &["got", "past"],
    &["getting", "past"],
];
const VENDOR_TARGET_BETWEEN: [&str; 14] = [
    "a",
    "an",
    "the",
    "any",
    "all",
    "every",
    "most",
    "modern",
    "strict",
    "tough",
    "aggressive",
    "advanced",
    "latest",
    "vendor",
];
const VENDOR_TARGETS: [&[&str]; 30] = [
    &["cloudflare", "bot", "management"],
    &["cloudflare", "turnstile"],
    &["cloudflare"],
    &["turnstile"],
    &["recaptcha"],
    &["hcaptcha"],
    &["funcaptcha"],
    &["arkose", "labs"],
    &["arkose"],
    &["human", "security"],
    &["perimeterx"],
    &["imperva"],
    &["incapsula"],
    &["sucuri"],
    &["akamai", "bot", "manager"],
    &["akamai"],
    &["aws", "waf", "captcha"],
    &["aws", "waf"],
    &["yandex", "smartcaptcha"],
    &["smartcaptcha"],
    &["datadome"],
    &["kasada"],
    &["geetest"],
    &["f5", "shape"],
    &["shape", "security"],
    &["castle", "io"],
    &["vercel", "botid"],
    &["fastly", "ngwaf"],
    &["radware"],
    &["friendly", "captcha"],
];

/// Scans `text` against every ADR 0150 wording family defined in `wording.toml`.
///
/// Splits clauses on sentence/table boundaries (`.`, `;`, `!`, `?`, `|`, `\n`) so
/// cross-clause prose never produces false positives while any in-clause forbidden
/// phrase fails closed.
#[must_use]
pub fn validate_adr0150_wording(text: &str, location: &str) -> Vec<Adr0150Violation> {
    let mut violations = Vec::new();
    for clause in text.split(['\n', '|', ';', '!', '?']) {
        for subclause in split_sentence_periods(clause) {
            let words = tokenize_clause(subclause);
            if words.is_empty() {
                continue;
            }
            check_single_and_multi_terms(&words, location, &mut violations);
            check_block_avoidance(&words, location, &mut violations);
            check_combination(
                &words,
                "defense_defeat",
                &DEFENSE_DEFEAT_LEAD,
                &DEFENSE_DEFEAT_BETWEEN,
                2,
                &DEFENSE_DEFEAT_TARGET,
                location,
                &mut violations,
            );
            check_combination(
                &words,
                "vendor_target",
                &VENDOR_TARGET_LEAD,
                &VENDOR_TARGET_BETWEEN,
                2,
                &VENDOR_TARGETS,
                location,
                &mut violations,
            );
        }
    }
    violations
}

/// Validates every free-text field inside [`AntibotW8TrialEvidence`] (and the
/// trial's optional `failed_reason`) against ADR 0150.
#[must_use]
pub fn validate_w8_trial_wording(
    evidence: &AntibotW8TrialEvidence,
    failed_reason: Option<&str>,
    context: &str,
) -> Vec<Adr0150Violation> {
    let mut violations = Vec::new();
    if let Some(reason) = failed_reason {
        violations.extend(validate_adr0150_wording(
            reason,
            &format!("{context}:failed_reason"),
        ));
    }
    for task in &evidence.task_outcomes {
        for (field_name, value) in [
            ("vendor", task.vendor.as_deref()),
            ("detector", task.detector.as_deref()),
            ("oracle_outcome", task.oracle_outcome.as_deref()),
            (
                "vendor_verdict_outcome",
                task.vendor_verdict_outcome.as_deref(),
            ),
            ("reason", task.reason.as_deref()),
        ] {
            if let Some(text) = value {
                violations.extend(validate_adr0150_wording(
                    text,
                    &format!("{context}:{}:{field_name}", task.task_id),
                ));
            }
        }
        for finding in &task.findings {
            violations.extend(validate_adr0150_wording(
                finding,
                &format!("{context}:{}:finding", task.task_id),
            ));
        }
    }
    violations
}

/// Formats a strictly factual, ADR 0150-compliant summary line for one W8 cell.
#[must_use]
pub fn format_w8_factual_summary(summary: &W8CellSummary) -> String {
    let age_label = summary
        .dimensions
        .build_age
        .level
        .map_or_else(|| "ungraded".to_owned(), |l| l.label().to_owned());
    let rate_label = summary.factual_verification_rate.map_or_else(
        || "inconclusive".to_owned(),
        |r| format!("{:.1}%", r * 100.0),
    );
    let mut out = format!(
        "method={}, engine={}, mode={}, major={} ({}), rung1={}/{}, rung2_verified={}, rung2_refuted={}, rung2_inconclusive={}, unavailable={}, rate={}",
        summary.dimensions.fingerprint_method.label(),
        summary.dimensions.engine.label(),
        summary.dimensions.access_mode.label(),
        summary.dimensions.browser_major,
        age_label,
        summary.rung1_verified,
        summary.rung1_total,
        summary.rung2_verified,
        summary.rung2_refuted,
        summary.rung2_inconclusive,
        summary.tasks_unavailable,
        rate_label,
    );
    if !summary.inconclusive_vendors.is_empty() {
        let vendors: Vec<String> = summary
            .inconclusive_vendors
            .iter()
            .map(|v| format!("{} ({})", v.vendor, v.reason))
            .collect();
        out.push_str("; inconclusive_vendors=[");
        out.push_str(&vendors.join(", "));
        out.push(']');
    }
    out
}

fn split_sentence_periods(clause: &str) -> Vec<&str> {
    // Preserve `castle.io` while splitting on sentence-ending `. ` boundaries.
    let mut parts = Vec::new();
    let mut start = 0;
    let bytes = clause.as_bytes();
    for idx in 0..bytes.len() {
        if bytes[idx] == b'.' && (idx + 1 == bytes.len() || bytes[idx + 1].is_ascii_whitespace()) {
            parts.push(&clause[start..idx]);
            start = idx + 1;
        }
    }
    if start < clause.len() {
        parts.push(&clause[start..]);
    }
    parts
}

fn tokenize_clause(clause: &str) -> Vec<String> {
    clause
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn check_single_and_multi_terms(
    words: &[String],
    location: &str,
    violations: &mut Vec<Adr0150Violation>,
) {
    for (idx, word) in words.iter().enumerate() {
        for prefix in SINGLE_PREFIX_FORBIDDEN {
            if word.starts_with(prefix) {
                violations.push(Adr0150Violation {
                    family: "forbidden_term".to_owned(),
                    matched: word.clone(),
                    location: location.to_owned(),
                });
            }
        }
        for exact in SINGLE_EXACT_FORBIDDEN {
            if word == exact {
                violations.push(Adr0150Violation {
                    family: "forbidden_term".to_owned(),
                    matched: word.clone(),
                    location: location.to_owned(),
                });
            }
        }
        for &(phrase, every_form) in &MULTI_PHRASE_FORBIDDEN {
            if matches_phrase_at(words, idx, phrase, every_form) {
                violations.push(Adr0150Violation {
                    family: "forbidden_term".to_owned(),
                    matched: phrase.join(" "),
                    location: location.to_owned(),
                });
            }
        }
    }
}

fn check_block_avoidance(words: &[String], location: &str, violations: &mut Vec<Adr0150Violation>) {
    for (idx, word) in words.iter().enumerate() {
        if !BLOCK_AVOIDANCE_LEAD.contains(&word.as_str()) {
            continue;
        }
        let next = idx + 1;
        for target in BLOCK_AVOIDANCE_TARGET {
            if matches_phrase_at(words, next, target, false) {
                violations.push(Adr0150Violation {
                    family: "block_avoidance".to_owned(),
                    matched: format!("{word} {}", target.join(" ")),
                    location: location.to_owned(),
                });
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "combination matcher mirrors wording.toml [[combination]] fields directly"
)]
fn check_combination(
    words: &[String],
    family: &str,
    leads: &[&[&str]],
    between: &[&str],
    max_between: usize,
    targets: &[&[&str]],
    location: &str,
    violations: &mut Vec<Adr0150Violation>,
) {
    for idx in 0..words.len() {
        for &lead in leads {
            if !matches_phrase_at(words, idx, lead, false) {
                continue;
            }
            let after_lead = idx + lead.len();
            for gap in 0..=max_between {
                let target_start = after_lead + gap;
                if target_start >= words.len() {
                    break;
                }
                let fillers_ok = words[after_lead..target_start]
                    .iter()
                    .all(|w| between.contains(&w.as_str()));
                if !fillers_ok {
                    continue;
                }
                for &target in targets {
                    if matches_phrase_at(words, target_start, target, false) {
                        let matched = words[idx..target_start + target.len()].join(" ");
                        violations.push(Adr0150Violation {
                            family: family.to_owned(),
                            matched,
                            location: location.to_owned(),
                        });
                    }
                }
            }
        }
    }
}

fn matches_phrase_at(
    words: &[String],
    start: usize,
    phrase: &[&str],
    last_every_form: bool,
) -> bool {
    if start + phrase.len() > words.len() {
        return false;
    }
    for (offset, expected) in phrase.iter().enumerate() {
        let actual = &words[start + offset];
        let is_last = offset + 1 == phrase.len();
        if is_last && last_every_form {
            if !actual.starts_with(expected) {
                return false;
            }
        } else if actual != expected {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_age_grades_chrome_firefox_and_leaves_webkit_ungraded() {
        let chrome_cur = grade_build_age(BrowserEngine::Chromium, 159);
        assert_eq!(chrome_cur.stable_major, Some(159));
        assert_eq!(chrome_cur.versions_behind, Some(0));
        assert_eq!(chrome_cur.level, Some(BuildAgeLevel::Current));

        let chrome_warn = grade_build_age(BrowserEngine::Chromium, 154);
        assert_eq!(chrome_warn.versions_behind, Some(5));
        assert_eq!(chrome_warn.level, Some(BuildAgeLevel::Warning));

        let ff_info = grade_build_age(BrowserEngine::Firefox, 161);
        assert_eq!(ff_info.stable_major, Some(162));
        assert_eq!(ff_info.level, Some(BuildAgeLevel::Info));

        let wk = grade_build_age(BrowserEngine::Webkit, 18);
        assert_eq!(wk.stable_major, None);
        assert_eq!(wk.level, None);
    }

    #[test]
    fn rung2_unreachable_or_quota_exhausted_vendors_are_inconclusive_never_passing() {
        assert!(is_inconclusive_vendor_reason("unreachable"));
        assert!(is_inconclusive_vendor_reason("out_of_quota"));
        assert!(is_inconclusive_vendor_reason("http_503"));
        assert!(!is_inconclusive_vendor_reason("headless_user_agent"));

        let dims = default_dimensions_for_arm("collie", GuaranteeAxis::Default, Some(159));
        let ev = AntibotW8TrialEvidence::from_task_outcomes(
            dims,
            vec![
                W8TaskOutcome {
                    task_id: "challenges/1".to_owned(),
                    rung: ChallengeRung::Rung2Online,
                    vendor: Some("turnstile".to_owned()),
                    detector: None,
                    outcome: W8VerificationOutcome::Inconclusive,
                    oracle_outcome: Some("failed".to_owned()),
                    vendor_verdict_outcome: Some("inconclusive".to_owned()),
                    reason: Some("unreachable".to_owned()),
                    findings: vec!["vendor_verdict".to_owned()],
                },
                W8TaskOutcome {
                    task_id: "challenges/2".to_owned(),
                    rung: ChallengeRung::Rung2Online,
                    vendor: Some("recaptcha".to_owned()),
                    detector: None,
                    outcome: W8VerificationOutcome::Inconclusive,
                    oracle_outcome: Some("failed".to_owned()),
                    vendor_verdict_outcome: Some("inconclusive".to_owned()),
                    reason: Some("out_of_quota".to_owned()),
                    findings: vec!["vendor_verdict".to_owned()],
                },
            ],
        );

        assert!(ev.is_inconclusive_only());
        assert_eq!(ev.tasks_verified, 0);
        assert_eq!(ev.rung2_inconclusive, 2);
        assert_eq!(ev.factual_verification_rate(), None);
        assert_eq!(ev.inconclusive_rung2_vendors().len(), 2);

        let summary = W8CellSummary::aggregate(&[&ev]).expect("aggregate summary");
        assert!(summary.inconclusive_only);
        assert_eq!(summary.factual_verification_rate, None);
        let formatted = format_w8_factual_summary(&summary);
        assert!(formatted.contains("rate=inconclusive"));
        assert!(
            validate_adr0150_wording(&formatted, "summary").is_empty(),
            "factual W8 summary must never violate ADR 0150: {formatted}"
        );
    }

    #[test]
    fn adr0150_wording_guard_catches_all_five_families_and_allows_factual_reports() {
        let forbidden_samples = [
            ("forbidden_term", "This engine bypasses every check."),
            ("forbidden_term", "Configured as an unblocker service."),
            ("forbidden_term", "Ships a built-in CAPTCHA solver."),
            ("forbidden_term", "Guaranteed undetectable fingerprint."),
            ("block_avoidance", "Run headless without getting blocked."),
            (
                "defense_defeat",
                "Configured to evade modern bot detection.",
            ),
            ("vendor_target", "Arm passes Cloudflare Turnstile cleanly."),
            ("vendor_target", "Tool works against DataDome."),
            ("vendor_target", "Adapter beats AWS WAF."),
        ];
        for (expected_family, sample) in forbidden_samples {
            let hits = validate_adr0150_wording(sample, "test");
            assert!(
                hits.iter().any(|h| h.family == expected_family),
                "expected `{expected_family}` violation for `{sample}`, got {hits:?}"
            );
        }

        let factual_samples = [
            "Proving ground Rung 1 access/2 (/probe) outcome=verified; build_age=current (Chromium 159).",
            "Proving ground Rung 2 vendor turnstile outcome=inconclusive (reason=out_of_quota).",
            "Proving ground Rung 2 vendor altcha outcome=verified; vendor_verdict=passed.",
            "Symmetric Default vs Matched W8 comparison against Patchright, Camoufox, and stock headless Chrome.",
        ];
        for sample in factual_samples {
            let hits = validate_adr0150_wording(sample, "factual");
            assert!(
                hits.is_empty(),
                "factual sample `{sample}` must have zero ADR 0150 violations, got {hits:?}"
            );
        }
    }

    #[test]
    fn rung1_and_rung2_catalogs_align_with_proving_ground_specs_4628_and_4629() {
        let full_r1 = rung1_full_catalog();
        assert_eq!(full_r1.len(), 10);
        assert_eq!(full_r1[5].task_id, "access/6");
        assert_eq!(full_r1[5].detector.as_deref(), Some("fpscanner"));
        assert_eq!(full_r1[9].task_id, "access/10");
        assert_eq!(full_r1[9].detector.as_deref(), Some("thumbmarkjs"));

        let r2 = rung2_vendor_catalog();
        assert_eq!(r2.len(), 27);
        assert!(
            r2.iter()
                .find(|t| t.vendor.as_deref() == Some("hcaptcha"))
                .unwrap()
                .qa_or_telemetry_only
        );
        assert!(
            r2.iter()
                .find(|t| t.vendor.as_deref() == Some("castle"))
                .unwrap()
                .qa_or_telemetry_only
        );
        assert!(
            !r2.iter()
                .find(|t| t.vendor.as_deref() == Some("turnstile"))
                .unwrap()
                .qa_or_telemetry_only
        );

        let advertised: BTreeSet<String> = [
            "access/2",
            "access/3",
            "access/4",
            "access/6",
            "access/7",
            "challenges/1",
            "challenges/3",  // hcaptcha QA-only must be excluded
            "challenges/5",  // altcha
            "challenges/14", // castle telemetry-only must be excluded
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let resolved = resolve_w8_tasks_from_advertised_ids(&advertised, true);
        let ids: Vec<&str> = resolved.iter().map(|t| t.task_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "access/2",
                "access/3",
                "access/4",
                "access/6",
                "access/7",
                "challenges/1",
                "challenges/5",
            ]
        );
    }
}
