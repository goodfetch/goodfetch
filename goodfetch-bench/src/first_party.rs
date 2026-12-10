//! First-party Foxhound and Collie Layer 3 competitive adapters with all
//! `A1`-`A8` harness defect fixes (spec #4144, ticket #4174).
//!
//! Speaks the exact same symmetric `cold` (`--spec <in> --out <out>`) and
//! `warm` (`--warm` NDJSON `ready` -> `run` -> `done` -> `quit`) contract as
//! every external competitor, driving real `goodfetch-foxhound`,
//! `goodfetch-collie`, and `goodfetch-extractor` workspace code.
//!
//! Size: one concern, the first-party Foxhound and Collie competitive adapter
//! entry points, scenario settings, and JSON-RPC crawl/page drivers.
#![expect(
    clippy::disallowed_methods,
    reason = "first-party adapter entry points manage temp homes, stdin/stdout NDJSON, and wall clocks synchronously (STYLE.md)"
)]

mod collie_actions;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, Write as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Instant;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::browser_cache::{
    BuildPlatform, CHROME_FOR_TESTING, CacheLocation, Platform, entry_present,
};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
use goodfetch_extractor::{Attempts, BuiltIn, Chosen, Context, Document, Serialization, formats};
use goodfetch_protocol::browser_cache::{ArtifactId, ArtifactKind};
use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::page::{Asked, FormatsRequest};
use goodfetch_protocol::settings::BROWSERS_PATH_VARIABLE;
use goodfetch_test_support::CountingVfs;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::task::JoinSet;
use url::Url;

use crate::ablation::collie::{
    AD_HOSTS, ColliePage, CollieRow, PAGE_LOAD_HOST, locate_pinned_chrome_cache, run_collie_worker,
    run_in_memory_engine,
};
use crate::ablation::{check_rpc_ok, rpc_call};
use crate::adapter::{
    AdapterItem, AdapterTrialOutput, AdapterTrialSpec, WARM_PROTOCOL_VERSION, WarmMessageIn,
    WarmMessageOut,
};
use crate::bricks::build_runtime;
use crate::competitor::GuaranteeAxis;
use crate::network::SharedFixtureDnsResolver;
use crate::proving_ground::ProvingGroundHandle;
use crate::schema::MicroError;

/// Transport mode distinguished explicitly for `raw` matched rows (fix `A1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EngineTransportMode {
    /// In-process `Linked` engine over in-memory transport.
    Linked,
    /// Separate-process `Attached` engine over JSON-RPC stdio.
    Attached,
}

/// Resolved Foxhound scenario settings proving fixes `A1`-`A5`.
#[derive(Clone, Debug, PartialEq)]
pub struct FoxhoundScenarioSettings {
    /// Scenario name (`raw`, `polite`, `rendered`, `realistic`, `handled`, `auto`, `extraction`).
    pub scenario: String,
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// `fetch.tier` (`"browser"` for `rendered`; `"http"` for all static scenarios, fixing `A3` handled Chrome launch).
    pub fetch_tier: &'static str,
    /// `run_state.durability` (`"off"` in `Matched`, `"batch"` in `Default` — fixing `A4` `full`).
    pub durability: &'static str,
    /// `site_preferences.respect_robots_txt`.
    pub respect_robots_txt: bool,
    /// `politeness.sharing` (`"run"` in `Matched`, `"shared"` in `Default`).
    pub politeness_sharing: &'static str,
    /// Aligned TLS profile requested in `auto` matched (fixing `A4`).
    pub tls_aligned: bool,
    /// Whether `Linked` or `Attached` engine transport is used (fixing `A1`).
    pub transport: EngineTransportMode,
    /// Whether extraction runs and joins Spec 4 F1/ROUGE scores (fixing `A5`).
    pub extraction_enabled: bool,
    /// Real `crawl.start` settings JSON object passed to `goodfetch-foxhound`.
    pub settings_json: Value,
}

/// Builds canonical Foxhound settings for `(scenario, guarantee_axis)` fixing `A1`-`A5`.
#[must_use]
pub fn foxhound_settings_for_scenario(
    scenario: &str,
    guarantee_axis: GuaranteeAxis,
    site_ip: &str,
    hosts: &[String],
    concurrency: u32,
    transport: EngineTransportMode,
) -> FoxhoundScenarioSettings {
    let matched = guarantee_axis == GuaranteeAxis::Matched;
    let (fetch_tier, durability, respect_robots_txt, politeness_sharing, tls_aligned, extraction) =
        match (scenario, guarantee_axis) {
            // A4 fix: `auto` uses `durability = "off"` + aligned TLS in Matched.
            ("auto", GuaranteeAxis::Matched) => ("http", "off", false, "run", true, false),
            // A2 fix: `polite` respects robots.txt and run-private politeness pacing.
            ("polite", GuaranteeAxis::Matched) => ("http", "off", true, "run", false, false),
            // A5 fix: `extraction` aligns storage (`durability = "off"` in Matched) and extracts content.
            ("extraction", GuaranteeAxis::Matched) => ("http", "off", false, "run", false, true),
            ("extraction", GuaranteeAxis::Default) => {
                ("http", "batch", true, "shared", false, true)
            }
            // M1 #2183: `rendered` forces the browser tier on both axes.
            ("rendered", GuaranteeAxis::Matched) => ("browser", "off", false, "run", false, false),
            ("rendered", GuaranteeAxis::Default) => {
                ("browser", "batch", true, "shared", false, false)
            }
            // A1 (`raw`) & A3 (`handled`): HTTP tier with `durability = "off"` and zero Chrome on static HTML.
            (_, GuaranteeAxis::Matched) => ("http", "off", false, "run", false, false),
            // A4 (`auto` Default) & general Default: `durability = "batch"` (never `full`) and default switches.
            (_, GuaranteeAxis::Default) => ("http", "batch", true, "shared", false, false),
        };

    let mut resolve_map = serde_json::Map::new();
    for host in hosts {
        resolve_map.insert(host.clone(), json!([site_ip]));
    }
    let politeness = if respect_robots_txt || !matched || scenario == "rendered" {
        json!({
            "sharing": politeness_sharing,
            "domain": { "delay": 0, "concurrency": u64::from(concurrency.max(1)) },
        })
    } else {
        json!({
            "sharing": "run",
            "domain": { "delay": 0, "concurrency": Value::Null },
        })
    };
    let defaults_on = !matched;
    let filter_lists_on = defaults_on || scenario == "rendered";

    let crawl_obj = if scenario == "polite" {
        json!({
            "handler": { "concurrency": u64::from(concurrency.max(1)) },
            "scope": { "strategy": "all" },
        })
    } else {
        json!({ "handler": { "concurrency": u64::from(concurrency.max(1)) } })
    };

    let mut settings_obj = serde_json::Map::new();
    settings_obj.insert("network".to_owned(), json!({ "resolve": resolve_map }));
    settings_obj.insert("egress".to_owned(), json!({ "private_ranges": hosts }));
    settings_obj.insert(
        "fetch".to_owned(),
        json!({
            "tier": fetch_tier,
            "block_classification": defaults_on,
        }),
    );
    if scenario == "rendered" && matched {
        settings_obj.insert(
            "browser".to_owned(),
            json!({ "block_classification": false }),
        );
    }
    settings_obj.insert("run_state".to_owned(), json!({ "durability": durability }));
    settings_obj.insert(
        "site_preferences".to_owned(),
        json!({ "respect_robots_txt": respect_robots_txt }),
    );
    settings_obj.insert("politeness".to_owned(), politeness);
    settings_obj.insert("crawl".to_owned(), crawl_obj);
    settings_obj.insert("frontier".to_owned(), json!({ "learning": defaults_on }));
    settings_obj.insert("provenance".to_owned(), json!({ "log": defaults_on }));
    settings_obj.insert(
        "dataset".to_owned(),
        json!({ "records": defaults_on || extraction }),
    );
    settings_obj.insert(
        "filter_lists".to_owned(),
        json!({
            "ads": filter_lists_on,
            "trackers": filter_lists_on,
            "annoyances": filter_lists_on,
        }),
    );
    if tls_aligned {
        // A4: align TLS verification with Spider's platform verifier (strict, no invalid-cert exceptions).
        settings_obj.insert("tls".to_owned(), json!({ "accept_invalid_certs": {} }));
    }
    let settings_json = Value::Object(settings_obj);

    FoxhoundScenarioSettings {
        scenario: scenario.to_owned(),
        guarantee_axis,
        fetch_tier,
        durability,
        respect_robots_txt,
        politeness_sharing,
        tls_aligned,
        transport,
        extraction_enabled: extraction,
        settings_json,
    }
}

/// Resolved Collie scenario settings proving fixes `A6`-`A7` and `#2440`.
#[derive(Clone, Debug, PartialEq)]
pub struct CollieScenarioSettings {
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Ablation row backing this configuration (`Row0` for `Matched`, `Default` for `Default`).
    pub ablation_row: CollieRow,
    /// Whether `action.force` disables the Guard (`true` for `Matched`, `false` for `Default`).
    pub action_force: bool,
    /// Human-readable Guard state (`"off (action.force=true)"` or `"on (action.force=false)"`).
    pub guard_status: &'static str,
    /// Resolved settings map verifying all 6 controls are off in `Matched`.
    pub resolved_settings: BTreeMap<String, Value>,
}

/// Builds canonical Collie settings fixing `A6`, `A7`, and `#2440` (all controls
/// off in `Matched` including Guard off via `action.force = true`).
#[must_use]
pub fn collie_settings_for_axis(guarantee_axis: GuaranteeAxis) -> CollieScenarioSettings {
    let (ablation_row, action_force, guard_status) = match guarantee_axis {
        GuaranteeAxis::Matched => (CollieRow::Row0, true, "off (action.force=true)"),
        GuaranteeAxis::Default => (CollieRow::Default, false, "on (action.force=false)"),
    };
    CollieScenarioSettings {
        guarantee_axis,
        ablation_row,
        action_force,
        guard_status,
        resolved_settings: ablation_row.resolved_settings(),
    }
}

/// Runs the first-party Foxhound competitive adapter (`--spec`/`--out` or `--warm`).
///
/// # Errors
///
/// Returns [`MicroError`] on I/O or JSON framing failure.
pub fn run_foxhound_competitor_cli(
    spec_path: Option<&Path>,
    out_path: Option<&Path>,
    warm: bool,
) -> Result<(), MicroError> {
    run_competitor_loop(spec_path, out_path, warm, execute_foxhound_trial)
}

/// Runs the first-party Collie competitive adapter (`--spec`/`--out` or `--warm`).
///
/// # Errors
///
/// Returns [`MicroError`] on I/O or JSON framing failure.
pub fn run_collie_competitor_cli(
    spec_path: Option<&Path>,
    out_path: Option<&Path>,
    warm: bool,
) -> Result<(), MicroError> {
    run_competitor_loop(spec_path, out_path, warm, execute_collie_trial)
}

fn run_competitor_loop<F>(
    spec_path: Option<&Path>,
    out_path: Option<&Path>,
    warm: bool,
    executor: F,
) -> Result<(), MicroError>
where
    F: Fn(&AdapterTrialSpec) -> AdapterTrialOutput,
{
    if warm {
        let ready = WarmMessageOut::Ready {
            protocol: WARM_PROTOCOL_VERSION,
            pid: Some(std::process::id()),
        };
        write_ndjson_stdout(&ready)?;

        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let raw = line.map_err(|source| MicroError::Io {
                context: "reading warm stdin line".to_owned(),
                source,
            })?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let msg: WarmMessageIn =
                serde_json::from_str(trimmed).map_err(|source| MicroError::Json {
                    context: format!("parsing warm NDJSON request `{trimmed}`"),
                    source,
                })?;
            match msg {
                WarmMessageIn::Quit => break,
                WarmMessageIn::Run { id, spec } => {
                    let result = executor(&spec);
                    write_ndjson_stdout(&WarmMessageOut::Done { id, result })?;
                }
            }
        }
        return Ok(());
    }

    let (Some(spec_file), Some(out_file)) = (spec_path, out_path) else {
        return Err(MicroError::InvalidArgument(
            "expected `--spec <path> --out <path>` or `--warm`".to_owned(),
        ));
    };
    let raw = std::fs::read_to_string(spec_file).map_err(|source| MicroError::Io {
        context: format!("reading spec `{}`", spec_file.display()),
        source,
    })?;
    let spec: AdapterTrialSpec = serde_json::from_str(&raw).map_err(|source| MicroError::Json {
        context: "decoding AdapterTrialSpec".to_owned(),
        source,
    })?;
    let result = executor(&spec);
    let encoded = serde_json::to_vec_pretty(&result).map_err(|source| MicroError::Json {
        context: "encoding AdapterTrialOutput".to_owned(),
        source,
    })?;
    std::fs::write(out_file, encoded).map_err(|source| MicroError::Io {
        context: format!("writing output `{}`", out_file.display()),
        source,
    })
}

fn write_ndjson_stdout(msg: &WarmMessageOut) -> Result<(), MicroError> {
    let mut line = serde_json::to_string(msg).map_err(|source| MicroError::Json {
        context: "serializing warm NDJSON message".to_owned(),
        source,
    })?;
    line.push('\n');
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    lock.write_all(line.as_bytes())
        .and_then(|()| lock.flush())
        .map_err(|source| MicroError::Io {
            context: "writing warm NDJSON line to stdout".to_owned(),
            source,
        })
}

struct FoxhoundTrialError {
    source: MicroError,
    browser_launched: bool,
}

impl From<MicroError> for FoxhoundTrialError {
    fn from(source: MicroError) -> Self {
        Self {
            source,
            browser_launched: false,
        }
    }
}

fn trial_output_from_result(
    result: Result<AdapterTrialOutput, FoxhoundTrialError>,
    elapsed_ms: f64,
) -> AdapterTrialOutput {
    match result {
        Ok(mut out) => {
            out.elapsed_ms = elapsed_ms;
            out
        }
        Err(err) => AdapterTrialOutput {
            ok: false,
            error: Some(err.source.to_string()),
            pages_fetched: 0,
            items: Vec::new(),
            browser_launched: err.browser_launched,
            elapsed_ms,
            collie_actions: None,
        },
    }
}

/// Executes one real `goodfetch-foxhound` crawl trial against the local Proving ground.
fn execute_foxhound_trial(spec: &AdapterTrialSpec) -> AdapterTrialOutput {
    let started = Instant::now();
    let result = execute_foxhound_inner(spec);
    trial_output_from_result(result, started.elapsed().as_secs_f64() * 1000.0)
}

fn execute_foxhound_inner(
    spec: &AdapterTrialSpec,
) -> Result<AdapterTrialOutput, FoxhoundTrialError> {
    let pg_addr: SocketAddr = spec.proving_ground_addr.parse().map_err(|err| {
        MicroError::InvalidArgument(format!("invalid proving_ground_addr: {err}"))
    })?;
    let parsed_seed = Url::parse(&spec.seed_url)
        .map_err(|err| MicroError::InvalidArgument(format!("invalid seed_url: {err}")))?;
    let seed_host = parsed_seed.host_str().unwrap_or("realistic.localhost");

    let hosts = collect_scenario_hosts(&spec.scenario, seed_host, spec.expected_pages);
    let site_ip = resolve_scenario_site_ip(spec, seed_host, pg_addr)?;
    let transport = match spec.extra.get("transport").and_then(Value::as_str) {
        Some("attached") => EngineTransportMode::Attached,
        _ => EngineTransportMode::Linked,
    };
    let cfg = foxhound_settings_for_scenario(
        &spec.scenario,
        spec.guarantee_axis,
        &site_ip,
        &hosts,
        spec.concurrency,
        transport,
    );

    let home = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp home for Foxhound competitive trial".to_owned(),
        source,
    })?;
    let label = format!("compare/foxhound/{}", spec.scenario);
    let browsers_path = if cfg.fetch_tier == "browser" {
        Some(
            resolve_host_foxhound_browsers_path().map_err(|detail| MicroError::WorkerFailed {
                brick: label.clone(),
                detail,
            })?,
        )
    } else {
        None
    };
    let crawl_result = match cfg.transport {
        EngineTransportMode::Linked => {
            let metrics = Metrics::default();
            let vfs = CountingVfs::register();
            run_foxhound_linked_crawl(
                home.path(),
                browsers_path.as_deref(),
                &vfs,
                metrics,
                &spec.seed_url,
                &cfg.settings_json,
                cfg.extraction_enabled,
                spec.expected_pages,
                &label,
            )?
        }
        EngineTransportMode::Attached => run_foxhound_attached_crawl(
            home.path(),
            browsers_path.as_deref(),
            cfg.fetch_tier,
            &spec.seed_url,
            &cfg.settings_json,
            cfg.extraction_enabled,
            spec.expected_pages,
            &label,
        )?,
    };

    // Never query Proving ground `/observations` or issue duplicate HTTP fetches:
    // items and counts come strictly from Foxhound's own crawl report / dataset.
    let pages_fetched = (crawl_result.items.len() as u64).max(crawl_result.succeeded);
    Ok(AdapterTrialOutput {
        ok: pages_fetched >= spec.expected_pages,
        error: if pages_fetched >= spec.expected_pages {
            None
        } else {
            Some(format!(
                "Foxhound fetched {pages_fetched}/{} pages",
                spec.expected_pages
            ))
        },
        pages_fetched,
        items: crawl_result.items,
        browser_launched: crawl_result.browser_launched,
        elapsed_ms: 0.0,
        collie_actions: None,
    })
}

/// Resolves the Proving ground fixture host IP through the shared Proving ground
/// DNS fixture resolver when `spec.extra["dns_server"]` is wired (mandatory for
/// shaped WAN profiles), falling back to `pg_addr.ip()` only when no shared DNS
/// fixture address is supplied.
fn resolve_scenario_site_ip(
    spec: &AdapterTrialSpec,
    seed_host: &str,
    pg_addr: SocketAddr,
) -> Result<String, MicroError> {
    let Some(dns_raw) = spec.extra.get("dns_server").and_then(Value::as_str) else {
        return Ok(pg_addr.ip().to_string());
    };
    let resolver = SharedFixtureDnsResolver::parse(dns_raw)?;
    let addresses = resolver.resolve_ipv4(seed_host)?;
    let first = addresses.first().ok_or_else(|| MicroError::WorkerFailed {
        brick: "proving-ground-dns".to_owned(),
        detail: format!(
            "shared DNS fixture `{dns_raw}` returned no IPv4 address for `{seed_host}`"
        ),
    })?;
    Ok(first.to_string())
}

/// Locates the Browser cache root containing the pinned Chrome for Testing
/// build for Foxhound's `rendered` scenario.
///
/// Checks explicit `browsers_path` (`GOODFETCH_BROWSERS_PATH`),
/// `$GOODFETCH_HOME/browsers`, and user cache/data roots, matching ONLY the
/// canonical ADR 0098 `<root>/browser/chrome-for-testing/<PINNED_BUILD>/files/<exe>`
/// layout with a readable `entry.json` (normalizing `<parent>/browser` back to
/// `<parent>`). Flat `<root>/chrome-for-testing/` layouts and stale build
/// versions are never accepted.
///
/// # Errors
///
/// Returns a human-readable message if no pinned Chrome for Testing executable
/// is found in any candidate root.
pub fn resolve_foxhound_browsers_path(
    browsers_path: Option<&Path>,
    goodfetch_home: Option<&Path>,
    fallback_roots: &[PathBuf],
) -> Result<PathBuf, String> {
    let Some(build_platform) = Platform::current().build_platform() else {
        return Err(format!(
            "unsupported platform `{}` for pinned Chrome for Testing",
            std::env::consts::OS
        ));
    };
    let Some(rel_exe) = build_platform.chrome_for_testing_executable() else {
        return Err("no pinned Chrome for Testing executable path for this platform".to_owned());
    };
    let Some(artifact_id) = pinned_chrome_for_testing_artifact(build_platform) else {
        return Err("no pinned Chrome for Testing artifact metadata for this platform".to_owned());
    };

    let mut candidates = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !candidates.contains(&path) {
            candidates.push(path);
        }
    };
    if let Some(explicit) = browsers_path {
        push_unique(explicit.to_path_buf());
    }
    if let Some(home) = goodfetch_home {
        push_unique(CacheLocation::new(home, None).root().to_path_buf());
        push_unique(home.to_path_buf());
    }
    for root in fallback_roots {
        push_unique(CacheLocation::new(root, None).root().to_path_buf());
        push_unique(root.clone());
    }

    for root in &candidates {
        if let Some(canonical) = canonical_cache_root(root, &artifact_id, rel_exe) {
            return Ok(canonical);
        }
    }
    Err(format!(
        "pinned Chrome for Testing `{}` not found in {candidates:?}; run `foxhound browser install`",
        artifact_id.build
    ))
}

fn pinned_chrome_for_testing_artifact(build_platform: BuildPlatform) -> Option<ArtifactId> {
    goodfetch_collie::pinned_artifacts()
        .into_iter()
        .find(|pin| {
            pin.id.kind == ArtifactKind::Browser
                && pin.id.name == CHROME_FOR_TESTING
                && pin.platform == Some(build_platform)
        })
        .map(|pin| pin.id)
}

fn has_pinned_chrome_entry(root: &Path, artifact_id: &ArtifactId, rel_exe: &str) -> bool {
    entry_present(root, artifact_id)
        && CacheLocation::new(root, Some(root.to_path_buf()))
            .artifact_files(artifact_id)
            .join(rel_exe)
            .is_file()
}

fn canonical_cache_root(
    candidate: &Path,
    artifact_id: &ArtifactId,
    rel_exe: &str,
) -> Option<PathBuf> {
    if has_pinned_chrome_entry(candidate, artifact_id, rel_exe) {
        return Some(candidate.to_path_buf());
    }
    if candidate.file_name() == Some(OsStr::new(artifact_id.kind.as_str()))
        && let Some(parent) = candidate.parent()
        && !parent.as_os_str().is_empty()
        && has_pinned_chrome_entry(parent, artifact_id, rel_exe)
    {
        return Some(parent.to_path_buf());
    }
    None
}

fn resolve_host_foxhound_browsers_path() -> Result<PathBuf, String> {
    let browsers_path = std::env::var_os(BROWSERS_PATH_VARIABLE)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let goodfetch_home = std::env::var_os("GOODFETCH_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let mut fallbacks = Vec::new();
    for var in ["XDG_CACHE_HOME", "XDG_DATA_HOME", "LOCALAPPDATA", "APPDATA"] {
        if let Some(dir) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            fallbacks.push(PathBuf::from(dir).join("goodfetch"));
        }
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let home = PathBuf::from(home);
        fallbacks.push(home.join(".cache").join("goodfetch"));
        fallbacks.push(home.join(".local").join("share").join("goodfetch"));
        #[cfg(target_os = "macos")]
        {
            fallbacks.push(home.join("Library").join("Caches").join("goodfetch"));
            fallbacks.push(
                home.join("Library")
                    .join("Application Support")
                    .join("goodfetch"),
            );
        }
    }
    resolve_foxhound_browsers_path(
        browsers_path.as_deref(),
        goodfetch_home.as_deref(),
        &fallbacks,
    )
}

fn collect_scenario_hosts(scenario: &str, seed_host: &str, expected_pages: u64) -> Vec<String> {
    if scenario == "polite" {
        let max_domains = expected_pages.clamp(1, 1_000);
        (1..=max_domains)
            .map(|d| format!("polite-{d}.localhost"))
            .collect()
    } else {
        vec![seed_host.to_owned()]
    }
}

struct FoxhoundCrawlOutcome {
    succeeded: u64,
    items: Vec<AdapterItem>,
    report_browser_time_ms: u64,
    browser_launched: bool,
}

fn linked_browser_launched(work: &CountedWork, report_browser_time_ms: u64) -> bool {
    work.read(Row::ContextsCreated) > 0
        || work.read(Row::PageOpeningCommands) > 0
        || report_browser_time_ms > 0
}

fn attached_browser_launched(
    fetch_tier: &str,
    succeeded: u64,
    report_browser_time_ms: u64,
) -> bool {
    report_browser_time_ms > 0 || (fetch_tier == "browser" && succeeded > 0)
}

fn finalize_linked_crawl_result(
    result: Result<FoxhoundCrawlOutcome, MicroError>,
    work: &CountedWork,
) -> Result<FoxhoundCrawlOutcome, FoxhoundTrialError> {
    match result {
        Ok(mut outcome) => {
            outcome.browser_launched =
                linked_browser_launched(work, outcome.report_browser_time_ms);
            Ok(outcome)
        }
        Err(source) => Err(FoxhoundTrialError {
            source,
            browser_launched: linked_browser_launched(work, 0),
        }),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "linked Foxhound crawl threads temp home, browsers path, VFS, metrics, seed, settings, extraction flag, and label"
)]
fn run_foxhound_linked_crawl(
    home_dir: &Path,
    browsers_path: Option<&Path>,
    vfs: &CountingVfs,
    metrics: Metrics,
    start_url: &str,
    settings: &Value,
    read_dataset: bool,
    expected_pages: u64,
    label: &str,
) -> Result<FoxhoundCrawlOutcome, FoxhoundTrialError> {
    let work = metrics.counted_work().clone();
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition();
    let engine = Engine::new(identity, &composition)
        .map(|e| e.with_metrics(metrics))
        .map_err(|err| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("Foxhound Engine::new failed: {err}"),
        })?;
    let mut env = BTreeMap::new();
    if let Some(root) = browsers_path {
        env.insert(
            OsString::from(BROWSERS_PATH_VARIABLE),
            root.as_os_str().to_os_string(),
        );
    }
    let deps = Dependencies {
        environment: env,
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(home_dir.to_owned())
            .with_browsers_path(browsers_path.map(Path::to_path_buf)),
        clock: Clock::system(),
        entropy: Entropy::seeded(4174),
        blocking: BlockingPolicy::Threads,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions {
            vfs: Some(vfs.name().to_owned()),
            work: work.clone(),
            ..RunStateOptions::default()
        },
        politeness: PolitenessOptions {
            vfs: Some(vfs.name().to_owned()),
            work: work.clone(),
            ..PolitenessOptions::default()
        },
    };

    let crawl_res = run_in_memory_engine(
        engine,
        deps,
        label,
        "dialing Foxhound engine failed",
        |reader, writer| {
            drive_foxhound_crawl(
                reader,
                writer,
                start_url,
                settings,
                read_dataset,
                expected_pages,
                label,
            )
        },
    );
    finalize_linked_crawl_result(crawl_res, &work)
}

#[expect(
    clippy::too_many_arguments,
    reason = "attached Foxhound crawl threads temp home, browsers path, fetch tier, seed, settings, extraction flag, and label"
)]
fn run_foxhound_attached_crawl(
    home_dir: &Path,
    browsers_path: Option<&Path>,
    fetch_tier: &str,
    start_url: &str,
    settings: &Value,
    read_dataset: bool,
    expected_pages: u64,
    label: &str,
) -> Result<FoxhoundCrawlOutcome, MicroError> {
    let bin_name = if cfg!(windows) {
        "goodfetch-foxhound.exe"
    } else {
        "goodfetch-foxhound"
    };
    let foxhound_bin = std::env::var_os("GOODFETCH_FOXHOUND_BIN")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|dir| dir.join(bin_name)))
                .filter(|p| p.is_file())
        })
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: "Attached transport requested (`A1`) but `goodfetch-foxhound` binary was not found (set GOODFETCH_FOXHOUND_BIN)".to_owned(),
        })?;

    let runtime = build_runtime(label, 2, 2)?;
    runtime.block_on(async {
        let mut cmd = tokio::process::Command::new(&foxhound_bin);
        cmd.arg("attached-engine")
            .env("GOODFETCH_HOME", home_dir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        match browsers_path {
            Some(root) => {
                cmd.env(BROWSERS_PATH_VARIABLE, root);
            }
            None => {
                cmd.env_remove(BROWSERS_PATH_VARIABLE);
            }
        }
        let mut child = cmd.spawn().map_err(|source| MicroError::Io {
            context: format!("spawning `{}` attached-engine", foxhound_bin.display()),
            source,
        })?;
        let stdin = child.stdin.take().ok_or_else(|| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: "attached goodfetch-foxhound stdin unavailable".to_owned(),
        })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| MicroError::WorkerFailed {
                brick: label.to_owned(),
                detail: "attached goodfetch-foxhound stdout unavailable".to_owned(),
            })?;
        let outcome = drive_foxhound_crawl(
            stdout,
            stdin,
            start_url,
            settings,
            read_dataset,
            expected_pages,
            label,
        )
        .await;
        let _ = child.wait().await;
        outcome.map(|mut out| {
            out.browser_launched =
                attached_browser_launched(fetch_tier, out.succeeded, out.report_browser_time_ms);
            out
        })
    })
}

async fn drive_foxhound_crawl<R, W>(
    reader: R,
    mut writer: W,
    start_url: &str,
    settings: &Value,
    read_dataset: bool,
    expected_pages: u64,
    label: &str,
) -> Result<FoxhoundCrawlOutcome, MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = BufReader::new(reader).lines();

    let hello = rpc_call(
        &mut lines,
        &mut writer,
        1,
        "hello",
        &json!({
            "protocol_version": PROTOCOL_VERSION.to_string(),
            "surface": "rust",
            "needs": "foxhound",
            "product_version": "0.0.0",
        }),
        label,
    )
    .await?;
    check_rpc_ok(&hello, "hello", label)?;

    let extraction_formats = if read_dataset {
        json!({ "text": true, "metadata": true })
    } else {
        json!({})
    };
    let start = rpc_call(
        &mut lines,
        &mut writer,
        2,
        "crawl.start",
        &json!({
            "run_id": "compare-layer3",
            "seeds": [{ "url": start_url, "label": "page" }],
            "datasets": [],
            "extraction": { "formats": extraction_formats, "follow": "scope" },
            "settings": settings,
        }),
        label,
    )
    .await?;
    check_rpc_ok(&start, "crawl.start", label)?;

    let finish = rpc_call(
        &mut lines,
        &mut writer,
        3,
        "run.finish",
        &json!({ "run_id": "compare-layer3" }),
        label,
    )
    .await?;
    check_rpc_ok(&finish, "run.finish", label)?;

    let report = &finish["result"];
    if report["lifecycle"].as_str() != Some("finished") {
        let _ = writer.shutdown().await;
        return Err(MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("Foxhound crawl did not finish cleanly: {report}"),
        });
    }

    let mut items = Vec::new();
    if read_dataset {
        let page_resp = rpc_call(
            &mut lines,
            &mut writer,
            4,
            "dataset.page",
            &json!({
                "run_id": "compare-layer3",
                "dataset": "pages",
                "limit": expected_pages.clamp(1, 1_000),
            }),
            label,
        )
        .await?;
        check_rpc_ok(&page_resp, "dataset.page", label)?;
        items = decode_dataset_page_items(&page_resp);
    }
    let _ = writer.shutdown().await;
    let succeeded = report["requests"]["succeeded"]
        .as_u64()
        .or_else(|| report["pages"]["succeeded"].as_u64())
        .or_else(|| report["counts"]["succeeded"].as_u64())
        .unwrap_or(0);
    let report_browser_time_ms = report["usage"]["browser_time"].as_u64().unwrap_or(0);
    Ok(FoxhoundCrawlOutcome {
        succeeded,
        items,
        report_browser_time_ms,
        browser_launched: false,
    })
}

fn decode_dataset_page_items(page_resp: &Value) -> Vec<AdapterItem> {
    let mut items = Vec::new();
    let Some(records) = page_resp["result"]["records"].as_array() else {
        return items;
    };
    for rec in records {
        let url = rec["value"]["url"]
            .as_str()
            .or_else(|| rec["url"].as_str())
            .unwrap_or("")
            .to_owned();
        let title = rec["value"]["metadata"]["title"]
            .as_str()
            .or_else(|| rec["value"]["title"].as_str())
            .map(str::to_owned);
        let main_text = rec["value"]["text"]
            .as_str()
            .or_else(|| rec["value"]["markdown"].as_str())
            .or_else(|| rec["value"]["main_text"].as_str())
            .map(str::to_owned);
        let bytes = main_text.as_deref().map_or(0, str::len) as u64;
        if !url.is_empty() {
            items.push(AdapterItem {
                url,
                status: 200,
                title,
                main_text,
                bytes,
            });
        }
    }
    items
}

/// Executes one real `goodfetch-collie` competitive trial (single-page extraction
/// or pinned-Chrome browser page-load with `A6`/`A7` settings).
fn execute_collie_trial(spec: &AdapterTrialSpec) -> AdapterTrialOutput {
    let started = Instant::now();
    match execute_collie_inner(spec) {
        Ok(mut out) => {
            out.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            out
        }
        Err(err) => AdapterTrialOutput {
            ok: false,
            error: Some(err.to_string()),
            pages_fetched: 0,
            items: Vec::new(),
            browser_launched: spec.render_js,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            collie_actions: None,
        },
    }
}

fn execute_collie_inner(spec: &AdapterTrialSpec) -> Result<AdapterTrialOutput, MicroError> {
    let pg_addr: SocketAddr = spec.proving_ground_addr.parse().map_err(|err| {
        MicroError::InvalidArgument(format!("invalid proving_ground_addr: {err}"))
    })?;
    let cfg = collie_settings_for_axis(spec.guarantee_axis);

    if spec.scenario == "collie" {
        return collie_actions::execute_collie_actions_trial(spec, pg_addr, cfg.ablation_row);
    }

    if spec.scenario == "browser" {
        let browsers_env = std::env::var_os("GOODFETCH_BROWSERS_PATH")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from);
        let gf_home = std::env::var_os("GOODFETCH_HOME")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from);
        let default_home = std::env::var_os("HOME").map(|h| {
            let cache = std::path::PathBuf::from(&h)
                .join(".cache")
                .join("goodfetch");
            if cache.join("chrome-for-testing").is_dir() {
                cache
            } else {
                std::path::PathBuf::from(h)
                    .join(".local")
                    .join("share")
                    .join("goodfetch")
            }
        });
        let browsers_root = locate_pinned_chrome_cache(
            browsers_env.as_deref(),
            gf_home.as_deref(),
            default_home.as_deref(),
        )
        .map_err(|msg| MicroError::WorkerFailed {
            brick: "compare/collie/browser".to_owned(),
            detail: msg,
        })?;
        let page = if spec.seed_url.ends_with("/ads") {
            ColliePage::Ads
        } else {
            ColliePage::Plain
        };
        let worker = run_collie_worker(cfg.ablation_row, page, pg_addr, &browsers_root)?;
        return Ok(AdapterTrialOutput {
            ok: worker.verified_results >= 1,
            error: None,
            pages_fetched: worker.verified_results,
            items: vec![AdapterItem {
                url: format!("http://{PAGE_LOAD_HOST}:{}{}", pg_addr.port(), page.path()),
                status: 200,
                title: None,
                main_text: None,
                bytes: worker.bytes_transferred,
            }],
            browser_launched: true,
            elapsed_ms: worker.wall_ms,
            collie_actions: None,
        });
    }

    // Verify real Collie engine composition & handshake, then perform single-page extraction.
    verify_collie_engine_handshake()?;
    let pg = ProvingGroundHandle::connect(pg_addr);
    let parsed_seed = Url::parse(&spec.seed_url)
        .map_err(|err| MicroError::InvalidArgument(format!("invalid seed_url: {err}")))?;
    let host = parsed_seed.host_str().unwrap_or("article.localhost");
    let port = pg_addr.port();

    let mut items = Vec::new();
    for idx in 1..=spec.expected_pages.max(1) {
        let path = format!("/sites/{}/{idx}", spec.expected_pages.max(1));
        let url = format!("http://{host}:{port}{path}");
        let (status, body) = pg.http_get(Some(host), &path)?;
        if status == 200 {
            let html = String::from_utf8_lossy(&body);
            let main_text = extract_main_text(&html, &url);
            let title = extract_html_title(&html);
            items.push(AdapterItem {
                url,
                status: 200,
                title,
                main_text: Some(main_text),
                bytes: body.len() as u64,
            });
        }
    }

    Ok(AdapterTrialOutput {
        ok: items.len() as u64 >= spec.expected_pages,
        error: None,
        pages_fetched: items.len() as u64,
        items,
        browser_launched: false,
        elapsed_ms: 0.0,
        collie_actions: None,
    })
}

fn verify_collie_engine_handshake() -> Result<(), MicroError> {
    let label = "compare/collie/handshake";
    let home = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp home for Collie engine handshake".to_owned(),
        source,
    })?;
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_collie::composition();
    let metrics = Metrics::default();
    let work = metrics.counted_work().clone();
    let engine = Engine::new(identity, &composition)
        .map(|e| e.with_metrics(metrics))
        .map_err(|err| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("Collie Engine::new failed: {err}"),
        })?;
    let deps = Dependencies {
        environment: BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(home.path().to_owned()),
        clock: Clock::system(),
        entropy: Entropy::seeded(4174),
        blocking: BlockingPolicy::Threads,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions {
            work: work.clone(),
            ..RunStateOptions::default()
        },
        politeness: PolitenessOptions {
            work,
            ..PolitenessOptions::default()
        },
    };

    let runtime = build_runtime(label, 1, 1)?;
    runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let mut server_set = JoinSet::new();
        server_set
            .spawn(async move { engine.run_attached(Network::InMemory(network), deps).await });
        let (reader, mut writer) = dialer
            .connect()
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: label.to_owned(),
                detail: format!("dialing Collie engine failed: {err}"),
            })?
            .split();
        let mut lines = BufReader::new(reader).lines();
        let hello = rpc_call(
            &mut lines,
            &mut writer,
            1,
            "hello",
            &json!({
                "protocol_version": PROTOCOL_VERSION.to_string(),
                "surface": "rust",
                "needs": "collie",
                "product_version": "0.0.0",
            }),
            label,
        )
        .await?;
        check_rpc_ok(&hello, "hello", label)?;
        let _ = writer.shutdown().await;
        drop(dialer);
        let _ = server_set.join_next().await;
        Ok(())
    })
}

fn extract_main_text(html: &str, url: &str) -> String {
    let request = FormatsRequest {
        text: Some(Asked),
        ..Default::default()
    };
    let extractor = Chosen {
        built_in: BuiltIn::DomSmoothie,
        attempts: Attempts::Retry,
    }
    .extractor();
    let context = Context {
        clean_up: None,
        extractor,
        work: CountedWork::default(),
    };
    let document = Document {
        html,
        url,
        base_url: url,
        serialization: Serialization::Served,
    };
    formats(&document, &request, &context)
        .text
        .unwrap_or_default()
}

#[expect(
    clippy::disallowed_methods,
    reason = "reads decoded HTML <title> via CountedWork::parse_html for extraction oracle matching"
)]
fn extract_html_title(html: &str) -> Option<String> {
    let work = CountedWork::default();
    let doc = work.parse_html(Row::PageParses, html);
    let matcher = work.literal_selector(Row::PageSelectorCompilations, "title");
    let raw = doc.select_matcher(&matcher).text();
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    (!collapsed.is_empty()).then_some(collapsed)
}

/// Ensures `AD_HOSTS` stays referenced by Collie page-load checks.
#[must_use]
pub const fn collie_ad_hosts() -> &'static [&'static str; 6] {
    &AD_HOSTS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_foxhound_crawl_omits_extraction_formats_when_not_reading_dataset() {
        let runtime = build_runtime("foxhound-rpc-test", 2, 1).expect("runtime");
        runtime.block_on(async {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (srv_r, mut srv_w) = tokio::io::split(server_io);
            let mut srv_set = JoinSet::new();
            srv_set.spawn(async move {
                let mut lines = BufReader::new(srv_r).lines();
                let mut seen_formats = None;
                while let Ok(Some(line)) = lines.next_line().await {
                    let msg: Value = serde_json::from_str(&line).expect("valid JSON-RPC");
                    let id = msg["id"].clone();
                    let method = msg["method"].as_str().expect("method");
                    if method == "crawl.start" {
                        seen_formats = Some(msg["params"]["extraction"]["formats"].clone());
                    }
                    let result = match method {
                        "run.finish" => json!({
                            "lifecycle": "finished",
                            "requests": { "succeeded": 5 },
                            "usage": { "browser_time": 420 },
                        }),
                        _ => json!({}),
                    };
                    let reply = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                    srv_w
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .expect("write reply");
                    srv_w.flush().await.expect("flush reply");
                }
                seen_formats
            });

            let (cli_r, cli_w) = tokio::io::split(client_io);
            let outcome = drive_foxhound_crawl(
                cli_r,
                cli_w,
                "http://rendered.localhost:8080/sites/5/1",
                &json!({}),
                false,
                5,
                "test/foxhound-rpc",
            )
            .await
            .expect("drive_foxhound_crawl succeeds");
            assert_eq!(outcome.succeeded, 5);
            assert_eq!(outcome.report_browser_time_ms, 420);

            let seen_formats = srv_set
                .join_next()
                .await
                .expect("server joined")
                .expect("server task ok")
                .expect("crawl.start seen");
            assert_eq!(
                seen_formats,
                json!({}),
                "non-extraction crawls must send empty formats object to skip unrequested Readability"
            );
        });
    }

    #[test]
    fn drive_foxhound_crawl_defaults_missing_requests_to_zero_not_browser_launched() {
        let runtime = build_runtime("foxhound-rpc-absent-requests", 2, 1).expect("runtime");
        runtime.block_on(async {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (srv_r, mut srv_w) = tokio::io::split(server_io);
            let mut srv_set = JoinSet::new();
            srv_set.spawn(async move {
                let mut lines = BufReader::new(srv_r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let msg: Value = serde_json::from_str(&line).expect("valid JSON-RPC");
                    let id = msg["id"].clone();
                    let method = msg["method"].as_str().expect("method");
                    let result = match method {
                        "run.finish" => json!({ "lifecycle": "finished" }),
                        _ => json!({}),
                    };
                    let reply = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                    srv_w
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .expect("write reply");
                    srv_w.flush().await.expect("flush reply");
                }
            });

            let (cli_r, cli_w) = tokio::io::split(client_io);
            let outcome = drive_foxhound_crawl(
                cli_r,
                cli_w,
                "http://rendered.localhost:8080/sites/5/1",
                &json!({}),
                false,
                5,
                "test/foxhound-rpc-absent",
            )
            .await
            .expect("drive_foxhound_crawl succeeds");
            assert_eq!(outcome.succeeded, 0);
            assert_eq!(outcome.report_browser_time_ms, 0);
            assert!(
                !attached_browser_launched(
                    "browser",
                    outcome.succeeded,
                    outcome.report_browser_time_ms
                ),
                "finished crawl with absent requests must never report browser_launched = true"
            );

            let _ = srv_set.join_next().await;
        });
    }

    fn write_browser_entry(entry_dir: &Path, build: &str, rel_exe: &str, with_entry_json: bool) {
        let exe = entry_dir.join("files").join(rel_exe);
        std::fs::create_dir_all(exe.parent().expect("parent")).expect("mkdirs");
        std::fs::write(&exe, b"stub").expect("write exe");
        if with_entry_json {
            let entry = json!({
                "format_version": "0.1",
                "artifact": {
                    "kind": "browser",
                    "name": "chrome-for-testing",
                    "build": build,
                },
                "digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
                "installed_at": "2026-01-05T09:00:00Z",
                "used_at": "2026-01-05T09:00:00Z",
            });
            std::fs::write(entry_dir.join("entry.json"), entry.to_string()).expect("write entry");
        }
    }

    #[test]
    fn resolve_foxhound_browsers_path_enforces_canonical_pinned_layout() {
        let Some(rel_exe) = Platform::current()
            .build_platform()
            .and_then(BuildPlatform::chrome_for_testing_executable)
        else {
            return;
        };
        let pinned_build = goodfetch_test_support::CHROME_FOR_TESTING_BUILD;
        let tmp = TempDir::new().expect("tempdir");

        // Canonical ADR 0098 layout: <cache>/browsers/browser/chrome-for-testing/<PINNED_BUILD>/{entry.json,files/<exe>}.
        let cache_home = tmp.path().join("cache-goodfetch");
        let canonical_root = cache_home.join("browsers");
        let cft =
            |root: &Path, build: &str| root.join("browser").join("chrome-for-testing").join(build);
        write_browser_entry(
            &cft(&canonical_root, pinned_build),
            pinned_build,
            rel_exe,
            true,
        );
        let fallback = std::slice::from_ref(&cache_home);
        assert_eq!(
            resolve_foxhound_browsers_path(None, None, fallback).expect("canonical cache layout"),
            canonical_root
        );

        // Flat layout (<root>/chrome-for-testing/...) MUST be rejected and never shadow valid fallback.
        let flat_root = tmp.path().join("flat-browsers");
        write_browser_entry(
            &flat_root.join("chrome-for-testing").join(pinned_build),
            pinned_build,
            rel_exe,
            true,
        );
        assert!(resolve_foxhound_browsers_path(Some(&flat_root), None, &[]).is_err());
        assert_eq!(
            resolve_foxhound_browsers_path(Some(&flat_root), None, fallback)
                .expect("falls back past flat layout"),
            canonical_root
        );

        // Missing entry.json MUST be rejected.
        let no_entry_root = tmp.path().join("missing-entry-json");
        write_browser_entry(
            &cft(&no_entry_root, pinned_build),
            pinned_build,
            rel_exe,
            false,
        );
        assert!(resolve_foxhound_browsers_path(Some(&no_entry_root), None, &[]).is_err());

        // Stale Chrome build MUST NOT match or shadow a valid pinned build in a later fallback.
        let stale_root = tmp.path().join("stale-browsers");
        write_browser_entry(&cft(&stale_root, "99.0.0.1"), "99.0.0.1", rel_exe, true);
        assert!(resolve_foxhound_browsers_path(Some(&stale_root), None, &[]).is_err());
        assert_eq!(
            resolve_foxhound_browsers_path(Some(&stale_root), None, fallback)
                .expect("stale explicit must not shadow valid fallback"),
            canonical_root
        );

        // Passing `<parent>/browser` normalizes back to `<parent>` and takes precedence over fallback.
        let explicit_parent = tmp.path().join("explicit-parent");
        write_browser_entry(
            &cft(&explicit_parent, pinned_build),
            pinned_build,
            rel_exe,
            true,
        );
        assert_eq!(
            resolve_foxhound_browsers_path(Some(&explicit_parent.join("browser")), None, fallback)
                .expect("normalizes <parent>/browser back to <parent>"),
            explicit_parent
        );

        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&empty).expect("mkdir empty");
        assert!(resolve_foxhound_browsers_path(Some(&empty), None, &[]).is_err());
    }

    #[test]
    fn browser_launched_telemetry_matches_linked_and_attached_contracts() {
        let empty = CountedWork::default();
        assert!(!linked_browser_launched(&empty, 0));
        assert!(linked_browser_launched(&empty, 15));

        let with_ctx = CountedWork::default();
        with_ctx.count(Row::ContextsCreated);
        assert!(linked_browser_launched(&with_ctx, 0));

        let with_open = CountedWork::default();
        with_open.count(Row::PageOpeningCommands);
        assert!(linked_browser_launched(&with_open, 0));

        assert!(!attached_browser_launched("http", 5, 0));
        assert!(attached_browser_launched("http", 5, 10));
        assert!(attached_browser_launched("browser", 5, 0));
        assert!(!attached_browser_launched("browser", 0, 0));
    }

    #[test]
    fn linked_error_path_preserves_browser_launched_from_counted_work() {
        let runtime = build_runtime("foxhound-linked-err-test", 2, 1).expect("runtime");
        runtime.block_on(async {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (srv_r, mut srv_w) = tokio::io::split(server_io);
            let mut srv_set = JoinSet::new();
            srv_set.spawn(async move {
                let mut lines = BufReader::new(srv_r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let msg: Value = serde_json::from_str(&line).expect("valid JSON-RPC");
                    let id = msg["id"].clone();
                    let method = msg["method"].as_str().expect("method");
                    let result = match method {
                        "run.finish" => json!({ "lifecycle": "failed" }),
                        _ => json!({}),
                    };
                    let reply = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                    srv_w
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .expect("write reply");
                    srv_w.flush().await.expect("flush reply");
                }
            });

            let (cli_r, cli_w) = tokio::io::split(client_io);
            let err_res = drive_foxhound_crawl(
                cli_r,
                cli_w,
                "http://rendered.localhost:8080/sites/5/1",
                &json!({}),
                false,
                5,
                "test/foxhound-linked-err",
            )
            .await;
            assert!(err_res.is_err());

            let launched_work = CountedWork::default();
            launched_work.count(Row::ContextsCreated);
            let failed_with_browser = finalize_linked_crawl_result(err_res, &launched_work)
                .map(|_| unreachable!("error expected"));
            let out = trial_output_from_result(failed_with_browser, 12.5);
            assert!(!out.ok);
            assert!(out.error.is_some());
            assert!(
                out.browser_launched,
                "linked error path must preserve browser_launched when browser contexts were created before failure"
            );

            let empty_work = CountedWork::default();
            let failed_without_browser = finalize_linked_crawl_result(
                Err(MicroError::WorkerFailed {
                    brick: "test/no-browser".to_owned(),
                    detail: "failed before launch".to_owned(),
                }),
                &empty_work,
            )
            .map(|_| unreachable!("error expected"));
            let out_no_browser = trial_output_from_result(failed_without_browser, 3.0);
            assert!(!out_no_browser.ok);
            assert!(!out_no_browser.browser_launched);

            let _ = srv_set.join_next().await;
        });
    }
}
