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

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead, Write as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Instant;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::browser_cache::{CacheLocation, Platform};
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
    AD_HOSTS, ColliePage, CollieRow, GUARD_PENDING_TICKET, PAGE_LOAD_HOST,
    locate_pinned_chrome_cache, run_collie_worker, run_in_memory_engine,
};
use crate::ablation::{check_rpc_ok, rpc_call};
use crate::adapter::{
    AdapterItem, AdapterTrialOutput, AdapterTrialSpec, WARM_PROTOCOL_VERSION, WarmMessageIn,
    WarmMessageOut,
};
use crate::bricks::build_runtime;
use crate::competitor::GuaranteeAxis;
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

/// Resolved Collie scenario settings proving fixes `A6`-`A7`.
#[derive(Clone, Debug, PartialEq)]
pub struct CollieScenarioSettings {
    /// Guarantee axis (`default` or `matched`).
    pub guarantee_axis: GuaranteeAxis,
    /// Ablation row backing this configuration (`Row0` for `Matched`, `Default` for `Default`).
    pub ablation_row: CollieRow,
    /// Guard off tracking status (`Pending(#2440)` until `#2440` lands).
    pub guard_status: &'static str,
    /// Resolved settings map verifying all 4 active controls are off in `Matched`.
    pub resolved_settings: BTreeMap<String, Value>,
}

/// Builds canonical Collie settings fixing `A6` and `A7` (all 4 controls off in `Matched`,
/// `Guard: off` tracked via `#2440`).
#[must_use]
pub fn collie_settings_for_axis(guarantee_axis: GuaranteeAxis) -> CollieScenarioSettings {
    let ablation_row = match guarantee_axis {
        GuaranteeAxis::Matched => CollieRow::Row0,
        GuaranteeAxis::Default => CollieRow::Default,
    };
    CollieScenarioSettings {
        guarantee_axis,
        ablation_row,
        guard_status: GUARD_PENDING_TICKET,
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

/// Executes one real `goodfetch-foxhound` crawl trial against the local Proving ground.
fn execute_foxhound_trial(spec: &AdapterTrialSpec) -> AdapterTrialOutput {
    let started = Instant::now();
    match execute_foxhound_inner(spec) {
        Ok(mut out) => {
            out.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            out
        }
        Err(err) => AdapterTrialOutput {
            ok: false,
            error: Some(err.to_string()),
            pages_fetched: 0,
            items: Vec::new(),
            browser_launched: false,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        },
    }
}

fn execute_foxhound_inner(spec: &AdapterTrialSpec) -> Result<AdapterTrialOutput, MicroError> {
    let pg_addr: SocketAddr = spec.proving_ground_addr.parse().map_err(|err| {
        MicroError::InvalidArgument(format!("invalid proving_ground_addr: {err}"))
    })?;
    let parsed_seed = Url::parse(&spec.seed_url)
        .map_err(|err| MicroError::InvalidArgument(format!("invalid seed_url: {err}")))?;
    let seed_host = parsed_seed.host_str().unwrap_or("realistic.localhost");

    let hosts = collect_scenario_hosts(&spec.scenario, seed_host, spec.expected_pages);
    let transport = match spec.extra.get("transport").and_then(Value::as_str) {
        Some("attached") => EngineTransportMode::Attached,
        _ => EngineTransportMode::Linked,
    };
    let cfg = foxhound_settings_for_scenario(
        &spec.scenario,
        spec.guarantee_axis,
        &pg_addr.ip().to_string(),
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
    })
}

/// Locates the Browser cache root containing a pinned Chrome for Testing build
/// for Foxhound's `rendered` scenario.
///
/// Checks explicit `browsers_path` (`GOODFETCH_BROWSERS_PATH`),
/// `$GOODFETCH_HOME/browsers`, and user cache/data roots, recognizing both the
/// canonical ADR 0098 `<root>/browser/chrome-for-testing/<ver>/files/<exe>`
/// layout and the flat `<root>/chrome-for-testing/<ver>/files/<exe>` layout.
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
        if cache_has_chrome_for_testing(root, rel_exe) {
            return Ok(root.clone());
        }
    }
    Err(format!(
        "pinned Chrome for Testing not found in {candidates:?}; run `foxhound browser install`"
    ))
}

fn cache_has_chrome_for_testing(root: &Path, rel_exe: &str) -> bool {
    for cft_dir in [
        root.join("browser").join("chrome-for-testing"),
        root.join("chrome-for-testing"),
    ] {
        if let Ok(entries) = std::fs::read_dir(&cft_dir)
            && entries
                .flatten()
                .any(|entry| entry.path().join("files").join(rel_exe).is_file())
        {
            return true;
        }
    }
    false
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
) -> Result<FoxhoundCrawlOutcome, MicroError> {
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

    let mut outcome = run_in_memory_engine(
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
    )?;
    outcome.browser_launched = linked_browser_launched(&work, outcome.report_browser_time_ms);
    Ok(outcome)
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
        .unwrap_or(1);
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
        },
    }
}

fn execute_collie_inner(spec: &AdapterTrialSpec) -> Result<AdapterTrialOutput, MicroError> {
    let pg_addr: SocketAddr = spec.proving_ground_addr.parse().map_err(|err| {
        MicroError::InvalidArgument(format!("invalid proving_ground_addr: {err}"))
    })?;
    let cfg = collie_settings_for_axis(spec.guarantee_axis);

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
    fn resolve_foxhound_browsers_path_finds_nested_and_flat_layouts_with_precedence() {
        let Some(build_platform) = Platform::current().build_platform() else {
            return;
        };
        let Some(rel_exe) = build_platform.chrome_for_testing_executable() else {
            return;
        };
        let tmp = TempDir::new().expect("tempdir");

        // Canonical ADR 0098 layout: <cache>/browsers/browser/chrome-for-testing/<ver>/files/<exe>.
        let cache_home = tmp.path().join("cache-goodfetch");
        let nested_root = cache_home.join("browsers");
        let nested_exe = nested_root
            .join("browser")
            .join("chrome-for-testing")
            .join("156.0.8078.4")
            .join("files")
            .join(rel_exe);
        std::fs::create_dir_all(nested_exe.parent().expect("parent")).expect("mkdirs");
        std::fs::write(&nested_exe, b"stub").expect("write");
        assert_eq!(
            resolve_foxhound_browsers_path(None, None, std::slice::from_ref(&cache_home))
                .expect("nested cache layout"),
            nested_root
        );

        // Flat layout: <explicit>/chrome-for-testing/<ver>/files/<exe> takes precedence when explicit.
        let explicit_root = tmp.path().join("explicit-browsers");
        let flat_exe = explicit_root
            .join("chrome-for-testing")
            .join("156.0.8078.4")
            .join("files")
            .join(rel_exe);
        std::fs::create_dir_all(flat_exe.parent().expect("parent")).expect("mkdirs");
        std::fs::write(&flat_exe, b"stub").expect("write");
        assert_eq!(
            resolve_foxhound_browsers_path(Some(&explicit_root), None, &[cache_home])
                .expect("explicit overrides fallback"),
            explicit_root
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
}
