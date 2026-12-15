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
mod w8_antibot;

use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, Write as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::formats::USER_CONFIGURATION;
use goodfetch_protocol::settings::{BROWSERS_PATH_VARIABLE, DEPLOYMENT_PREFIX, HOME_VARIABLE};
use goodfetch_test_support::CountingVfs;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader,
};
use tokio::task::JoinSet;
use url::Url;

use crate::ablation::collie::{
    AD_HOSTS, ColliePage, CollieRow, PAGE_LOAD_HOST, drive_collie_jsonrpc,
    run_collie_worker_with_site_ip,
};
use crate::ablation::{check_rpc_ok, rpc_call};
use crate::adapter::{
    AdapterItem, AdapterTrialOutput, AdapterTrialSpec, DeliveryTiming, WARM_PROTOCOL_VERSION,
    WarmMessageIn, WarmMessageOut,
};
use crate::bricks::build_runtime;
use crate::chrome::{
    EXPECTED_CHROME_VERSION_SPEC_KEY, default_cache_fallback_roots,
    resolve_pinned_chrome_cache_and_executable, verify_first_party_chrome_version,
};
use crate::competitor::GuaranteeAxis;
use crate::network::SharedFixtureDnsResolver;
use crate::schema::MicroError;
use crate::types::{
    BrowserCacheVerifyMode, BrowserLifetimeScope, BrowserOpeningMetrics, LendingIsolationEvidence,
    Metric, MissingReason, PageCacheMode, ProcessStartIdentity, RenderedIdentityEffectiveSettings,
    RenderedIdentityProfile, RenderedLifetimeEvidence, RenderedPageEvidence, SandboxCondition,
    SessionReuseScope, SessionRotationSettings, ViewportSize,
};
use crate::witness::raw_visit::RawOutcomesDrainState;
use crate::witness::rendered::{
    DEFAULT_RENDERED_ACCOUNT, DEFAULT_RENDERED_VIEWPORT, build_rendered_identity_settings,
    read_process_bytes_read, read_process_cpu_seconds, read_process_start_identity,
};
use crate::witness::snapshot::{DATASET_PAGE_MAX_LIMIT, ExtractionFormat, SnapshotDrainState};

/// Returns the host core count used to size the Foxhound first-party adapter's
/// Tokio worker and blocking thread pools, matching host parallelism instead of
/// throttling to a hardcoded 2-worker runtime.
#[must_use]
pub fn foxhound_tokio_worker_threads() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
}

fn build_foxhound_runtime(label: &str) -> Result<tokio::runtime::Runtime, MicroError> {
    let workers = foxhound_tokio_worker_threads();
    build_runtime(label, workers, workers)
}

fn run_host_sized_in_memory_engine<T, F, Fut>(
    engine: Engine,
    deps: Dependencies,
    label: &str,
    dial_context: &str,
    drive: F,
) -> Result<T, MicroError>
where
    F: FnOnce(transport::ConnectionReader, transport::ConnectionWriter) -> Fut,
    Fut: std::future::Future<Output = Result<T, MicroError>>,
{
    build_foxhound_runtime(label)?.block_on(async move {
        let (network, dialer) = transport::in_memory();
        let mut server = JoinSet::new();
        server.spawn(async move { engine.run_attached(Network::InMemory(network), deps).await });
        let conn = dialer
            .connect()
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: label.to_owned(),
                detail: format!("{dial_context}: {err}"),
            })?;
        let (reader, writer) = conn.split();
        let outcome = drive(reader, writer).await;
        drop(dialer);
        let _ = server.join_next().await;
        outcome
    })
}

fn build_linked_collie_engine(
    label: &str,
) -> Result<(Engine, CountedWork, CountingVfs), MicroError> {
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_collie::composition();
    let metrics = Metrics::default();
    let work = metrics.counted_work().clone();
    let vfs = CountingVfs::register();
    let engine = Engine::new(identity, &composition)
        .map(|e| e.with_metrics(metrics))
        .map_err(|err| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("Collie Engine::new failed: {err}"),
        })?;
    Ok((engine, work, vfs))
}

fn build_linked_engine_deps(
    home_dir: &Path,
    browsers_path: Option<&Path>,
    vfs: &CountingVfs,
    work: &CountedWork,
    entropy_seed: u64,
) -> Dependencies {
    let mut env = BTreeMap::new();
    if let Some(root) = browsers_path {
        env.insert(
            OsString::from(BROWSERS_PATH_VARIABLE),
            root.as_os_str().to_os_string(),
        );
    }
    Dependencies {
        environment: env,
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(home_dir.to_owned())
            .with_browsers_path(browsers_path.map(Path::to_path_buf)),
        clock: Clock::system(),
        entropy: Entropy::seeded(entropy_seed),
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
    }
}

pub(super) async fn open_collie_run_page<R, W>(
    reader: R,
    writer: &mut W,
    run_id: &str,
    settings: &Value,
    label: &str,
) -> Result<(tokio::io::Lines<BufReader<R>>, u64, String), MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = BufReader::new(reader).lines();
    let mut next_id = 1_u64;

    let hello = rpc_call(
        &mut lines,
        writer,
        next_id,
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
    next_id += 1;
    check_rpc_ok(&hello, "hello", label)?;

    let started = rpc_call(
        &mut lines,
        writer,
        next_id,
        "run.start",
        &json!({ "run_id": run_id, "settings": settings }),
        label,
    )
    .await?;
    next_id += 1;
    check_rpc_ok(&started, "run.start", label)?;

    let opened = rpc_call(
        &mut lines,
        writer,
        next_id,
        "run.new_page",
        &json!({ "run_id": run_id, "settings": {} }),
        label,
    )
    .await?;
    next_id += 1;
    check_rpc_ok(&opened, "run.new_page", label)?;
    let page_id = opened["result"]["page_id"]
        .as_str()
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("run.new_page returned no page_id: {opened}"),
        })?
        .to_owned();

    Ok((lines, next_id, page_id))
}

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
    /// `fetch.tier` (`"browser"` for `rendered`, `"auto"` for `auto` and `handled` Default, `"http"` for static HTTP scenarios and `handled` Matched, fixing `A3` handled Chrome launch).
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

fn foxhound_scenario_profile(
    scenario: &str,
    guarantee_axis: GuaranteeAxis,
) -> (&'static str, &'static str, bool, &'static str, bool, bool) {
    match (scenario, guarantee_axis) {
        // A4, #4723 & #4777: `auto` (both axes) and `handled` Default honor real
        // `"auto"` fetch-tier selection; `auto` Matched uses `durability = "off"` + aligned TLS.
        ("auto", GuaranteeAxis::Matched) => ("auto", "off", false, "run", true, false),
        ("auto" | "handled", GuaranteeAxis::Default) => {
            ("auto", "batch", true, "shared", false, false)
        }
        // A2 fix: `polite` respects robots.txt and run-private politeness pacing.
        ("polite", GuaranteeAxis::Matched) => ("http", "off", true, "run", false, false),
        // A5 fix: `extraction` aligns storage (`durability = "off"` in Matched) and extracts content.
        ("extraction", GuaranteeAxis::Matched) => ("http", "off", false, "run", false, true),
        ("extraction", GuaranteeAxis::Default) => ("http", "batch", true, "shared", false, true),
        // M1 #2183 & #4675: `rendered` and `w8-antibot` force the browser tier on both axes.
        ("rendered" | "w8-antibot" | "w8", GuaranteeAxis::Matched) => {
            ("browser", "off", false, "run", false, false)
        }
        ("rendered" | "w8-antibot" | "w8", GuaranteeAxis::Default) => {
            ("browser", "batch", true, "shared", false, false)
        }
        // A1 (`raw`) & A3/#4777 (`handled` Matched): HTTP-only tier with `durability = "off"` and zero Chrome on static HTML.
        (_, GuaranteeAxis::Matched) => ("http", "off", false, "run", false, false),
        // General Default: `durability = "batch"` (never `full`) and default switches.
        (_, GuaranteeAxis::Default) => ("http", "batch", true, "shared", false, false),
    }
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
        foxhound_scenario_profile(scenario, guarantee_axis);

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
    let filter_lists_on = defaults_on;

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
    if scenario == "handled" && matched {
        // #4777: HTTP-only work in Matched `handled` must never launch a browser wall probe.
        settings_obj.insert("consent".to_owned(), json!({ "handling": "off" }));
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
        json!({ "records": defaults_on || extraction || matches!(scenario, "handled" | "rendered") }),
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

/// Verifies that a Foxhound `GuaranteeAxis::Default` settings object preserves
/// every normal-work control intact while permitting ONLY the declared pacing
/// override (`politeness.domain.delay` and `politeness.domain.concurrency`,
/// `#4790`).
///
/// # Errors
///
/// Returns every weakened non-pacing control or undeclared pacing drift found.
pub fn validate_foxhound_default_settings_preserve_normal_work(
    settings: &Value,
    expected_override: &crate::types::DefaultPacingOverride,
) -> Result<(), Vec<String>> {
    let mut violations = Vec::new();
    if !expected_override.normal_work_preserved
        || !expected_override.weakened_non_pacing_controls.is_empty()
    {
        violations.push(format!(
            "Default pacing override declares weakened non-pacing controls: {:?}",
            expected_override.weakened_non_pacing_controls
        ));
    }

    if settings
        .pointer("/run_state/durability")
        .and_then(Value::as_str)
        != Some("batch")
    {
        violations.push(format!(
            "Default must preserve normal run_state.durability=`batch`, found {:?}",
            settings.pointer("/run_state/durability")
        ));
    }
    if settings
        .pointer("/site_preferences/respect_robots_txt")
        .and_then(Value::as_bool)
        != Some(true)
    {
        violations.push(format!(
            "Default must preserve site_preferences.respect_robots_txt=true, found {:?}",
            settings.pointer("/site_preferences/respect_robots_txt")
        ));
    }
    if settings
        .pointer("/politeness/sharing")
        .and_then(Value::as_str)
        != Some("shared")
    {
        violations.push(format!(
            "Default must preserve politeness.sharing=`shared`, found {:?}",
            settings.pointer("/politeness/sharing")
        ));
    }
    for (ptr, label) in [
        ("/fetch/block_classification", "fetch.block_classification"),
        ("/frontier/learning", "frontier.learning"),
        ("/provenance/log", "provenance.log"),
        ("/dataset/records", "dataset.records"),
        ("/filter_lists/ads", "filter_lists.ads"),
        ("/filter_lists/trackers", "filter_lists.trackers"),
        ("/filter_lists/annoyances", "filter_lists.annoyances"),
    ] {
        if settings.pointer(ptr).and_then(Value::as_bool) != Some(true) {
            violations.push(format!(
                "Default must preserve normal work control `{label}` = true, found {:?}",
                settings.pointer(ptr)
            ));
        }
    }

    if let Some(delay) = expected_override.declared_delay_ms
        && settings
            .pointer("/politeness/domain/delay")
            .and_then(Value::as_u64)
            != Some(delay)
    {
        violations.push(format!(
            "Default politeness.domain.delay {:?} does not match declared override {delay}",
            settings.pointer("/politeness/domain/delay")
        ));
    }
    if let Some(conc) = expected_override.declared_domain_concurrency
        && settings
            .pointer("/politeness/domain/concurrency")
            .and_then(Value::as_u64)
            != Some(u64::from(conc))
    {
        violations.push(format!(
            "Default politeness.domain.concurrency {:?} does not match declared override {conc}",
            settings.pointer("/politeness/domain/concurrency")
        ));
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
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
/// In `--warm` mode, maintains one persistent Foxhound engine (Linked in-memory
/// server or Attached child process) across consecutive `run` requests rather
/// than spawning a fresh engine per job (`#4778`).
///
/// # Errors
///
/// Returns [`MicroError`] on I/O or JSON framing failure.
pub fn run_foxhound_competitor_cli(
    spec_path: Option<&Path>,
    out_path: Option<&Path>,
    warm: bool,
) -> Result<(), MicroError> {
    if warm {
        let mut runner = FoxhoundWarmRunner::new();
        return run_competitor_loop(spec_path, out_path, true, |spec| runner.run_trial(spec));
    }
    run_competitor_loop(spec_path, out_path, false, execute_foxhound_trial)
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
    mut executor: F,
) -> Result<(), MicroError>
where
    F: FnMut(&AdapterTrialSpec) -> AdapterTrialOutput,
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
                    write_ndjson_stdout(&WarmMessageOut::Done {
                        id,
                        result: Box::new(result),
                    })?;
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
            if let Some(timing) = out.delivery_timing.as_mut() {
                timing.close_completed_ms = elapsed_ms;
            }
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
            delivery_timing: Some(DeliveryTiming::from_milestones(None, None, elapsed_ms, 0)),
            handler_calls: None,
            handled_mode: None,
            rendered_lifetime: None,
            container_pod: None,
        },
    }
}

thread_local! {
    static ENGINE_INSTANCE_SEQ: Cell<u64> = const { Cell::new(0) };
}

fn next_engine_instance_id(prefix: &str) -> String {
    let seq = ENGINE_INSTANCE_SEQ.with(|cell| {
        let next = cell.get().saturating_add(1);
        cell.set(next);
        next
    });
    format!("{prefix}-{}-{seq}", std::process::id())
}

fn current_driver_process_identity() -> ProcessStartIdentity {
    let pid = std::process::id();
    read_process_start_identity(pid).unwrap_or(ProcessStartIdentity {
        pid,
        start_time_ticks: None,
        boot_id: None,
    })
}

fn rendered_identity_from_spec(
    spec: &AdapterTrialSpec,
    settings_json: &mut Value,
) -> Result<RenderedIdentityEffectiveSettings, MicroError> {
    let profile = spec
        .extra
        .get("identity_profile")
        .and_then(Value::as_str)
        .and_then(RenderedIdentityProfile::parse)
        .unwrap_or(RenderedIdentityProfile::ActualDefaults);
    let contexts_per_process = spec
        .extra
        .get("contexts_per_process")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());
    let browser_cache_verify = spec
        .extra
        .get("browser_cache_verify")
        .and_then(Value::as_str)
        .and_then(BrowserCacheVerifyMode::parse)
        .unwrap_or(BrowserCacheVerifyMode::Changed);
    let page_reuse = spec
        .extra
        .get("page_reuse")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let spare_page = spec
        .extra
        .get("spare_page")
        .and_then(Value::as_str)
        .unwrap_or("live");
    let require_sandbox = spec
        .extra
        .get("require_sandbox")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let rotation = SessionRotationSettings {
        max_uses: spec
            .extra
            .get("session_max_uses")
            .and_then(Value::as_u64)
            .unwrap_or(SessionRotationSettings::default().max_uses),
        max_age_ms: spec
            .extra
            .get("session_max_age_ms")
            .and_then(Value::as_u64)
            .unwrap_or(SessionRotationSettings::default().max_age_ms),
        max_error_score: spec
            .extra
            .get("session_max_error_score")
            .and_then(Value::as_u64)
            .unwrap_or(SessionRotationSettings::default().max_error_score),
    };

    let effective = build_rendered_identity_settings(
        profile,
        spec.concurrency.max(1),
        contexts_per_process,
        rotation,
        page_reuse,
        spare_page,
        browser_cache_verify,
        require_sandbox,
    )
    .map_err(MicroError::InvalidArgument)?;
    let requested_viewport = requested_viewport_from_spec(spec);
    merge_rendered_identity_settings(settings_json, &effective, requested_viewport);
    Ok(effective)
}

fn requested_viewport_from_spec(spec: &AdapterTrialSpec) -> ViewportSize {
    spec.extra
        .get("viewport")
        .and_then(|vp| {
            let w = u32::try_from(vp.get("width")?.as_u64()?).ok()?;
            let h = u32::try_from(vp.get("height")?.as_u64()?).ok()?;
            if w == 0 || h == 0 {
                return None;
            }
            Some(ViewportSize {
                width: w,
                height: h,
            })
        })
        .unwrap_or(DEFAULT_RENDERED_VIEWPORT)
}

/// A warm engine can reuse its temporary home only while both settings agree.
#[derive(Clone, Copy, PartialEq, Eq)]
struct BrowserHomeSettings {
    sandbox: bool,
    cache_verify: BrowserCacheVerifyMode,
}

impl From<&RenderedIdentityEffectiveSettings> for BrowserHomeSettings {
    fn from(identity: &RenderedIdentityEffectiveSettings) -> Self {
        Self {
            sandbox: identity.security_browser_sandbox,
            cache_verify: identity.browser_cache_verify,
        }
    }
}

fn write_home_browser_config(
    home_dir: &Path,
    settings: BrowserHomeSettings,
) -> Result<(), MicroError> {
    let version = ProductVersion::parse("0.0.0").expect("invariant: literal version");
    let home = Home::new(home_dir.to_owned());
    let files = goodfetch_engine::settings::SettingsFiles::of(&home, &version);
    let path = files.user_configuration();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| MicroError::Io {
            context: format!(
                "creating Goodfetch user configuration dir `{}`",
                parent.display()
            ),
            source,
        })?;
    }
    // As in the settings editor, start a new file with its format version.
    let mut toml = format!("version = \"{}\"\n", USER_CONFIGURATION.version);
    for (setting, value) in [
        (
            &goodfetch_protocol::security::SECURITY_BROWSER_SANDBOX,
            Value::Bool(settings.sandbox),
        ),
        (
            &goodfetch_protocol::browser_cache::VERIFY,
            json!(settings.cache_verify.as_str()),
        ),
    ] {
        toml = goodfetch_engine::settings::set(
            &toml,
            "settings",
            setting.name,
            &value,
            &USER_CONFIGURATION,
            &version,
            setting.arrived_in,
        )
        .map_err(|err| {
            MicroError::InvalidArgument(format!(
                "writing `{}={value}` user configuration failed: {err}",
                setting.name
            ))
        })?;
    }
    std::fs::write(path, toml).map_err(|source| MicroError::Io {
        context: format!("writing Goodfetch user configuration `{}`", path.display()),
        source,
    })
}

fn merge_rendered_identity_settings(
    settings_json: &mut Value,
    effective: &RenderedIdentityEffectiveSettings,
    requested_viewport: ViewportSize,
) {
    let Some(root) = settings_json.as_object_mut() else {
        return;
    };
    let session_concurrency_json = match effective.session_pool_concurrency {
        Some(n) => json!(n),
        None => Value::Null,
    };
    root.insert(
        "session".to_owned(),
        json!({
            "pool": {
                "growth": effective.session_pool_growth,
                "session_concurrency": session_concurrency_json,
                "affinity": effective.session_pool_affinity,
                "max_uses": effective.rotation.max_uses,
                "max_age": effective.rotation.max_age_ms,
                "max_error_score": effective.rotation.max_error_score,
            }
        }),
    );
    root.insert(
        "governor".to_owned(),
        json!({
            "browser": {
                "contexts_per_process": effective.contexts_per_process,
            }
        }),
    );
    if let Some(crawl_obj) = root.get_mut("crawl").and_then(Value::as_object_mut) {
        crawl_obj.insert(
            "handler".to_owned(),
            json!({ "concurrency": effective.concurrent_pages }),
        );
        crawl_obj.insert(
            "browser".to_owned(),
            json!({
                "page_reuse": effective.page_reuse,
                "spare_page": effective.spare_page,
            }),
        );
    }
    let browser_entry = root
        .entry("browser".to_owned())
        .or_insert_with(|| json!({}));
    if let Some(browser_obj) = browser_entry.as_object_mut() {
        browser_obj.insert(
            "viewport".to_owned(),
            json!({
                "width": requested_viewport.width,
                "height": requested_viewport.height,
            }),
        );
    }
}

fn configured_rendered_account_from_spec(spec: &AdapterTrialSpec) -> String {
    // Read ONLY the configured runtime `account` input, never `expected_account`,
    // so mismatches against `expected_account` are caught fail-closed by the witness.
    spec.extra
        .get("account")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_RENDERED_ACCOUNT)
        .to_owned()
}

fn parse_page_cache_mode_value(value: Option<&Value>) -> PageCacheMode {
    match value.and_then(Value::as_str).map(str::trim) {
        Some("cold") => PageCacheMode::Cold,
        Some("warm") => PageCacheMode::Warm,
        _ => PageCacheMode::Unchanged,
    }
}

fn sandbox_condition_from_run_report(report: &Value) -> SandboxCondition {
    let Some(weakened) = report.get("weakened") else {
        return if report.is_object() {
            SandboxCondition::Full
        } else {
            SandboxCondition::Unknown
        };
    };
    let Some(entries) = weakened.as_array() else {
        return SandboxCondition::Unknown;
    };
    let sandbox_disabled = entries.iter().any(|entry| {
        entry.get("key").and_then(Value::as_str) == Some("security.browser_sandbox")
            && entry.get("value").and_then(Value::as_bool) == Some(false)
    });
    if sandbox_disabled {
        SandboxCondition::Disabled
    } else {
        SandboxCondition::Full
    }
}

fn stamp_rendered_page_evidence(
    items: &mut [AdapterItem],
    spec: &AdapterTrialSpec,
    observed_sandbox: &SandboxCondition,
) {
    let account = configured_rendered_account_from_spec(spec);
    for item in items {
        let entry = item
            .rendered_page
            .get_or_insert_with(RenderedPageEvidence::default);
        if entry.account.is_none() {
            entry.account = Some(account.clone());
        }
        // Never stamp viewport from `spec.extra`: preserve only the DOM-observed
        // viewport extracted from `ul.pages[data-rendered-viewport]`.
        entry.sandbox = Some(observed_sandbox.clone());
    }
}

/// Persistent warm Foxhound engine runner keeping one live Linked, Attached,
/// or TypeScript-handled engine alive across consecutive `--warm` jobs (`#4778`).
pub struct FoxhoundWarmRunner {
    driver_process: ProcessStartIdentity,
    run_seq: u64,
    linked: Option<PersistentLinkedFoxhound>,
    attached: Option<PersistentAttachedFoxhound>,
    handled: Option<PersistentWarmHandledNode>,
}

struct PersistentLinkedFoxhound {
    browsers_path: Option<PathBuf>,
    browser_settings: Option<BrowserHomeSettings>,
    _home: TempDir,
    _vfs: CountingVfs,
    work: CountedWork,
    runtime: tokio::runtime::Runtime,
    engine_instance_id: String,
    lines: tokio::io::Lines<BufReader<transport::ConnectionReader>>,
    writer: transport::ConnectionWriter,
    next_rpc_id: u64,
    server: JoinSet<()>,
}

impl PersistentLinkedFoxhound {
    fn open(
        browsers_path: Option<&Path>,
        browser_settings: Option<BrowserHomeSettings>,
        label: &str,
    ) -> Result<(Self, f64, Option<f64>), MicroError> {
        let open_start = Instant::now();
        let cpu_before = read_process_cpu_seconds(std::process::id());
        let home = TempDir::new().map_err(|source| MicroError::Io {
            context: "creating persistent temp home for warm Foxhound engine".to_owned(),
            source,
        })?;
        if let Some(settings) = browser_settings {
            write_home_browser_config(home.path(), settings)?;
        }
        let metrics = Metrics::default();
        let work = metrics.counted_work().clone();
        let vfs = CountingVfs::register();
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
        let deps = build_linked_engine_deps(home.path(), browsers_path, &vfs, &work, 4174);
        let runtime = build_foxhound_runtime(label)?;
        let (lines, writer, next_rpc_id, server) = runtime.block_on(async move {
            let (network, dialer) = transport::in_memory();
            let mut server = JoinSet::new();
            server.spawn(async move {
                let _ = engine.run_attached(Network::InMemory(network), deps).await;
            });
            let conn = dialer
                .connect()
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: label.to_owned(),
                    detail: format!("dialing warm linked Foxhound engine failed: {err}"),
                })?;
            drop(dialer);
            let (reader, mut writer) = conn.split();
            let mut lines = BufReader::new(reader).lines();
            let mut next_rpc_id = 1_u64;
            send_foxhound_hello(&mut lines, &mut writer, &mut next_rpc_id, label).await?;
            Ok::<_, MicroError>((lines, writer, next_rpc_id, server))
        })?;
        let open_elapsed_ms = open_start.elapsed().as_secs_f64() * 1000.0;
        let open_cpu_secs = cpu_before
            .zip(read_process_cpu_seconds(std::process::id()))
            .map(|(b, a)| (a - b).max(0.0));
        Ok((
            Self {
                browsers_path: browsers_path.map(Path::to_path_buf),
                browser_settings,
                _home: home,
                _vfs: vfs,
                work,
                runtime,
                engine_instance_id: next_engine_instance_id("foxhound-warm-linked"),
                lines,
                writer,
                next_rpc_id,
                server,
            },
            open_elapsed_ms,
            open_cpu_secs,
        ))
    }
}

impl Drop for PersistentLinkedFoxhound {
    fn drop(&mut self) {
        let writer = &mut self.writer;
        let server = &mut self.server;
        self.runtime.block_on(async {
            let _ = writer.shutdown().await;
            let _ = tokio::time::timeout(Duration::from_secs(2), server.join_next()).await;
            server.shutdown().await;
        });
    }
}

struct PersistentAttachedFoxhound {
    bin_path: PathBuf,
    browsers_path: Option<PathBuf>,
    browser_settings: Option<BrowserHomeSettings>,
    _home: TempDir,
    runtime: tokio::runtime::Runtime,
    child: tokio::process::Child,
    engine_process: ProcessStartIdentity,
    engine_instance_id: String,
    lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    writer: tokio::process::ChildStdin,
    next_rpc_id: u64,
    stderr_tasks: JoinSet<Vec<u8>>,
}

impl PersistentAttachedFoxhound {
    fn open(
        bin: &Path,
        browsers_path: Option<&Path>,
        browser_settings: Option<BrowserHomeSettings>,
        label: &str,
    ) -> Result<(Self, f64, Option<f64>), MicroError> {
        let open_start = Instant::now();
        let home = TempDir::new().map_err(|source| MicroError::Io {
            context: "creating persistent temp home for warm attached Foxhound".to_owned(),
            source,
        })?;
        if let Some(settings) = browser_settings {
            write_home_browser_config(home.path(), settings)?;
        }
        let runtime = build_foxhound_runtime(label)?;
        let (child, engine_process, lines, writer, next_rpc_id, stderr_tasks) =
            runtime.block_on(async {
                let mut spawned =
                    spawn_attached_engine_child(bin, home.path(), browsers_path, label)?;
                let mut lines = BufReader::new(spawned.stdout).lines();
                let mut next_rpc_id = 1_u64;
                if let Err(err) =
                    send_foxhound_hello(&mut lines, &mut spawned.stdin, &mut next_rpc_id, label)
                        .await
                {
                    let _ = spawned.child.kill().await;
                    let _ = spawned.child.wait().await;
                    spawned.stderr_tasks.shutdown().await;
                    return Err(err);
                }
                Ok::<_, MicroError>((
                    spawned.child,
                    spawned.identity,
                    lines,
                    spawned.stdin,
                    next_rpc_id,
                    spawned.stderr_tasks,
                ))
            })?;
        let open_elapsed_ms = open_start.elapsed().as_secs_f64() * 1000.0;
        let open_cpu_secs = read_process_cpu_seconds(engine_process.pid);
        Ok((
            Self {
                bin_path: bin.to_path_buf(),
                browsers_path: browsers_path.map(Path::to_path_buf),
                browser_settings,
                _home: home,
                runtime,
                child,
                engine_process,
                engine_instance_id: next_engine_instance_id("foxhound-warm-attached"),
                lines,
                writer,
                next_rpc_id,
                stderr_tasks,
            },
            open_elapsed_ms,
            open_cpu_secs,
        ))
    }
}

impl Drop for PersistentAttachedFoxhound {
    fn drop(&mut self) {
        let writer = &mut self.writer;
        let child = &mut self.child;
        let stderr_tasks = &mut self.stderr_tasks;
        self.runtime.block_on(async {
            let _ = writer.shutdown().await;
            if tokio::time::timeout(Duration::from_secs(2), child.wait())
                .await
                .is_err()
            {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
            stderr_tasks.shutdown().await;
        });
    }
}

struct PersistentWarmHandledNode {
    foxhound_bin: PathBuf,
    browsers_path: Option<PathBuf>,
    _home: TempDir,
    child: std::process::Child,
    node_process: ProcessStartIdentity,
    engine_instance_id: String,
    stdin: Option<std::process::ChildStdin>,
    stdout: std::io::BufReader<std::process::ChildStdout>,
}

impl PersistentWarmHandledNode {
    fn open(
        foxhound_bin: &Path,
        browsers_path: Option<&Path>,
        label: &str,
    ) -> Result<(Self, f64, Option<f64>), MicroError> {
        let open_start = Instant::now();
        let home = TempDir::new().map_err(|source| MicroError::Io {
            context: "creating persistent temp home for warm handled Node client".to_owned(),
            source,
        })?;
        let script_path = resolve_handled_ts_script(label)?;
        let node_bin = crate::competitor::resolve_executable_on_path("node")
            .unwrap_or_else(|| PathBuf::from("node"));
        let mut cmd = std::process::Command::new(&node_bin);
        cmd.arg(&script_path)
            .arg("--warm")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let inherited_goodfetch: Vec<OsString> = std::env::vars_os()
            .filter_map(|(k, _)| is_goodfetch_env_key(&k).then_some(k))
            .collect();
        for key in inherited_goodfetch {
            cmd.env_remove(key);
        }
        cmd.env(HOME_VARIABLE, home.path());
        cmd.env(FOXHOUND_ENGINE_PATH_ENV, foxhound_bin);
        if let Some(browsers) = browsers_path {
            cmd.env(BROWSERS_PATH_VARIABLE, browsers);
        }
        let mut child = cmd.spawn().map_err(|source| MicroError::Io {
            context: format!(
                "spawning warm TypeScript handled client `{} {} --warm`",
                node_bin.display(),
                script_path.display()
            ),
            source,
        })?;
        let pid = child.id();
        let node_process = read_process_start_identity(pid).unwrap_or(ProcessStartIdentity {
            pid,
            start_time_ticks: None,
            boot_id: None,
        });
        let stdin = child.stdin.take().ok_or_else(|| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: "warm handled Node stdin unavailable".to_owned(),
        })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| MicroError::WorkerFailed {
                brick: label.to_owned(),
                detail: "warm handled Node stdout unavailable".to_owned(),
            })?;
        let open_elapsed_ms = open_start.elapsed().as_secs_f64() * 1000.0;
        let open_cpu_secs = read_process_cpu_seconds(pid);
        Ok((
            Self {
                foxhound_bin: foxhound_bin.to_path_buf(),
                browsers_path: browsers_path.map(Path::to_path_buf),
                _home: home,
                child,
                node_process,
                engine_instance_id: next_engine_instance_id("foxhound-warm-handled"),
                stdin: Some(stdin),
                stdout: std::io::BufReader::new(stdout),
            },
            open_elapsed_ms,
            open_cpu_secs,
        ))
    }

    fn run_job(
        &mut self,
        url: &str,
        settings: &Value,
        run_id: &str,
        dataset_name: &str,
        label: &str,
    ) -> Result<AdapterTrialOutput, MicroError> {
        use std::io::{BufRead as _, Write as _};

        let Some(stdin) = self.stdin.as_mut() else {
            return Err(MicroError::WorkerFailed {
                brick: label.to_owned(),
                detail: "warm handled Node stdin already closed".to_owned(),
            });
        };
        let job_line = serde_json::to_string(&json!({
            "url": url,
            "settings": settings,
            "runId": run_id,
            "datasetName": dataset_name,
            "mode": "read",
        }))
        .map_err(|source| MicroError::Json {
            context: "encoding warm handled job line".to_owned(),
            source,
        })?;
        writeln!(stdin, "{job_line}").map_err(|source| MicroError::Io {
            context: "writing warm handled job to Node stdin".to_owned(),
            source,
        })?;
        stdin.flush().map_err(|source| MicroError::Io {
            context: "flushing warm handled job to Node stdin".to_owned(),
            source,
        })?;
        let mut reply = String::new();
        let bytes = self
            .stdout
            .read_line(&mut reply)
            .map_err(|source| MicroError::Io {
                context: "reading warm handled reply from Node stdout".to_owned(),
                source,
            })?;
        if bytes == 0 {
            return Err(MicroError::WorkerFailed {
                brick: label.to_owned(),
                detail: "warm handled Node client closed stdout unexpectedly".to_owned(),
            });
        }
        serde_json::from_str(&reply).map_err(|source| MicroError::Json {
            context: "decoding warm handled JSON reply".to_owned(),
            source,
        })
    }
}

impl Drop for PersistentWarmHandledNode {
    fn drop(&mut self) {
        use std::io::Write as _;

        if let Some(mut stdin) = self.stdin.take() {
            let _ = writeln!(stdin, r#"{{"type":"quit"}}"#);
            let _ = stdin.flush();
            drop(stdin);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Default for FoxhoundWarmRunner {
    fn default() -> Self {
        Self::new()
    }
}

struct PreparedFoxhoundTrial {
    cfg: FoxhoundScenarioSettings,
    rendered_identity: Option<RenderedIdentityEffectiveSettings>,
    label: String,
    browsers_path: Option<PathBuf>,
    shipped_bin: Option<PathBuf>,
    drain_mode: FoxhoundCrawlDrainMode,
}

fn prepare_foxhound_trial(spec: &AdapterTrialSpec) -> Result<PreparedFoxhoundTrial, MicroError> {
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
    let requested_format = ExtractionFormat::from_spec(spec)?;
    let mut cfg = foxhound_settings_for_scenario(
        &spec.scenario,
        spec.guarantee_axis,
        &site_ip,
        &hosts,
        spec.concurrency,
        transport,
    );
    if spec.guarantee_axis == GuaranteeAxis::Default {
        let pacing_override = crate::types::DefaultPacingOverride {
            declared_delay_ms: Some(0),
            declared_domain_concurrency: Some(spec.concurrency.max(1)),
            normal_work_preserved: true,
            weakened_non_pacing_controls: Vec::new(),
        };
        if let Err(violations) = validate_foxhound_default_settings_preserve_normal_work(
            &cfg.settings_json,
            &pacing_override,
        ) {
            return Err(MicroError::InvalidArgument(format!(
                "Default Foxhound settings weakened normal work for scenario `{}`: {}",
                spec.scenario,
                violations.join("; ")
            )));
        }
    }
    let rendered_identity = if spec.scenario == "rendered" {
        Some(rendered_identity_from_spec(spec, &mut cfg.settings_json)?)
    } else {
        None
    };
    let label = format!("compare/foxhound/{}", spec.scenario);
    let browsers_path = if foxhound_tier_needs_browser(cfg.fetch_tier) {
        Some(resolve_verified_first_party_browsers_path(spec, &label)?)
    } else {
        None
    };
    let shipped_bin = spec_shipped_bin(spec, &label)?;
    let drain_mode = if spec.scenario == "rendered" {
        FoxhoundCrawlDrainMode::RenderedMarker
    } else if cfg.extraction_enabled {
        FoxhoundCrawlDrainMode::Extraction(requested_format)
    } else {
        FoxhoundCrawlDrainMode::RawOutcomes
    };
    Ok(PreparedFoxhoundTrial {
        cfg,
        rendered_identity,
        label,
        browsers_path,
        shipped_bin,
        drain_mode,
    })
}

impl FoxhoundWarmRunner {
    /// Creates a new persistent warm Foxhound runner anchored to the current driver process.
    #[must_use]
    pub fn new() -> Self {
        Self {
            driver_process: current_driver_process_identity(),
            run_seq: 0,
            linked: None,
            attached: None,
            handled: None,
        }
    }

    /// Executes one trial on the persistent warm Foxhound engine without spawning
    /// a new engine per job (`#4778`).
    pub fn run_trial(&mut self, spec: &AdapterTrialSpec) -> AdapterTrialOutput {
        let started = Instant::now();
        let result = self.execute_inner(spec, started);
        trial_output_from_result(result, started.elapsed().as_secs_f64() * 1000.0)
    }

    fn run_warm_attached(
        &mut self,
        bin: &Path,
        prep: &PreparedFoxhoundTrial,
        run_id: &str,
        seed_url: &str,
        started: Instant,
    ) -> Result<FoxhoundTransportRun, FoxhoundTrialError> {
        let browser_settings = prep.rendered_identity.as_ref().map(Into::into);
        let needs_reopen = self.attached.as_ref().is_none_or(|a| {
            a.bin_path != bin
                || a.browsers_path.as_deref() != prep.browsers_path.as_deref()
                || a.browser_settings != browser_settings
        });
        let (opening_elapsed_ms, opening_cpu_seconds, opened_fresh) = if needs_reopen {
            self.attached = None;
            let (opened, open_ms, open_cpu) = PersistentAttachedFoxhound::open(
                bin,
                prep.browsers_path.as_deref(),
                browser_settings,
                &prep.label,
            )?;
            self.attached = Some(opened);
            (Some(open_ms), open_cpu, true)
        } else {
            (Some(0.0), Some(0.0), false)
        };
        let attached = self.attached.as_mut().expect("invariant: opened above");
        let eng_proc = attached.engine_process.clone();
        let eng_id = attached.engine_instance_id.clone();
        let bytes_before = if opened_fresh {
            Some(0)
        } else {
            read_process_bytes_read(eng_proc.pid)
        };
        let res = attached.runtime.block_on(drive_foxhound_crawl_on_session(
            &mut attached.lines,
            &mut attached.writer,
            &mut attached.next_rpc_id,
            run_id,
            seed_url,
            &prep.cfg.settings_json,
            prep.drain_mode,
            started,
            &prep.label,
        ));
        let bytes_after = read_process_bytes_read(eng_proc.pid);
        let mut out = match res {
            Ok(o) => o,
            Err(err) => {
                self.attached = None;
                return Err(err.into());
            }
        };
        out.browser_launched = attached_browser_launched(
            prep.cfg.fetch_tier,
            out.succeeded,
            out.report_browser_time_ms,
        );
        Ok(FoxhoundTransportRun {
            outcome: out,
            engine_process: eng_proc,
            engine_instance_id: eng_id,
            cache_digests: None,
            bytes_before,
            bytes_after,
            opening_elapsed_ms,
            opening_cpu_seconds,
        })
    }

    fn run_warm_linked(
        &mut self,
        prep: &PreparedFoxhoundTrial,
        run_id: &str,
        seed_url: &str,
        started: Instant,
    ) -> Result<FoxhoundTransportRun, FoxhoundTrialError> {
        let browser_settings = prep.rendered_identity.as_ref().map(Into::into);
        let needs_reopen = self.linked.as_ref().is_none_or(|l| {
            l.browsers_path.as_deref() != prep.browsers_path.as_deref()
                || l.browser_settings != browser_settings
        });
        let (opening_elapsed_ms, opening_cpu_seconds) = if needs_reopen {
            self.linked = None;
            let (opened, open_ms, open_cpu) = PersistentLinkedFoxhound::open(
                prep.browsers_path.as_deref(),
                browser_settings,
                &prep.label,
            )?;
            self.linked = Some(opened);
            (Some(open_ms), open_cpu)
        } else {
            (Some(0.0), Some(0.0))
        };
        let linked = self.linked.as_mut().expect("invariant: opened above");
        let bytes_before = read_process_bytes_read(self.driver_process.pid);
        let digests_before = linked.work.read(Row::CacheDigests);
        let eng_id = linked.engine_instance_id.clone();
        let res = linked.runtime.block_on(drive_foxhound_crawl_on_session(
            &mut linked.lines,
            &mut linked.writer,
            &mut linked.next_rpc_id,
            run_id,
            seed_url,
            &prep.cfg.settings_json,
            prep.drain_mode,
            started,
            &prep.label,
        ));
        let bytes_after = read_process_bytes_read(self.driver_process.pid);
        let work_ref = linked.work.clone();
        let out = match finalize_linked_crawl_result(res, &work_ref) {
            Ok(o) => o,
            Err(err) => {
                self.linked = None;
                return Err(err);
            }
        };
        let digests_delta = work_ref
            .read(Row::CacheDigests)
            .saturating_sub(digests_before);
        Ok(FoxhoundTransportRun {
            outcome: out,
            engine_process: self.driver_process.clone(),
            engine_instance_id: eng_id,
            cache_digests: Some(digests_delta),
            bytes_before,
            bytes_after,
            opening_elapsed_ms,
            opening_cpu_seconds,
        })
    }

    fn run_warm_handled(
        &mut self,
        spec: &AdapterTrialSpec,
        prep: &PreparedFoxhoundTrial,
        run_id: &str,
        started: Instant,
    ) -> Result<AdapterTrialOutput, FoxhoundTrialError> {
        let foxhound_bin = resolve_foxhound_engine_bin(prep.shipped_bin.as_deref(), &prep.label)?;
        let needs_reopen = self.handled.as_ref().is_none_or(|h| {
            h.foxhound_bin != foxhound_bin
                || h.browsers_path.as_deref() != prep.browsers_path.as_deref()
        });
        let (opening_elapsed_ms, opening_cpu_seconds, opened_fresh) = if needs_reopen {
            self.handled = None;
            let (opened, open_ms, open_cpu) = PersistentWarmHandledNode::open(
                &foxhound_bin,
                prep.browsers_path.as_deref(),
                &prep.label,
            )?;
            self.handled = Some(opened);
            (Some(open_ms), open_cpu, true)
        } else {
            (Some(0.0), Some(0.0), false)
        };
        let handled = self.handled.as_mut().expect("invariant: opened above");
        let node_proc = handled.node_process.clone();
        let eng_id = handled.engine_instance_id.clone();
        let bytes_before = if opened_fresh {
            Some(0)
        } else {
            read_process_bytes_read(node_proc.pid)
        };
        let mut parsed = match handled.run_job(
            &spec.seed_url,
            &prep.cfg.settings_json,
            run_id,
            "pages",
            &prep.label,
        ) {
            Ok(out) => out,
            Err(err) => {
                self.handled = None;
                return Err(err.into());
            }
        };
        let bytes_after = read_process_bytes_read(node_proc.pid);
        let delivered = parsed.items.len() as u64;
        let calls = parsed.handler_calls.unwrap_or(0);
        if parsed.ok && (delivered != spec.expected_pages || calls < spec.expected_pages) {
            parsed.ok = false;
            parsed.error = Some(format!(
                "Foxhound TypeScript handler delivered {delivered}/{} records ({calls} handler calls)",
                spec.expected_pages
            ));
        }
        let close_completed_ms = started.elapsed().as_secs_f64() * 1000.0;
        parsed.elapsed_ms = close_completed_ms;
        if let Some(timing) = parsed.delivery_timing.as_mut() {
            timing.close_completed_ms = close_completed_ms;
        }
        let bytes_read = match (bytes_before, bytes_after) {
            (Some(before), Some(after)) => Metric::Measured(after.saturating_sub(before)),
            _ => Metric::Missing(MissingReason::NoSamplesCollected {}),
        };
        parsed.rendered_lifetime = Some(RenderedLifetimeEvidence {
            driver_process: self.driver_process.clone(),
            engine_process: Some(node_proc),
            engine_instance_id: eng_id,
            browser_processes: Vec::new(),
            browser_instance_ids: Vec::new(),
            browser_lifetime: if parsed.browser_launched {
                BrowserLifetimeScope::FreshPerJob
            } else {
                BrowserLifetimeScope::None
            },
            session_reuse: SessionReuseScope::None,
            requested_page_cache: parse_page_cache_mode_value(spec.extra.get("page_cache")),
            applied_page_cache: parse_page_cache_mode_value(spec.extra.get("applied_page_cache")),
            requested_browser_cache_verify: BrowserCacheVerifyMode::Changed,
            applied_browser_cache_verify: BrowserCacheVerifyMode::Changed,
            opening_metrics: BrowserOpeningMetrics {
                cpu_seconds: opening_cpu_seconds.map_or(
                    Metric::Missing(MissingReason::NoSamplesCollected {}),
                    Metric::Measured,
                ),
                bytes_read,
                elapsed_opening_ms: opening_elapsed_ms.map_or(
                    Metric::Missing(MissingReason::NoSamplesCollected {}),
                    Metric::Measured,
                ),
                cache_verify_mode: BrowserCacheVerifyMode::Changed,
                cache_digests: None,
            },
            identity_settings: None,
            lending_isolation: LendingIsolationEvidence::all_preserved(),
            sandbox: SandboxCondition::Full,
            chrome_version: None,
        });
        Ok(parsed)
    }

    fn execute_inner(
        &mut self,
        spec: &AdapterTrialSpec,
        started: Instant,
    ) -> Result<AdapterTrialOutput, FoxhoundTrialError> {
        if crate::antibot_w8::is_w8_scenario(&spec.scenario) {
            return self.run_warm_w8(spec, started);
        }
        let prep = prepare_foxhound_trial(spec)?;
        self.run_seq = self.run_seq.saturating_add(1);
        let run_id = format!("compare-layer3-warm-{}", self.run_seq);
        if spec.scenario == "handled" {
            return self.run_warm_handled(spec, &prep, &run_id, started);
        }

        let mut run = match (prep.shipped_bin.as_deref(), prep.cfg.transport) {
            (Some(bin), _) => {
                self.run_warm_attached(bin, &prep, &run_id, &spec.seed_url, started)?
            }
            (None, EngineTransportMode::Attached) => {
                let bin = resolve_foxhound_engine_bin(None, &prep.label)?;
                self.run_warm_attached(&bin, &prep, &run_id, &spec.seed_url, started)?
            }
            (None, EngineTransportMode::Linked) => {
                self.run_warm_linked(&prep, &run_id, &spec.seed_url, started)?
            }
        };

        if spec.scenario == "rendered" {
            stamp_rendered_page_evidence(
                &mut run.outcome.items,
                spec,
                &run.outcome.observed_sandbox,
            );
        }
        let close_completed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let lifetime = build_foxhound_lifetime_evidence(
            spec,
            self.driver_process.clone(),
            run.engine_process,
            run.engine_instance_id,
            prep.rendered_identity,
            &run.outcome,
            run.bytes_before,
            run.bytes_after,
            run.opening_elapsed_ms,
            run.opening_cpu_seconds,
            run.cache_digests,
        );
        let mut out = build_foxhound_trial_output(
            spec,
            prep.cfg.extraction_enabled,
            run.outcome,
            close_completed_ms,
        );
        out.rendered_lifetime = Some(lifetime);
        Ok(out)
    }

    fn run_warm_w8(
        &mut self,
        spec: &AdapterTrialSpec,
        started: Instant,
    ) -> Result<AdapterTrialOutput, FoxhoundTrialError> {
        let pg_addr: SocketAddr = spec.proving_ground_addr.parse().map_err(|err| {
            MicroError::InvalidArgument(format!("invalid proving_ground_addr: {err}"))
        })?;
        let label = "compare/foxhound/w8-antibot";
        let browsers_path = Some(resolve_verified_first_party_browsers_path(spec, label)?);
        let shipped_bin = spec_shipped_bin(spec, label)?;
        let transport = match spec.extra.get("transport").and_then(Value::as_str) {
            Some("attached") => EngineTransportMode::Attached,
            _ => EngineTransportMode::Linked,
        };
        let ablation_row = match spec.guarantee_axis {
            GuaranteeAxis::Matched => CollieRow::Row0,
            GuaranteeAxis::Default => CollieRow::Default,
        };
        let prepared =
            w8_antibot::prepare_first_party_w8_plan("foxhound", spec, pg_addr, ablation_row)?;
        self.run_seq = self.run_seq.saturating_add(1);
        let run_id = format!("compare-w8-foxhound-warm-{}", self.run_seq);

        let attached_bin = match (shipped_bin, transport) {
            (Some(bin), _) => Some(bin),
            (None, EngineTransportMode::Attached) => {
                Some(resolve_foxhound_engine_bin(None, label)?)
            }
            (None, EngineTransportMode::Linked) => None,
        };
        let (items, first_ms, last_ms, browser_launched) = if let Some(bin) = attached_bin {
            let needs_reopen = self.attached.as_ref().is_none_or(|a| {
                a.bin_path != bin
                    || a.browsers_path.as_deref() != browsers_path.as_deref()
                    || a.browser_settings.is_some()
            });
            if needs_reopen {
                self.attached = None;
                let (opened, _, _) =
                    PersistentAttachedFoxhound::open(&bin, browsers_path.as_deref(), None, label)?;
                self.attached = Some(opened);
            }
            let attached = self.attached.as_mut().expect("invariant: opened above");
            let res = attached.runtime.block_on(w8_antibot::drive_w8_on_session(
                &mut attached.lines,
                &mut attached.writer,
                &mut attached.next_rpc_id,
                &run_id,
                &prepared,
                started,
                label,
            ));
            match res {
                Ok((items, first_ms, last_ms)) => {
                    let launched = !items.is_empty();
                    (items, first_ms, last_ms, launched)
                }
                Err(err) => {
                    self.attached = None;
                    return Err(err.into());
                }
            }
        } else {
            let needs_reopen = self.linked.as_ref().is_none_or(|l| {
                l.browsers_path.as_deref() != browsers_path.as_deref()
                    || l.browser_settings.is_some()
            });
            if needs_reopen {
                self.linked = None;
                let (opened, _, _) =
                    PersistentLinkedFoxhound::open(browsers_path.as_deref(), None, label)?;
                self.linked = Some(opened);
            }
            let linked = self.linked.as_mut().expect("invariant: opened above");
            let work_ref = linked.work.clone();
            let res = linked.runtime.block_on(w8_antibot::drive_w8_on_session(
                &mut linked.lines,
                &mut linked.writer,
                &mut linked.next_rpc_id,
                &run_id,
                &prepared,
                started,
                label,
            ));
            match res {
                Ok((items, first_ms, last_ms)) => {
                    let launched = linked_browser_launched(&work_ref, 0) || !items.is_empty();
                    (items, first_ms, last_ms, launched)
                }
                Err(err) => {
                    self.linked = None;
                    return Err(err.into());
                }
            }
        };

        Ok(w8_antibot::finalize_w8_trial_output(
            "Foxhound",
            spec,
            items,
            browser_launched,
            first_ms,
            last_ms,
            started,
        ))
    }
}

struct FoxhoundTransportRun {
    outcome: FoxhoundCrawlOutcome,
    engine_process: ProcessStartIdentity,
    engine_instance_id: String,
    cache_digests: Option<u64>,
    bytes_before: Option<u64>,
    bytes_after: Option<u64>,
    opening_elapsed_ms: Option<f64>,
    opening_cpu_seconds: Option<f64>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "lifetime evidence builder collects separated CPU, read bytes, opening elapsed ms, and identity settings"
)]
fn build_foxhound_lifetime_evidence(
    spec: &AdapterTrialSpec,
    driver_process: ProcessStartIdentity,
    engine_process: ProcessStartIdentity,
    engine_instance_id: String,
    identity_settings: Option<RenderedIdentityEffectiveSettings>,
    crawl_result: &FoxhoundCrawlOutcome,
    bytes_before: Option<u64>,
    bytes_after: Option<u64>,
    opening_elapsed_ms: Option<f64>,
    opening_cpu_seconds: Option<f64>,
    cache_digests: Option<u64>,
) -> RenderedLifetimeEvidence {
    let cache_verify = identity_settings
        .as_ref()
        .map_or(BrowserCacheVerifyMode::Changed, |s| s.browser_cache_verify);
    let session_reuse = match identity_settings.as_ref().map(|s| s.profile) {
        Some(RenderedIdentityProfile::SharedPublicIdentitySixteenPages) => {
            SessionReuseScope::SharedWithinJob
        }
        Some(_) => SessionReuseScope::FreshPerJob,
        None => SessionReuseScope::None,
    };
    let bytes_read = match (bytes_before, bytes_after) {
        (Some(before), Some(after)) => Metric::Measured(after.saturating_sub(before)),
        _ => Metric::Missing(MissingReason::NoSamplesCollected {}),
    };
    let cpu_seconds = opening_cpu_seconds.map_or(
        Metric::Missing(MissingReason::NoSamplesCollected {}),
        Metric::Measured,
    );
    let elapsed_opening_ms = opening_elapsed_ms.map_or(
        Metric::Missing(MissingReason::NoSamplesCollected {}),
        Metric::Measured,
    );
    let chrome_version = spec
        .extra
        .get(EXPECTED_CHROME_VERSION_SPEC_KEY)
        .and_then(Value::as_str)
        .map(str::to_owned);
    let requested_page_cache = parse_page_cache_mode_value(spec.extra.get("page_cache"));
    let applied_page_cache = parse_page_cache_mode_value(spec.extra.get("applied_page_cache"));
    let lending_isolation = match identity_settings.as_ref() {
        Some(settings) if settings.lending_isolation_preserved => {
            LendingIsolationEvidence::all_preserved()
        }
        Some(_) => LendingIsolationEvidence::default(),
        None => LendingIsolationEvidence::all_preserved(),
    };
    RenderedLifetimeEvidence {
        driver_process,
        engine_process: Some(engine_process),
        engine_instance_id,
        browser_processes: Vec::new(),
        browser_instance_ids: Vec::new(),
        browser_lifetime: if crawl_result.browser_launched {
            BrowserLifetimeScope::FreshPerJob
        } else {
            BrowserLifetimeScope::None
        },
        session_reuse,
        requested_page_cache,
        applied_page_cache,
        requested_browser_cache_verify: cache_verify,
        applied_browser_cache_verify: cache_verify,
        opening_metrics: BrowserOpeningMetrics {
            cpu_seconds,
            bytes_read,
            elapsed_opening_ms,
            cache_verify_mode: cache_verify,
            cache_digests,
        },
        identity_settings,
        lending_isolation,
        sandbox: crawl_result.observed_sandbox.clone(),
        chrome_version,
    }
}

/// Executes one real `goodfetch-foxhound` crawl trial against the local Proving ground.
fn execute_foxhound_trial(spec: &AdapterTrialSpec) -> AdapterTrialOutput {
    let started = Instant::now();
    let result = execute_foxhound_inner(spec, started);
    trial_output_from_result(result, started.elapsed().as_secs_f64() * 1000.0)
}

fn run_foxhound_cold_transport(
    prep: &PreparedFoxhoundTrial,
    home_dir: &Path,
    seed_url: &str,
    driver_process: &ProcessStartIdentity,
    started: Instant,
) -> Result<FoxhoundTransportRun, FoxhoundTrialError> {
    if let Some(identity) = &prep.rendered_identity {
        write_home_browser_config(home_dir, identity.into())?;
    }
    match (prep.shipped_bin.as_deref(), prep.cfg.transport) {
        (Some(_), _) | (None, EngineTransportMode::Attached) => {
            let explicit_bin = prep.shipped_bin.as_deref();
            let run = run_foxhound_attached_crawl_with_mode(
                explicit_bin,
                home_dir,
                prep.browsers_path.as_deref(),
                prep.cfg.fetch_tier,
                seed_url,
                &prep.cfg.settings_json,
                prep.drain_mode,
                started,
                &prep.label,
            )?;
            Ok(FoxhoundTransportRun {
                outcome: run.value,
                engine_process: run.identity,
                engine_instance_id: next_engine_instance_id("foxhound-cold-attached"),
                cache_digests: None,
                bytes_before: run.bytes_read.map(|_| 0),
                bytes_after: run.bytes_read,
                opening_elapsed_ms: run.open_elapsed_ms,
                opening_cpu_seconds: run.open_cpu_seconds,
            })
        }
        (None, EngineTransportMode::Linked) => {
            let bytes_before = read_process_bytes_read(driver_process.pid);
            let metrics = Metrics::default();
            let work = metrics.counted_work().clone();
            let vfs = CountingVfs::register();
            let (out, open_ms, open_cpu) = run_foxhound_linked_crawl_with_mode(
                home_dir,
                prep.browsers_path.as_deref(),
                &vfs,
                metrics,
                seed_url,
                &prep.cfg.settings_json,
                prep.drain_mode,
                started,
                &prep.label,
            )?;
            let bytes_after = read_process_bytes_read(driver_process.pid);
            let digests = work.read(Row::CacheDigests);
            Ok(FoxhoundTransportRun {
                outcome: out,
                engine_process: driver_process.clone(),
                engine_instance_id: next_engine_instance_id("foxhound-cold-linked"),
                cache_digests: Some(digests),
                bytes_before,
                bytes_after,
                opening_elapsed_ms: open_ms,
                opening_cpu_seconds: open_cpu,
            })
        }
    }
}

fn execute_foxhound_inner(
    spec: &AdapterTrialSpec,
    started: Instant,
) -> Result<AdapterTrialOutput, FoxhoundTrialError> {
    if crate::antibot_w8::is_w8_scenario(&spec.scenario) {
        let pg_addr: SocketAddr = spec.proving_ground_addr.parse().map_err(|err| {
            MicroError::InvalidArgument(format!("invalid proving_ground_addr: {err}"))
        })?;
        return w8_antibot::execute_foxhound_w8_cold(spec, pg_addr, started);
    }
    let prep = prepare_foxhound_trial(spec)?;
    let home = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp home for Foxhound competitive trial".to_owned(),
        source,
    })?;
    if spec.scenario == "handled" {
        let mut out = run_foxhound_ts_handled_crawl(
            prep.shipped_bin.as_deref(),
            home.path(),
            prep.browsers_path.as_deref(),
            &spec.seed_url,
            &prep.cfg.settings_json,
            spec.expected_pages,
            started,
            &prep.label,
        )?;
        let close_completed_ms = started.elapsed().as_secs_f64() * 1000.0;
        out.elapsed_ms = close_completed_ms;
        if let Some(timing) = out.delivery_timing.as_mut() {
            timing.close_completed_ms = close_completed_ms;
        }
        return Ok(out);
    }
    let driver_process = current_driver_process_identity();
    let mut run =
        run_foxhound_cold_transport(&prep, home.path(), &spec.seed_url, &driver_process, started)?;

    if spec.scenario == "rendered" {
        stamp_rendered_page_evidence(&mut run.outcome.items, spec, &run.outcome.observed_sandbox);
    }
    let close_completed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let lifetime = (spec.scenario == "rendered").then(|| {
        build_foxhound_lifetime_evidence(
            spec,
            driver_process,
            run.engine_process,
            run.engine_instance_id,
            prep.rendered_identity,
            &run.outcome,
            run.bytes_before,
            run.bytes_after,
            run.opening_elapsed_ms,
            run.opening_cpu_seconds,
            run.cache_digests,
        )
    });
    let mut out = build_foxhound_trial_output(
        spec,
        prep.cfg.extraction_enabled,
        run.outcome,
        close_completed_ms,
    );
    out.rendered_lifetime = lifetime;
    Ok(out)
}

fn build_foxhound_trial_output(
    spec: &AdapterTrialSpec,
    extraction_enabled: bool,
    crawl_result: FoxhoundCrawlOutcome,
    close_completed_ms: f64,
) -> AdapterTrialOutput {
    let delivered_count = crawl_result.items.len() as u64;
    let delivery_timing = Some(DeliveryTiming::from_milestones(
        crawl_result.first_result_ms,
        crawl_result.last_consumed_ms,
        close_completed_ms,
        delivered_count,
    ));

    if let Some(delivery_err) = crawl_result.delivery_error {
        return AdapterTrialOutput {
            ok: false,
            error: Some(delivery_err),
            pages_fetched: crawl_result.succeeded,
            items: crawl_result.items,
            browser_launched: crawl_result.browser_launched,
            elapsed_ms: close_completed_ms,
            collie_actions: None,
            delivery_timing,
            handler_calls: None,
            handled_mode: None,
            rendered_lifetime: None,
            container_pod: None,
        };
    }

    // Never query Proving ground `/observations` or issue duplicate HTTP fetches:
    // items and counts come strictly from Foxhound's own crawl report / dataset.
    if extraction_enabled {
        let delivered = crawl_result.items.len() as u64;
        let ok = delivered == spec.expected_pages && crawl_result.succeeded >= spec.expected_pages;
        let error = if ok {
            None
        } else {
            Some(format!(
                "Foxhound delivered {delivered}/{} extracted articles (fetched {})",
                spec.expected_pages, crawl_result.succeeded
            ))
        };
        return AdapterTrialOutput {
            ok,
            error,
            pages_fetched: crawl_result.succeeded,
            items: crawl_result.items,
            browser_launched: crawl_result.browser_launched,
            elapsed_ms: close_completed_ms,
            collie_actions: None,
            delivery_timing,
            handler_calls: None,
            handled_mode: None,
            rendered_lifetime: None,
            container_pod: None,
        };
    }

    let pages_fetched = (crawl_result.items.len() as u64).max(crawl_result.succeeded);
    AdapterTrialOutput {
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
        elapsed_ms: close_completed_ms,
        collie_actions: None,
        delivery_timing,
        handler_calls: None,
        handled_mode: None,
        rendered_lifetime: None,
        container_pod: None,
    }
}

/// Returns whether `fetch_tier` may launch Chrome for Testing (`"browser"` or `"auto"`).
#[must_use]
pub(crate) fn foxhound_tier_needs_browser(fetch_tier: &str) -> bool {
    matches!(fetch_tier, "browser" | "auto")
}

/// Resolves the Proving ground fixture host IP through the shared Proving ground
/// DNS fixture resolver when `spec.extra["dns_server"]` is wired (mandatory for
/// shaped WAN profiles), falling back to `pg_addr.ip()` only when no shared DNS
/// fixture address is supplied.
pub(super) fn resolve_scenario_site_ip(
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
    resolve_pinned_chrome_cache_and_executable(browsers_path, goodfetch_home, fallback_roots)
        .map(|(root, _)| root)
}

pub(super) fn resolve_verified_first_party_browsers_path(
    spec: &AdapterTrialSpec,
    label: &str,
) -> Result<PathBuf, MicroError> {
    let root =
        resolve_host_foxhound_browsers_path().map_err(|detail| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail,
        })?;
    verify_first_party_chrome_version(
        &root,
        spec.extra
            .get(EXPECTED_CHROME_VERSION_SPEC_KEY)
            .and_then(Value::as_str),
    )
    .map_err(|detail| MicroError::WorkerFailed {
        brick: label.to_owned(),
        detail,
    })?;
    Ok(root)
}

fn resolve_host_foxhound_browsers_path() -> Result<PathBuf, String> {
    let browsers_path = std::env::var_os(BROWSERS_PATH_VARIABLE)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let goodfetch_home = std::env::var_os("GOODFETCH_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let fallbacks = default_cache_fallback_roots();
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
    observed_sandbox: SandboxCondition,
    delivery_error: Option<String>,
    first_result_ms: Option<f64>,
    last_consumed_ms: Option<f64>,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FoxhoundCrawlDrainMode {
    RawOutcomes,
    Extraction(ExtractionFormat),
    RenderedMarker,
}

#[expect(
    clippy::too_many_arguments,
    reason = "linked Foxhound crawl threads temp home, browsers path, VFS, metrics, seed, settings, drain mode, start clock, and label"
)]
fn run_foxhound_linked_crawl_with_mode(
    home_dir: &Path,
    browsers_path: Option<&Path>,
    vfs: &CountingVfs,
    metrics: Metrics,
    start_url: &str,
    settings: &Value,
    drain_mode: FoxhoundCrawlDrainMode,
    started: Instant,
    label: &str,
) -> Result<(FoxhoundCrawlOutcome, Option<f64>, Option<f64>), FoxhoundTrialError> {
    let open_start = Instant::now();
    let cpu_before = read_process_cpu_seconds(std::process::id());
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
    let deps = build_linked_engine_deps(home_dir, browsers_path, vfs, &work, 4174);
    let open_elapsed_ms = open_start.elapsed().as_secs_f64() * 1000.0;
    let open_cpu_secs = cpu_before
        .zip(read_process_cpu_seconds(std::process::id()))
        .map(|(b, a)| (a - b).max(0.0));

    let crawl_res = run_host_sized_in_memory_engine(
        engine,
        deps,
        label,
        "dialing Foxhound engine failed",
        |reader, writer| {
            drive_foxhound_crawl_with_mode(
                reader, writer, start_url, settings, drain_mode, started, label,
            )
        },
    );
    let outcome = finalize_linked_crawl_result(crawl_res, &work)?;
    Ok((outcome, Some(open_elapsed_ms), open_cpu_secs))
}

pub(super) fn spec_shipped_bin(
    spec: &AdapterTrialSpec,
    label: &str,
) -> Result<Option<PathBuf>, MicroError> {
    let Some(raw) = spec.extra.get("shipped_bin").and_then(Value::as_str) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MicroError::InvalidArgument(format!(
            "{label}: `spec.extra.shipped_bin` must not be empty"
        )));
    }
    let path = PathBuf::from(trimmed);
    if !path.is_file() {
        return Err(MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!(
                "verified shipped binary `{}` does not exist",
                path.display()
            ),
        });
    }
    Ok(Some(path))
}

const MAX_ATTACHED_STDERR_BYTES: usize = 4 * 1024;
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

fn is_goodfetch_env_key(key: &OsStr) -> bool {
    let bytes = key.as_encoded_bytes();
    let prefix = DEPLOYMENT_PREFIX.as_bytes();
    let Some(head) = bytes.get(..prefix.len()) else {
        return false;
    };
    if cfg!(windows) {
        head.eq_ignore_ascii_case(prefix)
    } else {
        head == prefix
    }
}

async fn read_bounded_tail<R: AsyncRead + Unpin>(mut reader: R, max_bytes: usize) -> Vec<u8> {
    if max_bytes == 0 {
        return Vec::new();
    }
    let mut tail = VecDeque::with_capacity(max_bytes);
    let mut buf = [0u8; 1024];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if n >= max_bytes {
                    tail.clear();
                    tail.extend(&buf[n - max_bytes..n]);
                } else {
                    let overflow = (tail.len() + n).saturating_sub(max_bytes);
                    if overflow > 0 {
                        tail.drain(..overflow);
                    }
                    tail.extend(&buf[..n]);
                }
            }
        }
    }
    Vec::from(tail)
}

fn append_attached_stderr(err: MicroError, label: &str, stderr_tail: &str) -> MicroError {
    if stderr_tail.is_empty() {
        return err;
    }
    match err {
        MicroError::WorkerFailed { brick, detail } => MicroError::WorkerFailed {
            brick,
            detail: format!("{detail}; attached-engine stderr: {stderr_tail}"),
        },
        other => MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("{other}; attached-engine stderr: {stderr_tail}"),
        },
    }
}

pub(super) fn run_attached_engine<T, F, Fut>(
    bin: &Path,
    home_dir: &Path,
    browsers_path: Option<&Path>,
    label: &str,
    drive: F,
) -> Result<T, MicroError>
where
    F: FnOnce(tokio::process::ChildStdout, tokio::process::ChildStdin) -> Fut,
    Fut: std::future::Future<Output = Result<T, MicroError>>,
{
    run_attached_engine_with_identity(bin, home_dir, browsers_path, label, drive)
        .map(|run| run.value)
}

struct SpawnedAttachedEngine {
    child: tokio::process::Child,
    identity: ProcessStartIdentity,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
    stderr_tasks: JoinSet<Vec<u8>>,
}

fn spawn_attached_engine_child(
    bin: &Path,
    home_dir: &Path,
    browsers_path: Option<&Path>,
    label: &str,
) -> Result<SpawnedAttachedEngine, MicroError> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.arg("attached-engine")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // Mirror `xtask/src/rss/scenario.rs::as_shipped`: strip every inherited
    // `GOODFETCH_*` variable so the attached engine never aborts with
    // `setting_unknown` on harness/benchmark variables before applying the
    // explicit runtime environment.
    for (key, _) in std::env::vars_os() {
        if is_goodfetch_env_key(&key) {
            cmd.env_remove(key);
        }
    }
    cmd.env(HOME_VARIABLE, home_dir);
    match browsers_path {
        Some(root) => {
            cmd.env(BROWSERS_PATH_VARIABLE, root);
        }
        None => {
            cmd.env_remove(BROWSERS_PATH_VARIABLE);
        }
    }
    let mut child = cmd.spawn().map_err(|source| MicroError::Io {
        context: format!("spawning `{}` attached-engine", bin.display()),
        source,
    })?;
    let child_pid = child.id().unwrap_or(0);
    let identity = read_process_start_identity(child_pid).unwrap_or(ProcessStartIdentity {
        pid: child_pid,
        start_time_ticks: None,
        boot_id: None,
    });
    let stdin = child.stdin.take().ok_or_else(|| MicroError::WorkerFailed {
        brick: label.to_owned(),
        detail: format!("attached `{}` stdin unavailable", bin.display()),
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("attached `{}` stdout unavailable", bin.display()),
        })?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("attached `{}` stderr unavailable", bin.display()),
        })?;
    let mut stderr_tasks = JoinSet::new();
    stderr_tasks.spawn(read_bounded_tail(stderr, MAX_ATTACHED_STDERR_BYTES));
    Ok(SpawnedAttachedEngine {
        child,
        identity,
        stdin,
        stdout,
        stderr_tasks,
    })
}

struct AttachedEngineOutcome<T> {
    value: T,
    identity: ProcessStartIdentity,
    bytes_read: Option<u64>,
    open_elapsed_ms: Option<f64>,
    open_cpu_seconds: Option<f64>,
}

fn run_attached_engine_with_identity<T, F, Fut>(
    bin: &Path,
    home_dir: &Path,
    browsers_path: Option<&Path>,
    label: &str,
    drive: F,
) -> Result<AttachedEngineOutcome<T>, MicroError>
where
    F: FnOnce(tokio::process::ChildStdout, tokio::process::ChildStdin) -> Fut,
    Fut: std::future::Future<Output = Result<T, MicroError>>,
{
    let runtime = build_foxhound_runtime(label)?;
    runtime.block_on(async {
        let open_start = Instant::now();
        let mut spawned = spawn_attached_engine_child(bin, home_dir, browsers_path, label)?;
        let open_elapsed_ms = open_start.elapsed().as_secs_f64() * 1000.0;
        let open_cpu_secs = read_process_cpu_seconds(spawned.identity.pid);
        let outcome = drive(spawned.stdout, spawned.stdin).await;
        // Sample child /proc/<pid>/io before reaping (stdin was dropped inside `drive`
        // or right before wait, so the child may still be exiting; if already exited,
        // `read_process_bytes_read` returns `None` and the caller emits Metric::Missing).
        let child_bytes_read = read_process_bytes_read(spawned.identity.pid);
        if outcome.is_err() {
            let _ = spawned.child.kill().await;
        }
        let _ = spawned.child.wait().await;
        match outcome {
            Ok(value) => {
                spawned.stderr_tasks.shutdown().await;
                Ok(AttachedEngineOutcome {
                    value,
                    identity: spawned.identity,
                    bytes_read: child_bytes_read,
                    open_elapsed_ms: Some(open_elapsed_ms),
                    open_cpu_seconds: open_cpu_secs,
                })
            }
            Err(err) => {
                let stderr_bytes = if let Ok(Some(Ok(bytes))) =
                    tokio::time::timeout(STDERR_DRAIN_TIMEOUT, spawned.stderr_tasks.join_next())
                        .await
                {
                    bytes
                } else {
                    spawned.stderr_tasks.shutdown().await;
                    Vec::new()
                };
                let stderr_text = String::from_utf8_lossy(&stderr_bytes);
                Err(append_attached_stderr(err, label, stderr_text.trim()))
            }
        }
    })
}

const FOXHOUND_ENGINE_PATH_ENV: &str = "GOODFETCH_FOXHOUND_ENGINE_PATH";
const BENCH_HANDLED_SCRIPT_ENV: &str = "GOODFETCH_BENCH_HANDLED_SCRIPT";

fn resolve_foxhound_engine_bin(
    explicit_bin: Option<&Path>,
    label: &str,
) -> Result<PathBuf, MicroError> {
    let bin_name = if cfg!(windows) {
        "goodfetch-foxhound.exe"
    } else {
        "goodfetch-foxhound"
    };
    if let Some(bin) = explicit_bin {
        return Ok(bin.to_path_buf());
    }
    for key in ["GOODFETCH_FOXHOUND_BIN", FOXHOUND_ENGINE_PATH_ENV] {
        if let Some(path) = std::env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_file())
        {
            return Ok(path);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1).take(3) {
            let candidate = ancestor.join(bin_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    if let Some(ws_root) = manifest_dir.parent() {
        for profile in ["release", "debug"] {
            let candidate = ws_root.join("target").join(profile).join(bin_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(MicroError::WorkerFailed {
        brick: label.to_owned(),
        detail: "Attached Foxhound binary `goodfetch-foxhound` not found (set GOODFETCH_FOXHOUND_BIN or GOODFETCH_FOXHOUND_ENGINE_PATH)".to_owned(),
    })
}

fn resolve_handled_ts_script(label: &str) -> Result<PathBuf, MicroError> {
    if let Some(explicit) = std::env::var_os(BENCH_HANDLED_SCRIPT_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        if explicit.is_file() {
            return Ok(explicit);
        }
        return Err(MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!(
                "{BENCH_HANDLED_SCRIPT_ENV} does not exist: {}",
                explicit.display()
            ),
        });
    }
    let default_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("competitors")
        .join("foxhound")
        .join("handled.ts");
    if default_path.is_file() {
        return Ok(default_path);
    }
    Err(MicroError::WorkerFailed {
        brick: label.to_owned(),
        detail: format!(
            "TypeScript handled program missing at `{}`",
            default_path.display()
        ),
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "TypeScript handled crawl threads optional shipped bin, temp home, browsers path, seed, settings, expected pages, start clock, and label"
)]
fn run_foxhound_ts_handled_crawl(
    explicit_bin: Option<&Path>,
    home_dir: &Path,
    browsers_path: Option<&Path>,
    start_url: &str,
    settings: &Value,
    expected_pages: u64,
    started: Instant,
    label: &str,
) -> Result<AdapterTrialOutput, MicroError> {
    let foxhound_bin = resolve_foxhound_engine_bin(explicit_bin, label)?;
    let script_path = resolve_handled_ts_script(label)?;
    let node_bin = crate::competitor::resolve_executable_on_path("node")
        .unwrap_or_else(|| PathBuf::from("node"));
    let settings_text = serde_json::to_string(settings).map_err(|source| MicroError::Json {
        context: "serializing Foxhound handled settings".to_owned(),
        source,
    })?;
    let out_path = home_dir.join("handled-output.json");

    let mut cmd = std::process::Command::new(&node_bin);
    cmd.arg(&script_path)
        .arg("--url")
        .arg(start_url)
        .arg("--settings")
        .arg(&settings_text)
        .arg("--run")
        .arg("compare-handled")
        .arg("--dataset")
        .arg("pages")
        .arg("--out")
        .arg(&out_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let inherited_goodfetch: Vec<OsString> = std::env::vars_os()
        .filter_map(|(k, _)| is_goodfetch_env_key(&k).then_some(k))
        .collect();
    for key in inherited_goodfetch {
        cmd.env_remove(key);
    }
    cmd.env(HOME_VARIABLE, home_dir);
    cmd.env(FOXHOUND_ENGINE_PATH_ENV, &foxhound_bin);
    if let Some(browsers) = browsers_path {
        cmd.env(BROWSERS_PATH_VARIABLE, browsers);
    }

    let output = cmd.output().map_err(|source| MicroError::Io {
        context: format!(
            "spawning TypeScript handled program `{} {}`",
            node_bin.display(),
            script_path.display()
        ),
        source,
    })?;

    if !output.status.success() {
        let stderr_tail = String::from_utf8_lossy(&output.stderr);
        let detail = format!(
            "TypeScript handled program exited with {}: {}",
            output.status,
            stderr_tail.trim()
        );
        return Err(MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail,
        });
    }

    let raw_json = std::fs::read_to_string(&out_path).map_err(|source| MicroError::Io {
        context: format!("reading handled output `{}`", out_path.display()),
        source,
    })?;
    let mut parsed: AdapterTrialOutput =
        serde_json::from_str(&raw_json).map_err(|source| MicroError::Json {
            context: format!("decoding handled output `{}`", out_path.display()),
            source,
        })?;
    let delivered = parsed.items.len() as u64;
    let calls = parsed.handler_calls.unwrap_or(0);
    if parsed.ok && (delivered != expected_pages || calls < expected_pages) {
        parsed.ok = false;
        parsed.error = Some(format!(
            "Foxhound TypeScript handler delivered {delivered}/{expected_pages} records ({calls} handler calls)"
        ));
    }
    let close_ms = started.elapsed().as_secs_f64() * 1000.0;
    parsed.elapsed_ms = close_ms;
    if let Some(timing) = parsed.delivery_timing.as_mut() {
        timing.close_completed_ms = close_ms;
    }
    Ok(parsed)
}

#[expect(
    clippy::too_many_arguments,
    reason = "attached Foxhound crawl threads optional shipped bin, temp home, browsers path, fetch tier, seed, settings, drain mode, start clock, and label"
)]
fn run_foxhound_attached_crawl_with_mode(
    explicit_bin: Option<&Path>,
    home_dir: &Path,
    browsers_path: Option<&Path>,
    fetch_tier: &str,
    start_url: &str,
    settings: &Value,
    drain_mode: FoxhoundCrawlDrainMode,
    started: Instant,
    label: &str,
) -> Result<AttachedEngineOutcome<FoxhoundCrawlOutcome>, MicroError> {
    let foxhound_bin = resolve_foxhound_engine_bin(explicit_bin, label)?;

    let mut run = run_attached_engine_with_identity(
        &foxhound_bin,
        home_dir,
        browsers_path,
        label,
        |stdout, stdin| {
            drive_foxhound_crawl_with_mode(
                stdout, stdin, start_url, settings, drain_mode, started, label,
            )
        },
    )?;
    run.value.browser_launched = attached_browser_launched(
        fetch_tier,
        run.value.succeeded,
        run.value.report_browser_time_ms,
    );
    Ok(run)
}

async fn send_foxhound_hello<R, W>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    next_rpc_id: &mut u64,
    label: &str,
) -> Result<(), MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let id = *next_rpc_id;
    *next_rpc_id = next_rpc_id.saturating_add(1);
    let hello = rpc_call(
        lines,
        writer,
        id,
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
    check_rpc_ok(&hello, "hello", label)
}

#[expect(
    clippy::too_many_arguments,
    reason = "persistent JSON-RPC session crawl driver takes reader lines, writer, RPC id cursor, run_id, seed, settings, drain mode, start clock, and label"
)]
async fn drive_foxhound_crawl_on_session<R, W>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    next_rpc_id: &mut u64,
    run_id: &str,
    start_url: &str,
    settings: &Value,
    drain_mode: FoxhoundCrawlDrainMode,
    started: Instant,
    label: &str,
) -> Result<FoxhoundCrawlOutcome, MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let extraction = match drain_mode {
        FoxhoundCrawlDrainMode::Extraction(fmt) => json!({
            "formats": fmt.crawl_formats_json(),
            "follow": "scope",
        }),
        FoxhoundCrawlDrainMode::RenderedMarker => json!({
            "formats": {},
            "follow": "scope",
            "fields": {
                "script_marker": {
                    "locator": { "kind": "css", "selector": "ul.pages" },
                    "attribute": "data-rendered-marker",
                },
                "rendered_viewport": {
                    "locator": { "kind": "css", "selector": "ul.pages" },
                    "attribute": "data-rendered-viewport",
                },
            },
        }),
        FoxhoundCrawlDrainMode::RawOutcomes => json!({
            "formats": {},
            "follow": "scope",
        }),
    };

    let start_id = *next_rpc_id;
    *next_rpc_id = next_rpc_id.saturating_add(1);
    let start = rpc_call(
        lines,
        writer,
        start_id,
        "crawl.start",
        &json!({
            "run_id": run_id,
            "seeds": [{ "url": start_url, "label": "page" }],
            "datasets": [],
            "extraction": extraction,
            "settings": settings,
        }),
        label,
    )
    .await?;
    check_rpc_ok(&start, "crawl.start", label)?;

    let finish_id = *next_rpc_id;
    *next_rpc_id = next_rpc_id.saturating_add(1);
    let finish = rpc_call(
        lines,
        writer,
        finish_id,
        "run.finish",
        &json!({ "run_id": run_id }),
        label,
    )
    .await?;
    check_rpc_ok(&finish, "run.finish", label)?;

    let report = &finish["result"];
    if report["lifecycle"].as_str() != Some("finished") {
        return Err(MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("Foxhound crawl did not finish cleanly: {report}"),
        });
    }

    let succeeded = report["requests"]["succeeded"]
        .as_u64()
        .or_else(|| report["pages"]["succeeded"].as_u64())
        .or_else(|| report["counts"]["succeeded"].as_u64())
        .unwrap_or(0);
    let report_browser_time_ms = report["usage"]["browser_time"].as_u64().unwrap_or(0);
    let observed_sandbox = sandbox_condition_from_run_report(report);

    let (items, delivery_error, first_result_ms, last_consumed_ms) = match drain_mode {
        FoxhoundCrawlDrainMode::Extraction(requested_format) => {
            drain_foxhound_dataset_pages(
                lines,
                writer,
                next_rpc_id,
                run_id,
                requested_format,
                started,
                label,
            )
            .await
        }
        FoxhoundCrawlDrainMode::RenderedMarker => {
            drain_foxhound_rendered_pages(lines, writer, next_rpc_id, run_id, started, label).await
        }
        FoxhoundCrawlDrainMode::RawOutcomes => {
            drain_foxhound_raw_outcomes(lines, writer, next_rpc_id, run_id, started, label).await
        }
    };

    Ok(FoxhoundCrawlOutcome {
        succeeded,
        items,
        report_browser_time_ms,
        browser_launched: false,
        observed_sandbox,
        delivery_error,
        first_result_ms,
        last_consumed_ms,
    })
}

async fn drive_foxhound_crawl_with_mode<R, W>(
    reader: R,
    mut writer: W,
    start_url: &str,
    settings: &Value,
    drain_mode: FoxhoundCrawlDrainMode,
    started: Instant,
    label: &str,
) -> Result<FoxhoundCrawlOutcome, MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = BufReader::new(reader).lines();
    let mut next_rpc_id = 1_u64;
    send_foxhound_hello(&mut lines, &mut writer, &mut next_rpc_id, label).await?;
    let outcome = drive_foxhound_crawl_on_session(
        &mut lines,
        &mut writer,
        &mut next_rpc_id,
        "compare-layer3",
        start_url,
        settings,
        drain_mode,
        started,
        label,
    )
    .await;
    let _ = writer.shutdown().await;
    outcome
}

#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "preserved helper used by unit tests covering single-shot extraction/raw JSON-RPC drains"
    )
)]
#[expect(
    clippy::too_many_arguments,
    reason = "JSON-RPC crawl driver takes reader, writer, seed, settings, dataset drain toggle, extraction format, start clock, and diagnostic label"
)]
async fn drive_foxhound_crawl<R, W>(
    reader: R,
    writer: W,
    start_url: &str,
    settings: &Value,
    read_dataset: bool,
    requested_format: ExtractionFormat,
    started: Instant,
    label: &str,
) -> Result<FoxhoundCrawlOutcome, MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let drain_mode = if read_dataset {
        FoxhoundCrawlDrainMode::Extraction(requested_format)
    } else {
        FoxhoundCrawlDrainMode::RawOutcomes
    };
    drive_foxhound_crawl_with_mode(
        reader, writer, start_url, settings, drain_mode, started, label,
    )
    .await
}

type DrainResult = (Vec<AdapterItem>, Option<String>, Option<f64>, Option<f64>);

#[expect(
    clippy::too_many_arguments,
    reason = "generic RPC pager threads reader lines, writer, RPC id cursor, method, label, state, request builder, and page acceptor"
)]
async fn drain_rpc_pages<R, W, S, FReq, FAccept>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    next_rpc_id: &mut u64,
    method: &str,
    label: &str,
    state: &mut S,
    mut next_params: FReq,
    mut accept: FAccept,
) -> DrainResult
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    FReq: FnMut(&S) -> Result<Value, String>,
    FAccept: FnMut(
        &mut S,
        &Value,
    ) -> Result<Option<(Vec<AdapterItem>, Option<f64>, Option<f64>)>, String>,
{
    loop {
        let params = match next_params(state) {
            Ok(p) => p,
            Err(err) => return (Vec::new(), Some(err), None, None),
        };
        let rpc_id = *next_rpc_id;
        *next_rpc_id = next_rpc_id.saturating_add(1);
        let page_resp = match rpc_call(lines, writer, rpc_id, method, &params, label).await {
            Ok(resp) => resp,
            Err(err) => return (Vec::new(), Some(err.to_string()), None, None),
        };
        if let Err(err) = check_rpc_ok(&page_resp, method, label) {
            return (Vec::new(), Some(err.to_string()), None, None);
        }
        match accept(state, &page_resp) {
            Ok(Some((items, first, last))) => return (items, None, first, last),
            Ok(None) => {}
            Err(err) => return (Vec::new(), Some(err), None, None),
        }
    }
}

async fn drain_foxhound_dataset_pages<R, W>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    next_rpc_id: &mut u64,
    run_id: &str,
    requested_format: ExtractionFormat,
    started: Instant,
    label: &str,
) -> DrainResult
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut state = SnapshotDrainState::new(DATASET_PAGE_MAX_LIMIT, requested_format, started);
    drain_snapshot_state(lines, writer, next_rpc_id, run_id, label, &mut state).await
}

async fn drain_foxhound_rendered_pages<R, W>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    next_rpc_id: &mut u64,
    run_id: &str,
    started: Instant,
    label: &str,
) -> DrainResult
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut state = SnapshotDrainState::new_rendered(DATASET_PAGE_MAX_LIMIT, started);
    drain_snapshot_state(lines, writer, next_rpc_id, run_id, label, &mut state).await
}

async fn drain_snapshot_state<R, W>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    next_rpc_id: &mut u64,
    run_id: &str,
    label: &str,
    state: &mut SnapshotDrainState,
) -> DrainResult
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    drain_rpc_pages(
        lines,
        writer,
        next_rpc_id,
        "dataset.page",
        label,
        state,
        |s| {
            let page_req = s.next_request().map_err(|e| e.to_string())?;
            let mut params = serde_json::Map::new();
            params.insert("run_id".to_owned(), json!(run_id));
            params.insert("dataset".to_owned(), json!("pages"));
            params.insert("limit".to_owned(), json!(page_req.limit));
            if let Some(after_cursor) = page_req.after {
                params.insert("after".to_owned(), json!(after_cursor));
            }
            if let Some(fixed_through) = page_req.through {
                params.insert("through".to_owned(), json!(fixed_through));
            }
            Ok(Value::Object(params))
        },
        |s, reply| {
            s.accept_page(reply)
                .map(|done| done.map(|o| (o.items, o.first_result_ms, o.last_consumed_ms)))
                .map_err(|e| e.to_string())
        },
    )
    .await
}

async fn drain_foxhound_raw_outcomes<R, W>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    next_rpc_id: &mut u64,
    run_id: &str,
    started: Instant,
    label: &str,
) -> DrainResult
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut state = RawOutcomesDrainState::new(started);
    drain_rpc_pages(
        lines,
        writer,
        next_rpc_id,
        "run.outcomes",
        label,
        &mut state,
        |s| {
            let mut params = serde_json::Map::new();
            params.insert("run_id".to_owned(), json!(run_id));
            if let Some(after) = s.next_after() {
                params.insert("after".to_owned(), json!(after));
            }
            Ok(Value::Object(params))
        },
        |s, reply| {
            s.accept_page(reply)
                .map(|done| done.map(|o| (o.items, o.first_result_ms, o.last_consumed_ms)))
                .map_err(|e| e.to_string())
        },
    )
    .await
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
            delivery_timing: None,
            handler_calls: None,
            handled_mode: None,
            rendered_lifetime: None,
            container_pod: None,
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

    if crate::antibot_w8::is_w8_scenario(&spec.scenario) {
        return w8_antibot::execute_collie_w8_trial(spec, pg_addr, cfg.ablation_row);
    }

    if spec.scenario == "browser" {
        let label = "compare/collie/browser";
        let browsers_root = resolve_verified_first_party_browsers_path(spec, label)?;
        let page = if spec.seed_url.ends_with("/ads") {
            ColliePage::Ads
        } else {
            ColliePage::Plain
        };
        let site_ip = resolve_scenario_site_ip(spec, PAGE_LOAD_HOST, pg_addr)?;
        if let Some(shipped_bin) = spec_shipped_bin(spec, label)? {
            let home_dir = TempDir::new().map_err(|source| MicroError::Io {
                context: "creating temp home for Collie shipped browser trial".to_owned(),
                source,
            })?;
            let target_url = format!("http://{PAGE_LOAD_HOST}:{}{}", pg_addr.port(), page.path());
            let settings = cfg.ablation_row.run_settings_json(&site_ip);
            let wall_start = Instant::now();
            run_attached_engine(
                &shipped_bin,
                home_dir.path(),
                Some(&browsers_root),
                label,
                |stdout, stdin| drive_collie_jsonrpc(stdout, stdin, &target_url, &settings, label),
            )?;
            let elapsed_ms = wall_start.elapsed().as_secs_f64() * 1000.0;
            return Ok(AdapterTrialOutput {
                ok: true,
                error: None,
                pages_fetched: 1,
                items: vec![AdapterItem {
                    url: target_url,
                    status: 200,
                    title: None,
                    main_text: None,
                    format: None,
                    fields: None,
                    script_marker: None,
                    rendered_page: None,
                    bytes: 0,
                }],
                browser_launched: true,
                elapsed_ms,
                collie_actions: None,
                delivery_timing: None,
                handler_calls: None,
                handled_mode: None,
                rendered_lifetime: None,
                container_pod: None,
            });
        }
        let worker = run_collie_worker_with_site_ip(
            cfg.ablation_row,
            page,
            pg_addr,
            &site_ip,
            &browsers_root,
        )?;
        return Ok(AdapterTrialOutput {
            ok: worker.verified_results >= 1,
            error: None,
            pages_fetched: worker.verified_results,
            items: vec![AdapterItem {
                url: format!("http://{PAGE_LOAD_HOST}:{}{}", pg_addr.port(), page.path()),
                status: 200,
                title: None,
                main_text: None,
                format: None,
                fields: None,
                script_marker: None,
                rendered_page: None,
                bytes: worker.bytes_transferred,
            }],
            browser_launched: true,
            elapsed_ms: worker.wall_ms,
            collie_actions: None,
            delivery_timing: None,
            handler_calls: None,
            handled_mode: None,
            rendered_lifetime: None,
            container_pod: None,
        });
    }

    execute_collie_extraction(spec, pg_addr, cfg.ablation_row)
}

const COLLIE_EXTRACTION_RUN_ID: &str = "collie-extraction";

fn build_collie_extraction_settings(ablation_row: CollieRow, site_ip: &str, host: &str) -> Value {
    let resolved = ablation_row.resolved_settings();
    let mut resolve = serde_json::Map::new();
    resolve.insert(host.to_owned(), json!([site_ip]));
    let mut settings = json!({
        "network": { "resolve": resolve },
        "egress": { "private_ranges": [host] },
        "filter_lists": resolved["filter_lists"],
        "consent": { "handling": resolved["consent.handling"] },
        "live_view": { "hiding": resolved["live_view.hiding"] },
        "security": {
            "raw_cdp_egress_proxy": resolved["security.raw_cdp_egress_proxy"],
        },
        "action": {
            "force": resolved["action.force"],
        },
    });
    if !resolved["session.page_check"].is_null() {
        settings["session"] = json!({ "page_check": resolved["session.page_check"] });
    }
    settings
}

fn collie_extraction_urls(
    spec: &AdapterTrialSpec,
    pg_addr: SocketAddr,
) -> Result<(String, Vec<String>), MicroError> {
    let parsed_seed = Url::parse(&spec.seed_url)
        .map_err(|err| MicroError::InvalidArgument(format!("invalid seed_url: {err}")))?;
    let host = parsed_seed
        .host_str()
        .unwrap_or("article.localhost")
        .to_owned();
    let port = pg_addr.port();
    let total = spec.expected_pages.max(1);
    let urls = if parsed_seed.path().starts_with("/sites/") {
        (1..=total)
            .map(|idx| format!("http://{host}:{port}/sites/{total}/{idx}"))
            .collect()
    } else {
        vec![spec.seed_url.clone()]
    };
    Ok((host, urls))
}

fn execute_collie_extraction(
    spec: &AdapterTrialSpec,
    pg_addr: SocketAddr,
    ablation_row: CollieRow,
) -> Result<AdapterTrialOutput, MicroError> {
    let label = "compare/collie/extraction";
    let browsers_root = resolve_verified_first_party_browsers_path(spec, label)?;
    let (host, urls) = collie_extraction_urls(spec, pg_addr)?;
    let site_ip = resolve_scenario_site_ip(spec, &host, pg_addr)?;
    let settings = build_collie_extraction_settings(ablation_row, &site_ip, &host);

    let home_dir = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp home for Collie extraction trial".to_owned(),
        source,
    })?;
    let (items, browser_launched) = if let Some(shipped_bin) = spec_shipped_bin(spec, label)? {
        let items = run_attached_engine(
            &shipped_bin,
            home_dir.path(),
            Some(&browsers_root),
            label,
            |stdout, stdin| drive_collie_extraction_jsonrpc(stdout, stdin, &urls, &settings, label),
        )?;
        let launched = !items.is_empty();
        (items, launched)
    } else {
        let (engine, work, vfs) = build_linked_collie_engine(label)?;

        let deps =
            build_linked_engine_deps(home_dir.path(), Some(&browsers_root), &vfs, &work, 4174);

        let items = run_host_sized_in_memory_engine(
            engine,
            deps,
            label,
            "dialing linked Collie engine failed",
            |reader, writer| {
                drive_collie_extraction_jsonrpc(reader, writer, &urls, &settings, label)
            },
        )?;
        let launched = linked_browser_launched(&work, 0);
        (items, launched)
    };
    let pages_fetched = items.len() as u64;

    Ok(AdapterTrialOutput {
        ok: pages_fetched >= spec.expected_pages,
        error: if pages_fetched >= spec.expected_pages {
            None
        } else {
            Some(format!(
                "Collie extracted {pages_fetched}/{} pages",
                spec.expected_pages
            ))
        },
        pages_fetched,
        items,
        browser_launched,
        elapsed_ms: 0.0,
        collie_actions: None,
        delivery_timing: None,
        handler_calls: None,
        handled_mode: None,
        rendered_lifetime: None,
        container_pod: None,
    })
}

async fn drive_collie_extraction_jsonrpc<R, W>(
    reader: R,
    mut writer: W,
    urls: &[String],
    settings: &Value,
    label: &str,
) -> Result<Vec<AdapterItem>, MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (mut lines, mut next_id, page_id) = open_collie_run_page(
        reader,
        &mut writer,
        COLLIE_EXTRACTION_RUN_ID,
        settings,
        label,
    )
    .await?;

    let mut items = Vec::with_capacity(urls.len());
    for url in urls {
        if let Some(item) =
            extract_single_collie_page(&mut lines, &mut writer, &mut next_id, &page_id, url, label)
                .await?
        {
            items.push(item);
        }
    }

    let finished = rpc_call(
        &mut lines,
        &mut writer,
        next_id,
        "run.finish",
        &json!({ "run_id": COLLIE_EXTRACTION_RUN_ID }),
        label,
    )
    .await?;
    check_rpc_ok(&finished, "run.finish", label)?;

    let _ = writer.shutdown().await;
    Ok(items)
}

async fn extract_single_collie_page<R, W>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    next_id: &mut u64,
    page_id: &str,
    url: &str,
    label: &str,
) -> Result<Option<AdapterItem>, MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let navigated = rpc_call(
        lines,
        writer,
        *next_id,
        "page.goto",
        &json!({
            "page_id": page_id,
            "url": url,
            "wait_until": "load",
        }),
        label,
    )
    .await?;
    *next_id += 1;
    check_rpc_ok(&navigated, "page.goto", label)?;

    let status = navigated["result"]["response"]["status"]
        .as_u64()
        .and_then(|code| u16::try_from(code).ok())
        .unwrap_or(200);
    if status != 200 {
        return Ok(None);
    }

    let formats_reply = rpc_call(
        lines,
        writer,
        *next_id,
        "page.formats",
        &json!({
            "page_id": page_id,
            "formats": { "text": true, "metadata": true },
        }),
        label,
    )
    .await?;
    *next_id += 1;
    check_rpc_ok(&formats_reply, "page.formats", label)?;

    let final_url = formats_reply["result"]["url"]
        .as_str()
        .filter(|u| !u.is_empty())
        .unwrap_or(url)
        .to_owned();
    let title = formats_reply["result"]["metadata"]["title"]
        .as_str()
        .map(str::to_owned);
    let main_text = formats_reply["result"]["text"].as_str().map(str::to_owned);
    let bytes = main_text.as_deref().map_or(0, str::len) as u64;
    Ok(Some(AdapterItem {
        url: final_url,
        status,
        title,
        main_text,
        format: Some("text".to_owned()),
        fields: None,
        script_marker: None,
        rendered_page: None,
        bytes,
    }))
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
                        "run.outcomes" => json!({
                            "outcomes": (1..=5_u64).map(|n| json!({
                                "position": n,
                                "request": { "id": format!("r{n}"), "url": format!("http://rendered.localhost:8080/sites/5/{n}"), "label": "page", "depth": 1 },
                                "attempts": 1,
                                "errors": [],
                                "ended_at": "2026-12-13T00:00:00Z",
                                "kind": "succeeded",
                                "records": []
                            })).collect::<Vec<_>>(),
                            "next": 5,
                            "ended": true,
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
                ExtractionFormat::Text,
                Instant::now(),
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
                        "run.outcomes" => json!({
                            "outcomes": [],
                            "next": 0,
                            "ended": true,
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
            });

            let (cli_r, cli_w) = tokio::io::split(client_io);
            let outcome = drive_foxhound_crawl(
                cli_r,
                cli_w,
                "http://rendered.localhost:8080/sites/5/1",
                &json!({}),
                false,
                ExtractionFormat::Text,
                Instant::now(),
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
        use goodfetch_engine::browser_cache::{BuildPlatform, Platform};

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
                ExtractionFormat::Text,
                Instant::now(),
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

    #[test]
    fn foxhound_runtime_sizes_tokio_workers_to_host_parallelism() {
        let expected = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        assert_eq!(
            foxhound_tokio_worker_threads(),
            expected,
            "Foxhound first-party adapter must match host parallelism instead of hardcoding 2 workers"
        );
        let runtime = build_foxhound_runtime("test/foxhound-workers").expect("build runtime");
        assert_eq!(
            runtime.handle().metrics().num_workers(),
            expected,
            "Foxhound Tokio runtime worker pool must match host core count"
        );
    }

    #[test]
    fn foxhound_auto_scenario_uses_real_auto_fetch_tier_on_both_axes() {
        let hosts = vec!["realistic.localhost".to_owned()];
        let auto_matched = foxhound_settings_for_scenario(
            "auto",
            GuaranteeAxis::Matched,
            "127.0.0.1",
            &hosts,
            8,
            EngineTransportMode::Linked,
        );
        assert_eq!(auto_matched.fetch_tier, "auto");
        assert_eq!(auto_matched.settings_json["fetch"]["tier"], "auto");
        assert_eq!(auto_matched.durability, "off");
        assert!(auto_matched.tls_aligned);

        let auto_default = foxhound_settings_for_scenario(
            "auto",
            GuaranteeAxis::Default,
            "127.0.0.1",
            &hosts,
            8,
            EngineTransportMode::Linked,
        );
        assert_eq!(auto_default.fetch_tier, "auto");
        assert_eq!(auto_default.settings_json["fetch"]["tier"], "auto");
        assert_eq!(auto_default.durability, "batch");

        assert!(foxhound_tier_needs_browser("auto"));
        assert!(foxhound_tier_needs_browser("browser"));
        assert!(!foxhound_tier_needs_browser("http"));
    }

    #[test]
    fn foxhound_rendered_matched_disables_filter_lists_for_browser_parity() {
        let hosts = vec!["rendered.localhost".to_owned()];
        let matched = foxhound_settings_for_scenario(
            "rendered",
            GuaranteeAxis::Matched,
            "127.0.0.1",
            &hosts,
            6,
            EngineTransportMode::Linked,
        );
        assert_eq!(
            matched.settings_json["filter_lists"],
            json!({ "ads": false, "trackers": false, "annoyances": false }),
            "rendered Matched must disable filter_lists for parity with competitor browsers"
        );

        let default_axis = foxhound_settings_for_scenario(
            "rendered",
            GuaranteeAxis::Default,
            "127.0.0.1",
            &hosts,
            6,
            EngineTransportMode::Linked,
        );
        assert_eq!(
            default_axis.settings_json["filter_lists"],
            json!({ "ads": true, "trackers": true, "annoyances": true }),
            "rendered Default must retain Goodfetch default filter_lists"
        );
    }

    #[test]
    fn collie_extraction_settings_respect_matched_and_default_axes() {
        let matched =
            build_collie_extraction_settings(CollieRow::Row0, "127.0.0.1", "article.localhost");
        assert_eq!(
            matched["network"]["resolve"]["article.localhost"],
            json!(["127.0.0.1"])
        );
        assert_eq!(
            matched["egress"]["private_ranges"],
            json!(["article.localhost"])
        );
        assert_eq!(
            matched["filter_lists"],
            json!({ "ads": false, "trackers": false, "annoyances": false })
        );
        assert_eq!(matched["consent"]["handling"], "off");
        assert_eq!(matched["action"]["force"], true);

        let default_settings =
            build_collie_extraction_settings(CollieRow::Default, "127.0.0.1", "article.localhost");
        assert_eq!(
            default_settings["filter_lists"],
            json!({ "ads": true, "trackers": true, "annoyances": true })
        );
        assert_eq!(default_settings["action"]["force"], false);
    }

    #[test]
    fn drive_collie_extraction_jsonrpc_uses_collie_page_goto_and_formats() {
        let matched =
            build_collie_extraction_settings(CollieRow::Row0, "127.0.0.1", "article.localhost");
        let runtime = build_runtime("collie-extract-rpc-test", 2, 1).expect("runtime");
        runtime.block_on(async {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (srv_r, mut srv_w) = tokio::io::split(server_io);
            let mut srv_set = JoinSet::new();
            srv_set.spawn(async move {
                let mut lines = BufReader::new(srv_r).lines();
                let mut methods = Vec::new();
                let mut last_url = String::new();
                let mut formats_requests = Vec::new();
                while let Ok(Some(line)) = lines.next_line().await {
                    let msg: Value = serde_json::from_str(&line).expect("valid JSON-RPC");
                    let id = msg["id"].clone();
                    let method = msg["method"].as_str().expect("method").to_owned();
                    methods.push(method.clone());
                    let result = match method.as_str() {
                        "hello" => {
                            assert_eq!(msg["params"]["needs"], "collie");
                            json!({})
                        }
                        "run.new_page" => json!({ "page_id": "page-1" }),
                        "page.goto" => {
                            last_url = msg["params"]["url"]
                                .as_str()
                                .expect("page.goto url")
                                .to_owned();
                            json!({ "response": { "url": last_url, "status": 200, "status_text": "OK" } })
                        }
                        "page.formats" => {
                            formats_requests.push(msg["params"]["formats"].clone());
                            let idx = if last_url.ends_with("/1") { "1" } else { "2" };
                            json!({
                                "url": last_url,
                                "base_url": last_url,
                                "main_content": "found",
                                "text": format!("Full body paragraph for article {idx}."),
                                "metadata": { "title": format!("Article Title {idx}") }
                            })
                        }
                        _ => json!({}),
                    };
                    let reply = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                    srv_w
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .expect("write reply");
                    srv_w.flush().await.expect("flush reply");
                }
                (methods, formats_requests)
            });

            let urls = vec![
                "http://article.localhost:8080/sites/2/1".to_owned(),
                "http://article.localhost:8080/sites/2/2".to_owned(),
            ];
            let (cli_r, cli_w) = tokio::io::split(client_io);
            let items =
                drive_collie_extraction_jsonrpc(cli_r, cli_w, &urls, &matched, "test/collie-extract")
                    .await
                    .expect("drive_collie_extraction_jsonrpc succeeds");

            assert_eq!(items.len(), 2);
            assert_eq!(items[0].url, urls[0]);
            assert_eq!(items[0].status, 200);
            assert_eq!(items[0].title.as_deref(), Some("Article Title 1"));
            assert_eq!(
                items[0].main_text.as_deref(),
                Some("Full body paragraph for article 1.")
            );
            assert_eq!(items[0].bytes, "Full body paragraph for article 1.".len() as u64);
            assert_eq!(items[1].url, urls[1]);
            assert_eq!(items[1].title.as_deref(), Some("Article Title 2"));

            let (methods, formats_requests) = srv_set
                .join_next()
                .await
                .expect("server joined")
                .expect("server task ok");
            assert_eq!(
                methods,
                vec![
                    "hello", "run.start", "run.new_page",
                    "page.goto", "page.formats",
                    "page.goto", "page.formats",
                    "run.finish",
                ]
            );
            assert_eq!(
                formats_requests,
                vec![
                    json!({ "text": true, "metadata": true }),
                    json!({ "text": true, "metadata": true }),
                ]
            );
        });
    }

    #[cfg(unix)]
    fn write_executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        // Write via a short-lived child shell so the multi-threaded test runner
        // never holds a writable fd to the executable inode across parallel forks (ETXTBSY).
        let status = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "printf '%s' \"$2\" > \"$1\" && chmod 0755 \"$1\"",
                "--",
                &path.to_string_lossy(),
                body,
            ])
            .status()
            .expect("create executable test script");
        assert!(status.success(), "create test script exited {status}");
        path
    }

    #[cfg(unix)]
    #[test]
    fn run_attached_engine_strips_inherited_goodfetch_env() {
        const CHILD_MARKER: &str = "GOODFETCH_TEST_ATTACHED_ENV_CHILD";
        const TEST_NAME: &str =
            "first_party::tests::run_attached_engine_strips_inherited_goodfetch_env";

        if std::env::var_os(CHILD_MARKER).is_none() {
            let exe = std::env::current_exe().expect("current test executable");
            let output = std::process::Command::new(exe)
                .args(["--exact", TEST_NAME, "--nocapture"])
                .env(CHILD_MARKER, "1")
                .env("GOODFETCH_BENCH_ALLOCATOR", "system")
                .env("GOODFETCH_PGO", "off")
                .env("GOODFETCH_EXPECTED_CHROME_VERSION", "146.0.7680.153")
                .env("GOODFETCH_SLOT_ENV", "1")
                .env("GOODFETCH_BROWSERS_PATH", "/stale/inherited/browsers")
                .output()
                .expect("spawn isolated env child test");
            let stdout_text = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "isolated env child test failed (status={}):\nstdout:\n{stdout_text}\nstderr:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr),
            );
            assert!(
                stdout_text.contains("1 passed"),
                "isolated env child test must execute exactly 1 test (prevents silent 0-test pass on rename):\n{stdout_text}"
            );
            return;
        }

        // Verify the parent process really carries the inherited GOODFETCH_* variables.
        assert_eq!(
            std::env::var("GOODFETCH_BENCH_ALLOCATOR").as_deref(),
            Ok("system")
        );
        assert_eq!(std::env::var("GOODFETCH_PGO").as_deref(), Ok("off"));
        assert_eq!(
            std::env::var("GOODFETCH_EXPECTED_CHROME_VERSION").as_deref(),
            Ok("146.0.7680.153")
        );
        assert_eq!(std::env::var("GOODFETCH_SLOT_ENV").as_deref(), Ok("1"));
        assert_eq!(
            std::env::var("GOODFETCH_BROWSERS_PATH").as_deref(),
            Ok("/stale/inherited/browsers")
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let home_dir = dir.path().join("home");
        let browsers_dir = dir.path().join("browsers");
        std::fs::create_dir_all(&home_dir).expect("create home");
        std::fs::create_dir_all(&browsers_dir).expect("create browsers");

        let dump_script = write_executable_script(
            dir.path(),
            "dump-goodfetch-env.sh",
            "#!/bin/sh\nenv | grep '^GOODFETCH_' | sort\n",
        );

        let read_stdout_lines =
            |stdout: tokio::process::ChildStdout, _stdin: tokio::process::ChildStdin| async move {
                let mut lines = BufReader::new(stdout).lines();
                let mut out = Vec::new();
                while let Some(line) = lines.next_line().await.map_err(|source| MicroError::Io {
                    context: "reading test script stdout".to_owned(),
                    source,
                })? {
                    out.push(line);
                }
                Ok(out)
            };

        // Explicit browsers_path -> ONLY GOODFETCH_HOME + GOODFETCH_BROWSERS_PATH.
        let with_browsers = run_attached_engine(
            &dump_script,
            &home_dir,
            Some(&browsers_dir),
            "test-env-with-browsers",
            read_stdout_lines,
        )
        .expect("run_attached_engine with browsers_path succeeds");
        assert_eq!(
            with_browsers,
            vec![
                format!("GOODFETCH_BROWSERS_PATH={}", browsers_dir.display()),
                format!("GOODFETCH_HOME={}", home_dir.display()),
            ],
            "child must receive ONLY GOODFETCH_HOME and GOODFETCH_BROWSERS_PATH"
        );

        // browsers_path = None -> ONLY GOODFETCH_HOME (inherited GOODFETCH_BROWSERS_PATH stripped too).
        let without_browsers = run_attached_engine(
            &dump_script,
            &home_dir,
            None,
            "test-env-without-browsers",
            read_stdout_lines,
        )
        .expect("run_attached_engine without browsers_path succeeds");
        assert_eq!(
            without_browsers,
            vec![format!("GOODFETCH_HOME={}", home_dir.display())],
            "child must receive ONLY GOODFETCH_HOME when browsers_path is None"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_attached_engine_surfaces_bounded_stderr_on_early_exit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home_dir = dir.path().join("home");
        std::fs::create_dir_all(&home_dir).expect("create home");

        // Early exit with stderr -> stderr text surfaces in the error message.
        let fail_script = write_executable_script(
            dir.path(),
            "fail-stderr.sh",
            "#!/bin/sh\nprintf 'error: setting_unknown: GOODFETCH_BENCH_ALLOCATOR\\n' >&2\nexit 1\n",
        );
        let early_exit_err = run_attached_engine(
            &fail_script,
            &home_dir,
            None,
            "test-stderr-early-exit",
            |stdout, _stdin| async move {
                let mut lines = BufReader::new(stdout).lines();
                if lines
                    .next_line()
                    .await
                    .map_err(|source| MicroError::Io {
                        context: "reading stdout".to_owned(),
                        source,
                    })?
                    .is_none()
                {
                    return Err(MicroError::WorkerFailed {
                        brick: "test-stderr-early-exit".to_owned(),
                        detail: "engine closed before hello reply".to_owned(),
                    });
                }
                Ok(())
            },
        )
        .expect_err("early exit must return error");
        let early_msg = early_exit_err.to_string();
        assert!(
            early_msg.contains("engine closed before hello reply"),
            "error must preserve drive failure detail: {early_msg}"
        );
        assert!(
            early_msg.contains("setting_unknown: GOODFETCH_BENCH_ALLOCATOR"),
            "error must include child stderr on early exit: {early_msg}"
        );

        // Oversized stderr is bounded to a 4 KiB tail preserving the end marker.
        let big_stderr_script = write_executable_script(
            dir.path(),
            "big-stderr.sh",
            "#!/bin/sh\nhead -c 8192 /dev/zero | tr '\\0' 'A' >&2\nprintf '\\nTAIL_MARKER_BOUNDED_4096\\n' >&2\nexit 1\n",
        );
        let bounded_err = run_attached_engine(
            &big_stderr_script,
            &home_dir,
            None,
            "test-stderr-bounded",
            |stdout, _stdin| async move {
                let mut lines = BufReader::new(stdout).lines();
                let _ = lines.next_line().await;
                Err::<(), MicroError>(MicroError::WorkerFailed {
                    brick: "test-stderr-bounded".to_owned(),
                    detail: "engine closed before hello reply".to_owned(),
                })
            },
        )
        .expect_err("big stderr early exit must return error");
        let bounded_msg = bounded_err.to_string();
        assert!(
            bounded_msg.contains("TAIL_MARKER_BOUNDED_4096"),
            "bounded stderr tail must preserve trailing error text: {bounded_msg}"
        );
        assert!(
            bounded_msg.len() <= 4608,
            "bounded stderr error must cap stderr tail near 4 KiB, got {} bytes",
            bounded_msg.len()
        );
    }

    #[test]
    fn drive_foxhound_crawl_drains_1002_page_snapshot() {
        let rt = build_foxhound_runtime("test-drive-drain-1002").expect("rt");
        let outcome = rt.block_on(async {
            let (client_io, server_io) = tokio::io::duplex(256 * 1024);
            let (client_r, client_w) = tokio::io::split(client_io);
            let (server_r, mut server_w) = tokio::io::split(server_io);

            let mut srv_set = JoinSet::new();
            srv_set.spawn(async move {
                let mut lines = BufReader::new(server_r).lines();
                let mut saw_page2_through = None;
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: Value = serde_json::from_str(&line).expect("req json");
                    let id = req["id"].as_u64().expect("id");
                    let method = req["method"].as_str().expect("method");
                    let reply = match method {
                        "hello" | "crawl.start" => {
                            json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                        }
                        "run.finish" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "lifecycle": "finished", "requests": { "succeeded": 1002 } }
                        }),
                        "dataset.page" => {
                            let after = req["params"].get("after").and_then(Value::as_u64);
                            let through = req["params"].get("through").and_then(Value::as_u64);
                            if after.is_some() {
                                saw_page2_through = through;
                            }
                            let bound = through.unwrap_or(1002);
                            let start = after.map_or(1, |a| a + 1);
                            let end = (start + 999).min(bound);
                            let records: Vec<Value> = (start..=end)
                                .map(|n| {
                                    json!({
                                        "number": n,
                                        "url": format!("http://article.localhost:8080/sites/1002/{n}"),
                                        "value": {
                                            "url": format!("http://article.localhost:8080/sites/1002/{n}"),
                                            "metadata": { "title": format!("Item {n}") },
                                            "text": format!("Item {n} is piece number {n} of the catalogue.")
                                        }
                                    })
                                })
                                .collect();
                            let next = (end < bound).then_some(end);
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "records": records, "through": bound, "next": next }
                            })
                        }
                        other => panic!("unexpected rpc method {other}"),
                    };
                    let mut encoded = serde_json::to_string(&reply).expect("encode");
                    encoded.push('\n');
                    server_w.write_all(encoded.as_bytes()).await.expect("write");
                    server_w.flush().await.expect("flush");
                }
                saw_page2_through
            });

            let started = Instant::now();
            let outcome = drive_foxhound_crawl(
                client_r,
                client_w,
                "http://article.localhost:8080/sites/1002/1",
                &json!({}),
                true,
                ExtractionFormat::Text,
                started,
                "test-1002",
            )
            .await
            .expect("drive_foxhound_crawl must succeed");
            let saw_page2_through = srv_set
                .join_next()
                .await
                .expect("server joined")
                .expect("server task ok");
            (outcome, saw_page2_through)
        });

        assert_eq!(outcome.1, Some(1002), "page 2 must pin through=1002");
        assert_eq!(outcome.0.succeeded, 1002);
        assert_eq!(outcome.0.items.len(), 1002);
        assert_eq!(outcome.0.delivery_error, None);
        assert!(outcome.0.first_result_ms.is_some());
        assert!(outcome.0.last_consumed_ms.is_some());
    }

    #[test]
    fn drive_foxhound_crawl_preserves_fetch_count_on_delivery_failure() {
        let rt = build_foxhound_runtime("test-drive-drain-fail").expect("rt");
        let failed = rt.block_on(async {
            let (client_io, server_io) = tokio::io::duplex(256 * 1024);
            let (client_r, client_w) = tokio::io::split(client_io);
            let (server_r, mut server_w) = tokio::io::split(server_io);

            let mut srv_set = JoinSet::new();
            srv_set.spawn(async move {
                let mut lines = BufReader::new(server_r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: Value = serde_json::from_str(&line).expect("req json");
                    let id = req["id"].as_u64().expect("id");
                    let method = req["method"].as_str().expect("method");
                    let reply = match method {
                        "hello" | "crawl.start" => {
                            json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                        }
                        "run.finish" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "lifecycle": "finished", "requests": { "succeeded": 1001 } }
                        }),
                        "dataset.page" => {
                            let records: Vec<Value> = (1..=1000)
                                .map(|n| {
                                    json!({
                                        "number": n,
                                        "url": format!("http://article.localhost:8080/sites/1001/{n}"),
                                        "value": {
                                            "url": format!("http://article.localhost:8080/sites/1001/{n}"),
                                            "text": format!("Item {n}")
                                        }
                                    })
                                })
                                .collect();
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "records": records, "through": 1001, "next": null }
                            })
                        }
                        other => panic!("unexpected rpc method {other}"),
                    };
                    let mut encoded = serde_json::to_string(&reply).expect("encode");
                    encoded.push('\n');
                    server_w.write_all(encoded.as_bytes()).await.expect("write");
                    server_w.flush().await.expect("flush");
                }
            });

            let outcome = drive_foxhound_crawl(
                client_r,
                client_w,
                "http://article.localhost:8080/sites/1001/1",
                &json!({}),
                true,
                ExtractionFormat::Text,
                Instant::now(),
                "test-1001-broken",
            )
            .await
            .expect("drive returns outcome preserving fetch count");
            let _ = srv_set.join_next().await;
            outcome
        });

        assert_eq!(
            failed.succeeded, 1001,
            "observed fetch count must be preserved when delivery fails"
        );
        assert!(
            failed
                .delivery_error
                .as_deref()
                .is_some_and(|e| e.contains("omitted continuation")),
            "expected missing continuation error, got {:?}",
            failed.delivery_error
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "in-memory JSON-RPC mock server drives hello, crawl.start, run.finish, and 4 pages of run.outcomes"
    )]
    fn drive_foxhound_crawl_drains_1001_raw_outcomes_without_dataset_records() {
        let rt = build_foxhound_runtime("test-drive-raw-1001").expect("rt");
        let (outcome, saw_dataset_page) = rt.block_on(async {
            let (client_io, server_io) = tokio::io::duplex(256 * 1024);
            let (client_r, client_w) = tokio::io::split(client_io);
            let (server_r, mut server_w) = tokio::io::split(server_io);

            let mut srv_set = JoinSet::new();
            srv_set.spawn(async move {
                let mut lines = BufReader::new(server_r).lines();
                let mut saw_dataset_page = false;
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: Value = serde_json::from_str(&line).expect("req json");
                    let id = req["id"].as_u64().expect("id");
                    let method = req["method"].as_str().expect("method");
                    let reply = match method {
                        "hello" | "crawl.start" => {
                            json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                        }
                        "run.finish" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "lifecycle": "finished", "requests": { "succeeded": 1001 } }
                        }),
                        "run.outcomes" => {
                            let after = req["params"]
                                .get("after")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let start = after + 1;
                            let end = (start + 255).min(1_001);
                            let outcomes: Vec<Value> = (start..=end)
                                .map(|n| {
                                    json!({
                                        "position": n,
                                        "request": {
                                            "id": format!("r{n}"),
                                            "url": format!("http://realistic.localhost:8080/sites/1001/{n}"),
                                            "label": "page",
                                            "depth": 1
                                        },
                                        "attempts": 1,
                                        "errors": [],
                                        "ended_at": "2026-12-13T00:00:00Z",
                                        "kind": "succeeded",
                                        "records": []
                                    })
                                })
                                .collect();
                            let ended = end == 1_001;
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "outcomes": outcomes, "next": end, "ended": ended }
                            })
                        }
                        "dataset.page" => {
                            saw_dataset_page = true;
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "records": [], "through": 0 } })
                        }
                        other => panic!("unexpected rpc method {other}"),
                    };
                    let mut encoded = serde_json::to_string(&reply).expect("encode");
                    encoded.push('\n');
                    server_w.write_all(encoded.as_bytes()).await.expect("write");
                    server_w.flush().await.expect("flush");
                }
                saw_dataset_page
            });

            let outcome = drive_foxhound_crawl(
                client_r,
                client_w,
                "http://realistic.localhost:8080/sites/1001/1",
                &json!({}),
                false,
                ExtractionFormat::Text,
                Instant::now(),
                "test-raw-1001",
            )
            .await
            .expect("drive_foxhound_crawl raw succeeds");
            let saw_dataset_page = srv_set
                .join_next()
                .await
                .expect("server joined")
                .expect("server task ok");
            (outcome, saw_dataset_page)
        });

        assert!(
            !saw_dataset_page,
            "raw visits must not require dataset.page article Records"
        );
        assert_eq!(outcome.succeeded, 1_001);
        assert_eq!(outcome.items.len(), 1_001);
        assert!(
            outcome
                .items
                .iter()
                .all(|i| i.title.is_none() && i.main_text.is_none())
        );
        assert_eq!(outcome.delivery_error, None);
        assert!(outcome.first_result_ms.is_some());
        assert!(outcome.last_consumed_ms.is_some());
    }

    #[test]
    fn foxhound_handled_settings_keep_default_auto_pace_and_matched_http_only() {
        let hosts = vec!["article.localhost".to_owned()];

        let matched = foxhound_settings_for_scenario(
            "handled",
            GuaranteeAxis::Matched,
            "127.0.0.1",
            &hosts,
            8,
            EngineTransportMode::Attached,
        );
        assert_eq!(matched.fetch_tier, "http");
        assert_eq!(matched.durability, "off");
        assert!(!matched.respect_robots_txt);
        assert_eq!(matched.politeness_sharing, "run");
        assert_eq!(matched.settings_json["fetch"]["tier"], "http");
        assert_eq!(matched.settings_json["dataset"]["records"], true);
        assert_eq!(matched.settings_json["consent"]["handling"], "off");
        assert_eq!(matched.settings_json["politeness"]["domain"]["delay"], 0);
        assert!(
            matched.settings_json["politeness"]["domain"]["concurrency"].is_null(),
            "Matched handled should uncap per-domain politeness concurrency"
        );

        let default_axis = foxhound_settings_for_scenario(
            "handled",
            GuaranteeAxis::Default,
            "127.0.0.1",
            &hosts,
            8,
            EngineTransportMode::Attached,
        );
        assert_eq!(default_axis.fetch_tier, "auto");
        assert_eq!(default_axis.durability, "batch");
        assert!(default_axis.respect_robots_txt);
        assert_eq!(default_axis.politeness_sharing, "shared");
        assert_eq!(default_axis.settings_json["fetch"]["tier"], "auto");
        assert_eq!(default_axis.settings_json["dataset"]["records"], true);
        assert_eq!(
            default_axis.settings_json["politeness"]["domain"]["concurrency"],
            8
        );
        assert!(
            default_axis.settings_json.get("consent").is_none(),
            "Default handled must preserve automatic consent default"
        );

        let raw_matched = foxhound_settings_for_scenario(
            "raw",
            GuaranteeAxis::Matched,
            "127.0.0.1",
            &["realistic.localhost".to_owned()],
            8,
            EngineTransportMode::Linked,
        );
        assert_eq!(raw_matched.settings_json["dataset"]["records"], false);
    }

    #[test]
    fn drive_foxhound_crawl_drains_rendered_leaf_script_markers() {
        let rt = build_foxhound_runtime("test/rendered-marker").expect("runtime");
        let (outcome, saw_marker_field) = rt.block_on(async {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (client_r, client_w) = tokio::io::split(client_io);
            let (server_r, mut server_w) = tokio::io::split(server_io);

            let mut srv = JoinSet::new();
            srv.spawn(async move {
                let mut lines = BufReader::new(server_r).lines();
                let mut saw_marker_field = false;
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: Value = serde_json::from_str(&line).expect("req json");
                    let id = req["id"].as_u64().expect("id");
                    let method = req["method"].as_str().expect("method");
                    let reply = match method {
                        "hello" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                        "crawl.start" => {
                            saw_marker_field = req["params"]["extraction"]["fields"]
                                ["script_marker"]["attribute"]
                                .as_str()
                                == Some("data-rendered-marker")
                                && req["params"]["extraction"]["fields"]["rendered_viewport"]
                                    ["attribute"]
                                    .as_str()
                                    == Some("data-rendered-viewport");
                            json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                        }
                        "run.finish" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "lifecycle": "finished",
                                "requests": { "succeeded": 5 },
                                "usage": { "browser_time": 42 },
                                "weakened": [],
                            }
                        }),
                        "dataset.page" => {
                            let records: Vec<Value> = (1..=5_u64)
                                .map(|p| {
                                    json!({
                                        "number": p,
                                        "url": format!("http://rendered.localhost:8080/sites/5/{p}"),
                                        "value": {
                                            "script_marker": crate::witness::rendered::expected_rendered_script_marker(5, p),
                                            "rendered_viewport": "1280x720",
                                        }
                                    })
                                })
                                .collect();
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "through": 5, "next": Value::Null, "records": records }
                            })
                        }
                        other => panic!("unexpected rpc method {other}"),
                    };
                    let mut encoded = serde_json::to_string(&reply).expect("encode");
                    encoded.push('\n');
                    server_w.write_all(encoded.as_bytes()).await.expect("write");
                    server_w.flush().await.expect("flush");
                }
                saw_marker_field
            });

            let outcome = drive_foxhound_crawl_with_mode(
                client_r,
                client_w,
                "http://rendered.localhost:8080/sites/5/1",
                &json!({}),
                FoxhoundCrawlDrainMode::RenderedMarker,
                Instant::now(),
                "test/rendered-marker",
            )
            .await
            .expect("rendered drain succeeds");
            let saw_marker_field = srv.join_next().await.expect("server").expect("join");
            (outcome, saw_marker_field)
        });
        assert!(
            saw_marker_field,
            "rendered crawl must request data-rendered-marker field"
        );
        assert_eq!(outcome.items.len(), 5);
        assert_eq!(
            outcome.items[4].script_marker.as_deref(),
            Some("rendered:5:5:S-0000005"),
            "leaf page 5 must carry its rendered script marker"
        );
        assert_eq!(
            outcome.items[4]
                .rendered_page
                .as_ref()
                .and_then(|p| p.viewport),
            Some(ViewportSize {
                width: 1280,
                height: 720,
            }),
            "leaf page 5 must carry DOM-observed viewport"
        );
        assert_eq!(outcome.observed_sandbox, SandboxCondition::Full);
    }

    fn rendered_spec_with_mismatched_expectations() -> AdapterTrialSpec {
        let mut extra = BTreeMap::new();
        extra.insert("expected_account".to_owned(), json!("other-account"));
        extra.insert(
            "expected_viewport".to_owned(),
            json!({ "width": 1920, "height": 1080 }),
        );
        extra.insert("require_sandbox".to_owned(), json!(true));
        extra.insert("page_cache".to_owned(), json!("cold"));
        AdapterTrialSpec {
            scenario: "rendered".to_owned(),
            seed_url: "http://rendered.localhost:8080/sites/1/1".to_owned(),
            proving_ground_addr: "127.0.0.1:8080".to_owned(),
            expected_pages: 1,
            concurrency: 2,
            compile_axis: crate::competitor::CompileAxis::Base,
            guarantee_axis: GuaranteeAxis::Matched,
            profile_name: "base-matched".to_owned(),
            respect_robots: false,
            render_js: true,
            extract_main_content: false,
            timeout_ms: 10_000,
            extra,
        }
    }

    #[test]
    fn foxhound_rendered_settings_and_page_evidence_never_echo_expected_fields() {
        let mut spec = rendered_spec_with_mismatched_expectations();
        spec.extra
            .insert("browser_cache_verify".to_owned(), json!("every_launch"));

        // `merge_rendered_identity_settings` forwards configured `browser.viewport`
        // (default 1280x720 here, NOT `expected_viewport`).
        let mut settings = json!({ "crawl": {} });
        let effective =
            rendered_identity_from_spec(&spec, &mut settings).expect("identity settings");
        assert_eq!(settings["browser"]["viewport"]["width"], json!(1280));
        assert_eq!(settings["browser"]["viewport"]["height"], json!(720));

        // Only the machine's configuration may set Browser cache verification.
        assert!(settings.pointer("/browser_cache/verify").is_none());
        let tmp = TempDir::new().expect("tempdir");
        let browser_settings = BrowserHomeSettings {
            sandbox: false,
            ..BrowserHomeSettings::from(&effective)
        };
        write_home_browser_config(tmp.path(), browser_settings).expect("write browser config");
        let version = ProductVersion::parse("0.0.0").expect("version");
        let cfg_path = goodfetch_engine::settings::SettingsFiles::of(
            &Home::new(tmp.path().to_owned()),
            &version,
        )
        .user_configuration()
        .to_path_buf();
        let cfg_text = std::fs::read_to_string(&cfg_path).expect("read configuration.toml");
        let configured = goodfetch_engine::settings::user_configuration(
            goodfetch_protocol::settings::SettingsLayer::UserConfiguration,
            &cfg_text,
            Product::Foxhound,
            &version,
        )
        .expect("Foxhound reads the rendered trial's user configuration");
        assert_eq!(
            configured.get("security.browser_sandbox"),
            Some(&Value::Bool(false))
        );
        assert_eq!(
            configured.get("browser_cache.verify"),
            Some(&json!("every_launch"))
        );

        // `sandbox_condition_from_run_report` derives Disabled from `report["weakened"]`.
        let weakened_report = json!({
            "lifecycle": "finished",
            "weakened": [{ "key": "security.browser_sandbox", "value": false }]
        });
        let observed_sandbox = sandbox_condition_from_run_report(&weakened_report);
        assert_eq!(observed_sandbox, SandboxCondition::Disabled);

        // `stamp_rendered_page_evidence` never echoes `expected_viewport`, `expected_account`,
        // or `require_sandbox`.
        let mut items = vec![AdapterItem {
            url: "http://rendered.localhost:8080/sites/1/1".to_owned(),
            status: 200,
            title: None,
            main_text: None,
            format: None,
            fields: None,
            script_marker: Some("rendered:1:1:S-0000001".to_owned()),
            rendered_page: Some(RenderedPageEvidence {
                viewport: Some(ViewportSize {
                    width: 1280,
                    height: 720,
                }),
                ..RenderedPageEvidence::default()
            }),
            bytes: 24,
        }];
        stamp_rendered_page_evidence(&mut items, &spec, &observed_sandbox);
        let rp = items[0].rendered_page.as_ref().expect("rendered_page");
        assert_eq!(rp.account.as_deref(), Some(DEFAULT_RENDERED_ACCOUNT));
        assert_eq!(
            rp.viewport,
            Some(ViewportSize {
                width: 1280,
                height: 720,
            })
        );
        assert_eq!(rp.sandbox, Some(SandboxCondition::Disabled));
    }

    #[test]
    fn foxhound_lifetime_evidence_separates_opening_metrics_and_cache_and_sandbox() {
        let spec = rendered_spec_with_mismatched_expectations();
        let mut settings = json!({ "crawl": {} });
        let effective =
            rendered_identity_from_spec(&spec, &mut settings).expect("identity settings");
        let outcome = FoxhoundCrawlOutcome {
            succeeded: 1,
            items: Vec::new(),
            report_browser_time_ms: 9_999,
            browser_launched: true,
            observed_sandbox: SandboxCondition::Disabled,
            delivery_error: None,
            first_result_ms: Some(5_555.0),
            last_consumed_ms: Some(6_000.0),
        };
        let proc_id = ProcessStartIdentity {
            pid: 42,
            start_time_ticks: Some(100),
            boot_id: Some("boot".to_owned()),
        };
        let lt = build_foxhound_lifetime_evidence(
            &spec,
            proc_id.clone(),
            proc_id,
            "eng-1".to_owned(),
            Some(effective),
            &outcome,
            Some(100),
            Some(350),
            Some(12.5),
            Some(0.02),
            Some(1),
        );
        assert_eq!(
            lt.opening_metrics.elapsed_opening_ms,
            Metric::Measured(12.5)
        );
        assert_eq!(lt.opening_metrics.cpu_seconds, Metric::Measured(0.02));
        assert_eq!(lt.opening_metrics.bytes_read, Metric::Measured(250));
        assert_eq!(lt.requested_page_cache, PageCacheMode::Cold);
        assert_eq!(lt.applied_page_cache, PageCacheMode::Unchanged);
        assert_eq!(lt.sandbox, SandboxCondition::Disabled);
        assert!(lt.lending_isolation.is_preserved());
    }

    #[test]
    fn foxhound_warm_runner_reuses_persistent_engine_across_jobs() {
        let pg = crate::proving_ground::ProvingGroundHandle::start(4144, None)
            .expect("start proving ground");
        let spec = AdapterTrialSpec {
            scenario: "raw".to_owned(),
            seed_url: format!(
                "http://realistic.localhost:{}/sites/3/1",
                pg.address().port()
            ),
            proving_ground_addr: pg.address().to_string(),
            expected_pages: 3,
            concurrency: 2,
            compile_axis: crate::competitor::CompileAxis::Base,
            guarantee_axis: GuaranteeAxis::Matched,
            profile_name: "base-matched".to_owned(),
            respect_robots: false,
            render_js: false,
            extract_main_content: false,
            timeout_ms: 15_000,
            extra: BTreeMap::new(),
        };
        let mut runner = FoxhoundWarmRunner::new();
        let out1 = runner.run_trial(&spec);
        let out2 = runner.run_trial(&spec);
        assert!(out1.ok, "warm run 1 failed: {:?}", out1.error);
        assert!(out2.ok, "warm run 2 failed: {:?}", out2.error);
        let lt1 = out1.rendered_lifetime.as_ref().expect("warm 1 lifetime");
        let lt2 = out2.rendered_lifetime.as_ref().expect("warm 2 lifetime");
        assert!(lt1.driver_process.same_instance(&lt2.driver_process));
        assert_eq!(lt1.engine_instance_id, lt2.engine_instance_id);
        let seq = crate::witness::rendered::verify_lifecycle_sequence(
            crate::competitor::LifecycleKind::Warm,
            &[lt1, lt2],
            crate::witness::rendered::BrowserLifetimeCondition::EngineWarmFreshBrowserPerJob,
        );
        assert!(
            seq.ok,
            "persistent warm Foxhound engine must satisfy warm lifecycle: {:?}",
            seq.violations
        );
    }
}
