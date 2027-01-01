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

mod browser_process;
mod collie_actions;
mod shutdown;
mod trial_settings;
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
use goodfetch_protocol::settings::{BROWSERS_PATH_VARIABLE, DEPLOYMENT_PREFIX, HOME_VARIABLE};
use goodfetch_test_support::CountingVfs;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, BufReader};
use tokio::task::JoinSet;
use url::Url;

use self::browser_process::{BrowserObservation, browser_work, linked_browser_launched};
use self::trial_settings::{BrowserHomeSettings, TrialSettings, requested_viewport_from_spec};
use crate::ablation::collie::{
    AD_HOSTS, ColliePageDelivery, ColliePageRead, CollieRow, PAGE_LOAD_HOST, collie_navigation,
    drive_collie_jsonrpc,
};
use crate::ablation::{check_rpc_ok, rpc_call};
use crate::adapter::{
    AdapterItem, AdapterTrialOutput, AdapterTrialSpec, DeliveryTiming, WARM_PROTOCOL_VERSION,
    WarmMessageIn, WarmMessageOut,
};
use crate::bricks::build_runtime;
use crate::chrome::{
    ChromeVersionCache, EXPECTED_CHROME_VERSION_SPEC_KEY, default_cache_fallback_roots,
    resolve_pinned_chrome_cache_and_executable,
};
use crate::competitor::{GuaranteeAxis, LifecycleKind};
use crate::network::SharedFixtureDnsResolver;
use crate::schema::MicroError;
use crate::types::{
    BrowserCacheVerifyMode, BrowserLifetimeScope, BrowserOpeningMetrics, HttpClientEvidence,
    LendingIsolationEvidence, PageCacheMode, ProcessStartIdentity,
    RenderedIdentityEffectiveSettings, RenderedIdentityProfile, RenderedLifetimeEvidence,
    RenderedPageEvidence, SandboxCondition, SessionReuseScope,
};
use crate::witness::raw_visit::{RawOutcomesDrainError, RawOutcomesDrainState};
use crate::witness::rendered::{DEFAULT_RENDERED_ACCOUNT, read_process_start_identity};
use crate::witness::snapshot::{
    DATASET_PAGE_MAX_LIMIT, ExtractionFormat, SnapshotDrainError, SnapshotDrainState,
    SnapshotPayloadMode,
};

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
) -> Result<shutdown::Reply<T>, MicroError>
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
        let exit = shutdown::join(&mut server, label).await;
        outcome.map(|value| shutdown::Reply { value, exit })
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

/// Returns the explicit browser cache root for a Foxhound trial, falling back
/// to an empty `no-browser` directory under `home_dir` when no browser is
/// needed so `BrowserSource::Installed` hosts (Linux arm64 / musl) never probe
/// `/usr/bin/chromium` and fire `ForcedWallTest::Probe` on static HTTP tiers.
fn isolated_browsers_path(home_dir: &Path, browsers_path: Option<&Path>) -> PathBuf {
    browsers_path.map_or_else(|| home_dir.join("no-browser"), Path::to_path_buf)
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
    let respect_robots_txt = guarantee_axis.foxhound_respects_robots_txt(scenario);
    let fetch_tier = guarantee_axis.foxhound_fetch_tier(scenario);
    let durability = if matched { "off" } else { "batch" };
    let politeness_sharing = if matched { "run" } else { "shared" };
    let tls_aligned = matched && scenario == "auto";
    let extraction = scenario == "extraction";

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

    let mut crawl_obj = if scenario == "polite" {
        json!({
            "handler": { "concurrency": u64::from(concurrency.max(1)) },
            "scope": { "strategy": "all" },
        })
    } else {
        json!({ "handler": { "concurrency": u64::from(concurrency.max(1)) } })
    };

    if matched && !crate::antibot_w8::is_w8_scenario(scenario) {
        crawl_obj["retry"] = json!({ "max": 0 });
    }

    let mut settings_obj = serde_json::Map::new();
    settings_obj.insert("network".to_owned(), json!({ "resolve": resolve_map }));
    settings_obj.insert(
        "egress".to_owned(),
        json!({ "private_ranges": hosts, "offline": true }),
    );
    settings_obj.insert("browser_cache".to_owned(), json!({ "read_only": true }));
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

    if settings.pointer("/crawl/retry").is_some() {
        violations.push("Default must preserve the shipped retry policy".to_owned());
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
/// Returns [`MicroError`] on I/O, JSON framing or engine shutdown failure.
pub fn run_foxhound_competitor_cli(
    spec_path: Option<&Path>,
    out_path: Option<&Path>,
    warm: bool,
) -> Result<(), MicroError> {
    if warm {
        let mut runner = FoxhoundWarmRunner::new();
        let jobs = run_competitor_loop(spec_path, out_path, true, |spec| runner.run_trial(spec));
        return jobs.and(runner.close());
    }
    run_competitor_loop(spec_path, out_path, false, |spec| {
        Ok(execute_foxhound_trial(spec))
    })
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
    let mut chrome = ChromeVersionCache::default();
    run_competitor_loop(spec_path, out_path, warm, |spec| {
        Ok(execute_collie_trial(spec, &mut chrome))
    })
}

fn run_competitor_loop<F>(
    spec_path: Option<&Path>,
    out_path: Option<&Path>,
    warm: bool,
    mut executor: F,
) -> Result<(), MicroError>
where
    F: FnMut(&AdapterTrialSpec) -> Result<AdapterTrialOutput, MicroError>,
{
    if warm {
        let ready = WarmMessageOut::Ready {
            protocol: WARM_PROTOCOL_VERSION,
            pid: Some(std::process::id()),
        };
        write_ndjson_stdout(&ready)?;

        let stdin = std::io::stdin();
        let mut teardown_failed = false;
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
                WarmMessageIn::Run { id, .. } if teardown_failed => {
                    return write_ndjson_stdout(&WarmMessageOut::Error {
                        id: Some(id),
                        message: "session ended after a failed job shutdown".to_owned(),
                    });
                }
                WarmMessageIn::Run { id, spec } => {
                    let result = match executor(&spec) {
                        Ok(result) => result,
                        Err(error) => {
                            // Never replace a lost engine behind an already primed driver.
                            return write_ndjson_stdout(&WarmMessageOut::Error {
                                id: Some(id),
                                message: error.to_string(),
                            });
                        }
                    };
                    teardown_failed = result.teardown_error.is_some();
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
    let result = executor(&spec)?;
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

enum WarmTrialError {
    Job(FoxhoundTrialError),
    Interrupted(MicroError),
}

impl From<MicroError> for WarmTrialError {
    fn from(source: MicroError) -> Self {
        Self::Job(source.into())
    }
}

impl WarmTrialError {
    // A JSON-RPC error reply, including a product deadline, is a completed exchange.
    // Only the transport and framing failures prevent another job on this session.
    fn rpc(error: impl Into<FoxhoundTrialError>) -> Self {
        let error = error.into();
        match error.source {
            MicroError::Io { .. } | MicroError::Json { .. } => Self::Interrupted(error.source),
            _ => Self::Job(error),
        }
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

fn parse_page_cache_mode_value(value: Option<&Value>) -> PageCacheMode {
    match value.and_then(Value::as_str).map(str::trim) {
        Some("cold") => PageCacheMode::Cold,
        Some("warm") => PageCacheMode::Warm,
        _ => PageCacheMode::Unchanged,
    }
}

/// Persistent warm Foxhound engine runner keeping one live Linked, Attached,
/// or TypeScript-handled engine alive across consecutive `--warm` jobs (`#4778`).
pub struct FoxhoundWarmRunner {
    driver_process: ProcessStartIdentity,
    chrome: ChromeVersionCache,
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
    server: shutdown::LinkedServer,
}

impl PersistentLinkedFoxhound {
    fn open(
        browsers_path: Option<&Path>,
        browser_settings: Option<BrowserHomeSettings>,
        label: &str,
    ) -> Result<Self, MicroError> {
        let home = TempDir::new().map_err(|source| MicroError::Io {
            context: "creating persistent temp home for warm Foxhound engine".to_owned(),
            source,
        })?;
        if let Some(settings) = browser_settings {
            settings.write_to(home.path())?;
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
        let effective_browsers = isolated_browsers_path(home.path(), browsers_path);
        let deps = build_linked_engine_deps(
            home.path(),
            Some(effective_browsers.as_path()),
            &vfs,
            &work,
            4174,
        );
        let runtime = build_foxhound_runtime(label)?;
        let (lines, writer, next_rpc_id, server) = runtime.block_on(async move {
            let (network, dialer) = transport::in_memory();
            let mut server = JoinSet::new();
            server
                .spawn(async move { engine.run_attached(Network::InMemory(network), deps).await });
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
            foxhound_rpc::hello(&mut lines, &mut writer, &mut next_rpc_id, label).await?;
            Ok::<_, MicroError>((lines, writer, next_rpc_id, server))
        })?;
        Ok(Self {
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
        })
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
    ) -> Result<Self, MicroError> {
        let home = TempDir::new().map_err(|source| MicroError::Io {
            context: "creating persistent temp home for warm attached Foxhound".to_owned(),
            source,
        })?;
        if let Some(settings) = browser_settings {
            settings.write_to(home.path())?;
        }
        let effective_browsers = isolated_browsers_path(home.path(), browsers_path);
        let runtime = build_foxhound_runtime(label)?;
        let (child, engine_process, lines, writer, next_rpc_id, stderr_tasks) =
            runtime.block_on(async {
                let mut spawned = spawn_attached_engine_child(
                    bin,
                    home.path(),
                    Some(effective_browsers.as_path()),
                    label,
                )?;
                let mut lines = BufReader::new(spawned.stdout).lines();
                let mut next_rpc_id = 1_u64;
                if let Err(err) =
                    foxhound_rpc::hello(&mut lines, &mut spawned.stdin, &mut next_rpc_id, label)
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
        Ok(Self {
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
        })
    }
}

// Node can reject a job before the SDK submits crawl.start. Keep that
// distinction private to the exchange with the handled client.
#[derive(Deserialize)]
struct HandledTrialOutput {
    crawl_dispatched: bool,
    #[serde(flatten)]
    output: AdapterTrialOutput,
}

struct PersistentWarmHandledNode {
    foxhound_bin: PathBuf,
    browsers_path: Option<PathBuf>,
    _home: TempDir,
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    stdout: std::io::BufReader<std::process::ChildStdout>,
}

impl PersistentWarmHandledNode {
    fn open(
        foxhound_bin: &Path,
        browsers_path: Option<&Path>,
        label: &str,
    ) -> Result<Self, MicroError> {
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
        cmd.env(
            BROWSERS_PATH_VARIABLE,
            isolated_browsers_path(home.path(), browsers_path),
        );
        let mut child = cmd.spawn().map_err(|source| MicroError::Io {
            context: format!(
                "spawning warm TypeScript handled client `{} {} --warm`",
                node_bin.display(),
                script_path.display()
            ),
            source,
        })?;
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
        Ok(Self {
            foxhound_bin: foxhound_bin.to_path_buf(),
            browsers_path: browsers_path.map(Path::to_path_buf),
            _home: home,
            child,
            stdin,
            stdout: std::io::BufReader::new(stdout),
        })
    }

    fn run_job(
        &mut self,
        url: &str,
        settings: &Value,
        run_id: &str,
        dataset_name: &str,
        label: &str,
    ) -> Result<HandledTrialOutput, MicroError> {
        use std::io::Write as _;

        let stdin = &mut self.stdin;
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
        let reply =
            crate::adapter::read_warm_reply(&mut self.stdout).map_err(|source| MicroError::Io {
                context: format!("{label}: reading warm handled reply from Node stdout"),
                source,
            })?;
        serde_json::from_str(&reply).map_err(|source| MicroError::Json {
            context: "decoding warm handled JSON reply".to_owned(),
            source,
        })
    }
}

impl Default for FoxhoundWarmRunner {
    fn default() -> Self {
        Self::new()
    }
}

struct PreparedFoxhoundTrial {
    settings: TrialSettings,
    label: String,
    browsers_path: Option<PathBuf>,
    chrome_version: Option<String>,
    shipped_bin: Option<PathBuf>,
    drain_mode: FoxhoundCrawlDrainMode,
}

// Keep disclosure on the job, outside the reusable engine and the transport
// result. A failed RPC can still have applied the crawl's settings.
struct FoxhoundTrial {
    started: Instant,
    engine_pid: u32,
    teardown_error: Option<MicroError>,
    http_client: Option<Box<HttpClientEvidence>>,
}

impl FoxhoundTrial {
    fn start(scenario: &str) -> Self {
        // Default handled jobs may escalate from HTTP. The auto workload is separate.
        let native_http = crate::types::is_http_scenario(scenario);
        Self {
            started: Instant::now(),
            // A Linked engine runs in the driver. Attached transports replace
            // this with the spawned engine's PID before the first RPC.
            engine_pid: std::process::id(),
            teardown_error: None,
            http_client: native_http.then(|| {
                Box::new(HttpClientEvidence {
                    // Counts describe outcomes. Usage can charge an unsent
                    // request before the robots check or the final lease.
                    page_attempts: None,
                    budget_rejections: None,
                    settings: trial_settings::http_settings(None),
                })
            }),
        }
    }

    fn submitted(&mut self, settings: &Value) {
        if let Some(client) = &mut self.http_client {
            client.settings = trial_settings::http_settings(Some(settings));
        }
    }

    fn finish(self, result: Result<AdapterTrialOutput, FoxhoundTrialError>) -> AdapterTrialOutput {
        let mut output =
            foxhound_output::finish(result, self.started.elapsed().as_secs_f64() * 1000.0);
        output.http_client = self.http_client;
        shutdown::annotate(&mut output, self.teardown_error);
        output
    }
}

fn prepare_foxhound_trial(
    spec: &AdapterTrialSpec,
    chrome: &mut ChromeVersionCache,
) -> Result<PreparedFoxhoundTrial, MicroError> {
    let pg_addr: SocketAddr = spec.proving_ground_addr.parse().map_err(|err| {
        MicroError::InvalidArgument(format!("invalid proving_ground_addr: {err}"))
    })?;
    let parsed_seed = Url::parse(&spec.seed_url)
        .map_err(|err| MicroError::InvalidArgument(format!("invalid seed_url: {err}")))?;
    let seed_host = parsed_seed.host_str().unwrap_or("realistic.localhost");
    let hosts = collect_scenario_hosts(&spec.scenario, seed_host, spec.expected_pages);
    let site_ip = resolve_scenario_site_ip(spec, seed_host, pg_addr)?;
    let requested_format = ExtractionFormat::from_spec(spec)?;
    let settings = TrialSettings::from_spec(spec, &site_ip, &hosts)?;
    let label = format!("compare/foxhound/{}", spec.scenario);
    // Non-browser tiers keep `None` here so warm runners reuse their engine
    // across trials; every engine boundary resolves `None` to an empty
    // `<home_dir>/no-browser` path via `isolated_browsers_path`.
    let (browsers_path, chrome_version) = if foxhound_tier_needs_browser(settings.crawl.fetch_tier)
    {
        let (root, version) = verified_first_party_browser(spec, &label, chrome)?;
        (Some(root), Some(version))
    } else {
        (None, None)
    };
    let shipped_bin = spec_shipped_bin(spec, &label)?;
    let drain_mode = if spec.scenario == "rendered" {
        FoxhoundCrawlDrainMode::RenderedMarker
    } else if settings.crawl.extraction_enabled
        && spec.guarantee_axis == GuaranteeAxis::Matched
        && requested_format == ExtractionFormat::Text
    {
        FoxhoundCrawlDrainMode::ArticleParagraphs
    } else if settings.crawl.extraction_enabled {
        FoxhoundCrawlDrainMode::Extraction(requested_format)
    } else {
        FoxhoundCrawlDrainMode::RawOutcomes
    };
    Ok(PreparedFoxhoundTrial {
        settings,
        label,
        browsers_path,
        chrome_version,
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
            chrome: ChromeVersionCache::default(),
            run_seq: 0,
            linked: None,
            attached: None,
            handled: None,
        }
    }

    /// Executes one trial on the persistent warm Foxhound engine without spawning
    /// a new engine per job (`#4778`).
    ///
    /// # Errors
    ///
    /// A lost transport ends the session. A failed job still returns a trial output.
    pub fn run_trial(&mut self, spec: &AdapterTrialSpec) -> Result<AdapterTrialOutput, MicroError> {
        let mut trial = FoxhoundTrial::start(&spec.scenario);
        let result = match self.execute_inner(spec, &mut trial) {
            Ok(output) => Ok(output),
            Err(WarmTrialError::Job(error)) => Err(error),
            Err(WarmTrialError::Interrupted(source)) => return Err(source),
        };
        Ok(trial.finish(result))
    }

    fn run_warm_attached(
        &mut self,
        bin: &Path,
        prep: &PreparedFoxhoundTrial,
        run_id: &str,
        seed_url: &str,
        trial: &mut FoxhoundTrial,
    ) -> Result<FoxhoundTransportRun, WarmTrialError> {
        let browser_settings = prep.settings.browser_home();
        let needs_reopen = self.attached.as_ref().is_none_or(|a| {
            a.bin_path != bin
                || a.browsers_path.as_deref() != prep.browsers_path.as_deref()
                || a.browser_settings != browser_settings
        });
        if needs_reopen {
            shutdown::retire(&mut self.attached).map_err(WarmTrialError::Interrupted)?;
            let opened = PersistentAttachedFoxhound::open(
                bin,
                prep.browsers_path.as_deref(),
                browser_settings,
                &prep.label,
            )
            .map_err(WarmTrialError::Interrupted)?;
            self.attached = Some(opened);
        }
        let attached = self.attached.as_mut().expect("invariant: opened above");
        let eng_proc = attached.engine_process.clone();
        let eng_id = attached.engine_instance_id.clone();
        trial.engine_pid = eng_proc.pid;
        let res = attached.runtime.block_on(foxhound_rpc::on_session(
            &mut attached.lines,
            &mut attached.writer,
            &mut attached.next_rpc_id,
            LifecycleKind::Warm,
            run_id,
            seed_url,
            &prep.settings.crawl.settings_json,
            prep.drain_mode,
            trial,
            &prep.label,
        ));
        let out = res.map_err(WarmTrialError::rpc)?;
        Ok(FoxhoundTransportRun {
            outcome: out,
            engine_process: eng_proc,
            engine_instance_id: eng_id,
            cache_digests: None,
        })
    }

    fn run_warm_linked(
        &mut self,
        prep: &PreparedFoxhoundTrial,
        run_id: &str,
        seed_url: &str,
        trial: &mut FoxhoundTrial,
    ) -> Result<FoxhoundTransportRun, WarmTrialError> {
        let browser_settings = prep.settings.browser_home();
        let needs_reopen = self.linked.as_ref().is_none_or(|l| {
            l.browsers_path.as_deref() != prep.browsers_path.as_deref()
                || l.browser_settings != browser_settings
        });
        if needs_reopen {
            shutdown::retire(&mut self.linked).map_err(WarmTrialError::Interrupted)?;
            let opened = PersistentLinkedFoxhound::open(
                prep.browsers_path.as_deref(),
                browser_settings,
                &prep.label,
            )
            .map_err(WarmTrialError::Interrupted)?;
            self.linked = Some(opened);
        }
        let linked = self.linked.as_mut().expect("invariant: opened above");
        let digests_before = linked.work.read(Row::CacheDigests);
        let browser_work_before = browser_work(&linked.work);
        let eng_id = linked.engine_instance_id.clone();
        let res = linked.runtime.block_on(foxhound_rpc::on_session(
            &mut linked.lines,
            &mut linked.writer,
            &mut linked.next_rpc_id,
            LifecycleKind::Warm,
            run_id,
            seed_url,
            &prep.settings.crawl.settings_json,
            prep.drain_mode,
            trial,
            &prep.label,
        ));
        let work_ref = linked.work.clone();
        let out = foxhound_output::linked(res, &work_ref, browser_work_before)
            .map_err(WarmTrialError::rpc)?;
        let digests_delta = work_ref
            .read(Row::CacheDigests)
            .saturating_sub(digests_before);
        Ok(FoxhoundTransportRun {
            outcome: out,
            engine_process: self.driver_process.clone(),
            engine_instance_id: eng_id,
            cache_digests: Some(digests_delta),
        })
    }

    fn run_warm_handled(
        &mut self,
        spec: &AdapterTrialSpec,
        prep: &PreparedFoxhoundTrial,
        run_id: &str,
    ) -> Result<HandledTrialOutput, WarmTrialError> {
        let foxhound_bin = resolve_foxhound_engine_bin(prep.shipped_bin.as_deref(), &prep.label)?;
        let needs_reopen = self.handled.as_ref().is_none_or(|h| {
            h.foxhound_bin != foxhound_bin
                || h.browsers_path.as_deref() != prep.browsers_path.as_deref()
        });
        if needs_reopen {
            shutdown::retire(&mut self.handled).map_err(WarmTrialError::Interrupted)?;
            self.handled = Some(
                PersistentWarmHandledNode::open(
                    &foxhound_bin,
                    prep.browsers_path.as_deref(),
                    &prep.label,
                )
                .map_err(WarmTrialError::Interrupted)?,
            );
        }
        let handled = self.handled.as_mut().expect("invariant: opened above");
        handled
            .run_job(
                &spec.seed_url,
                &prep.settings.crawl.settings_json,
                run_id,
                "pages",
                &prep.label,
            )
            .map_err(WarmTrialError::Interrupted)
    }

    fn execute_inner(
        &mut self,
        spec: &AdapterTrialSpec,
        trial: &mut FoxhoundTrial,
    ) -> Result<AdapterTrialOutput, WarmTrialError> {
        let started = trial.started;
        if crate::antibot_w8::is_w8_scenario(&spec.scenario) {
            return self.run_warm_w8(spec, started);
        }
        let prep = prepare_foxhound_trial(spec, &mut self.chrome)?;
        self.run_seq = self.run_seq.saturating_add(1);
        let run_id = format!("compare-layer3-warm-{}", self.run_seq);
        if spec.scenario == "handled" {
            let reply = self.run_warm_handled(spec, &prep, &run_id)?;
            return Ok(verify_handled_delivery(
                reply,
                spec.expected_pages,
                &prep.settings.crawl.settings_json,
                trial,
            ));
        }

        let run = match (prep.shipped_bin.as_deref(), prep.settings.crawl.transport) {
            (Some(bin), _) => self.run_warm_attached(bin, &prep, &run_id, &spec.seed_url, trial)?,
            (None, EngineTransportMode::Attached) => {
                let bin = resolve_foxhound_engine_bin(None, &prep.label)?;
                self.run_warm_attached(&bin, &prep, &run_id, &spec.seed_url, trial)?
            }
            (None, EngineTransportMode::Linked) => {
                self.run_warm_linked(&prep, &run_id, &spec.seed_url, trial)?
            }
        };

        Ok(foxhound_output::crawl(
            spec,
            &self.driver_process,
            prep.settings,
            prep.chrome_version,
            run,
            started,
        ))
    }

    fn run_warm_w8(
        &mut self,
        spec: &AdapterTrialSpec,
        started: Instant,
    ) -> Result<AdapterTrialOutput, WarmTrialError> {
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
                shutdown::retire(&mut self.attached).map_err(WarmTrialError::Interrupted)?;
                let opened =
                    PersistentAttachedFoxhound::open(&bin, browsers_path.as_deref(), None, label)
                        .map_err(WarmTrialError::Interrupted)?;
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
            let (items, first_ms, last_ms) = res.map_err(WarmTrialError::rpc)?;
            let launched = !items.is_empty();
            (items, first_ms, last_ms, launched)
        } else {
            let needs_reopen = self.linked.as_ref().is_none_or(|l| {
                l.browsers_path.as_deref() != browsers_path.as_deref()
                    || l.browser_settings.is_some()
            });
            if needs_reopen {
                shutdown::retire(&mut self.linked).map_err(WarmTrialError::Interrupted)?;
                let opened = PersistentLinkedFoxhound::open(browsers_path.as_deref(), None, label)
                    .map_err(WarmTrialError::Interrupted)?;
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
            let (items, first_ms, last_ms) = res.map_err(WarmTrialError::rpc)?;
            let launched = linked_browser_launched(&work_ref, 0) || !items.is_empty();
            (items, first_ms, last_ms, launched)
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
}

#[expect(
    clippy::too_many_arguments,
    reason = "lifetime evidence binds the observed driver, engine and browser to this trial's identity and cache conditions"
)]
fn build_foxhound_lifetime_evidence(
    spec: &AdapterTrialSpec,
    driver_process: ProcessStartIdentity,
    engine_process: ProcessStartIdentity,
    engine_instance_id: String,
    identity_settings: Option<RenderedIdentityEffectiveSettings>,
    chrome_version: Option<String>,
    crawl_result: &FoxhoundCrawlOutcome,
    cache_digests: Option<u64>,
) -> RenderedLifetimeEvidence {
    let cache_verify = identity_settings
        .as_ref()
        .map_or(BrowserCacheVerifyMode::Changed, |s| s.browser_cache_verify);
    let session_reuse = match identity_settings.as_ref().map(|s| s.profile) {
        Some(
            RenderedIdentityProfile::SharedPublicIdentity
            | RenderedIdentityProfile::SharedPublicIdentitySixteenPages,
        ) => SessionReuseScope::SharedWithinJob,
        Some(_) => SessionReuseScope::FreshPerJob,
        None => SessionReuseScope::None,
    };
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
        browser_processes: crawl_result.browser_processes.clone(),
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
            cache_verify_mode: cache_verify,
            cache_digests,
            // Neither process startup nor the entire crawl isolates browser opening.
            ..BrowserOpeningMetrics::default()
        },
        identity_settings,
        lending_isolation,
        sandbox: crawl_result.observed_sandbox.clone(),
        chrome_version,
    }
}

/// Executes one real `goodfetch-foxhound` crawl trial against the local Proving ground.
fn execute_foxhound_trial(spec: &AdapterTrialSpec) -> AdapterTrialOutput {
    let mut trial = FoxhoundTrial::start(&spec.scenario);
    let result = execute_foxhound_inner(spec, &mut trial);
    trial.finish(result)
}

fn run_foxhound_cold_transport(
    prep: &PreparedFoxhoundTrial,
    home_dir: &Path,
    seed_url: &str,
    driver_process: &ProcessStartIdentity,
    trial: &mut FoxhoundTrial,
) -> Result<FoxhoundTransportRun, FoxhoundTrialError> {
    if let Some(settings) = prep.settings.browser_home() {
        settings.write_to(home_dir)?;
    }
    let effective_browsers = isolated_browsers_path(home_dir, prep.browsers_path.as_deref());
    match (prep.shipped_bin.as_deref(), prep.settings.crawl.transport) {
        (Some(_), _) | (None, EngineTransportMode::Attached) => {
            let explicit_bin = prep.shipped_bin.as_deref();
            let run = run_foxhound_attached_crawl_with_mode(
                explicit_bin,
                home_dir,
                Some(effective_browsers.as_path()),
                seed_url,
                &prep.settings.crawl.settings_json,
                prep.drain_mode,
                trial,
                &prep.label,
            )?;
            Ok(FoxhoundTransportRun {
                outcome: run.value,
                engine_process: run.identity,
                engine_instance_id: next_engine_instance_id("foxhound-cold-attached"),
                cache_digests: None,
            })
        }
        (None, EngineTransportMode::Linked) => {
            let metrics = Metrics::default();
            let work = metrics.counted_work().clone();
            let vfs = CountingVfs::register();
            let out = run_foxhound_linked_crawl_with_mode(
                home_dir,
                Some(effective_browsers.as_path()),
                &vfs,
                metrics,
                seed_url,
                &prep.settings.crawl.settings_json,
                prep.drain_mode,
                trial,
                &prep.label,
            )?;
            let digests = work.read(Row::CacheDigests);
            Ok(FoxhoundTransportRun {
                outcome: out,
                engine_process: driver_process.clone(),
                engine_instance_id: next_engine_instance_id("foxhound-cold-linked"),
                cache_digests: Some(digests),
            })
        }
    }
}

fn execute_foxhound_inner(
    spec: &AdapterTrialSpec,
    trial: &mut FoxhoundTrial,
) -> Result<AdapterTrialOutput, FoxhoundTrialError> {
    let started = trial.started;
    if crate::antibot_w8::is_w8_scenario(&spec.scenario) {
        let pg_addr: SocketAddr = spec.proving_ground_addr.parse().map_err(|err| {
            MicroError::InvalidArgument(format!("invalid proving_ground_addr: {err}"))
        })?;
        return w8_antibot::execute_foxhound_w8_cold(spec, pg_addr, started);
    }
    let prep = prepare_foxhound_trial(spec, &mut ChromeVersionCache::default())?;
    let home = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp home for Foxhound competitive trial".to_owned(),
        source,
    })?;
    if spec.scenario == "handled" {
        let settings = &prep.settings.crawl.settings_json;
        let reply = run_foxhound_ts_handled_crawl(
            prep.shipped_bin.as_deref(),
            home.path(),
            prep.browsers_path.as_deref(),
            &spec.seed_url,
            settings,
            &prep.label,
        )?;
        return Ok(verify_handled_delivery(
            reply,
            spec.expected_pages,
            settings,
            trial,
        ));
    }
    let driver_process = current_driver_process_identity();
    let run =
        run_foxhound_cold_transport(&prep, home.path(), &spec.seed_url, &driver_process, trial)?;

    Ok(foxhound_output::crawl(
        spec,
        &driver_process,
        prep.settings,
        prep.chrome_version,
        run,
        started,
    ))
}

mod foxhound_output {
    //! Convert the completed transport run into the same trial evidence for both lifecycles.

    use std::time::Instant;

    use super::{
        AdapterItem, AdapterTrialOutput, AdapterTrialSpec, CountedWork, DEFAULT_RENDERED_ACCOUNT,
        DeliveryTiming, FoxhoundCrawlOutcome, FoxhoundTransportRun, FoxhoundTrialError, MicroError,
        ProcessStartIdentity, RenderedPageEvidence, SandboxCondition, TrialSettings, browser_work,
        build_foxhound_lifetime_evidence, build_foxhound_trial_output,
    };

    pub(super) fn linked(
        result: Result<FoxhoundCrawlOutcome, MicroError>,
        work: &CountedWork,
        browser_work_before: u64,
    ) -> Result<FoxhoundCrawlOutcome, FoxhoundTrialError> {
        let launched_this_job = browser_work(work) > browser_work_before;
        match result {
            Ok(mut outcome) => {
                outcome.browser_launched |= launched_this_job;
                Ok(outcome)
            }
            Err(source) => Err(FoxhoundTrialError {
                source,
                browser_launched: launched_this_job,
            }),
        }
    }

    pub(super) fn crawl(
        spec: &AdapterTrialSpec,
        driver: &ProcessStartIdentity,
        settings: TrialSettings,
        chrome_version: Option<String>,
        mut run: FoxhoundTransportRun,
        started: Instant,
    ) -> AdapterTrialOutput {
        if spec.scenario == "rendered" {
            stamp_rendered_page_evidence(&mut run.outcome.items, &run.outcome.observed_sandbox);
        }
        let close_completed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let lifetime = (spec.scenario == "rendered").then(|| {
            build_foxhound_lifetime_evidence(
                spec,
                driver.clone(),
                run.engine_process,
                run.engine_instance_id,
                settings.rendered_identity,
                chrome_version,
                &run.outcome,
                run.cache_digests,
            )
        });
        let mut out = build_foxhound_trial_output(
            spec,
            settings.crawl.extraction_enabled,
            run.outcome,
            close_completed_ms,
        );
        out.rendered_lifetime = lifetime;
        out
    }

    fn stamp_rendered_page_evidence(
        items: &mut [AdapterItem],
        observed_sandbox: &SandboxCondition,
    ) {
        for item in items {
            let entry = item
                .rendered_page
                .get_or_insert_with(RenderedPageEvidence::default);
            if entry.account.is_none() {
                // These trial homes have no configured credentials.
                entry.account = Some(DEFAULT_RENDERED_ACCOUNT.to_owned());
            }
            // Never stamp viewport from `spec.extra`: preserve only the DOM-observed
            // viewport extracted from `ul.pages[data-rendered-viewport]`.
            entry.sandbox = Some(observed_sandbox.clone());
        }
    }

    pub(super) fn finish(
        result: Result<AdapterTrialOutput, FoxhoundTrialError>,
        elapsed_ms: f64,
    ) -> AdapterTrialOutput {
        match result {
            // Node owns all three handled milestones. Its clock includes the cold
            // connection and close. The outer harness separately measures process time.
            Ok(out) if out.handled_mode.is_some() => out,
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
                teardown_error: None,
                container_pod: None,
                http_client: None,
            },
        }
    }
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
            error: Some(delivery_err.to_string()),
            pages_fetched: crawl_result.succeeded,
            items: crawl_result.items,
            browser_launched: crawl_result.browser_launched,
            elapsed_ms: close_completed_ms,
            collie_actions: None,
            delivery_timing,
            handler_calls: None,
            handled_mode: None,
            rendered_lifetime: None,
            teardown_error: None,
            container_pod: None,
            http_client: None,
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
            teardown_error: None,
            container_pod: None,
            http_client: None,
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
        teardown_error: None,
        container_pod: None,
        http_client: None,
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
    verified_first_party_browser(spec, label, &mut ChromeVersionCache::default())
        .map(|(root, _)| root)
}

fn verified_first_party_browser(
    spec: &AdapterTrialSpec,
    label: &str,
    chrome: &mut ChromeVersionCache,
) -> Result<(PathBuf, String), MicroError> {
    let root =
        resolve_host_foxhound_browsers_path().map_err(|detail| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail,
        })?;
    let version = chrome
        .verify(
            &root,
            spec.extra
                .get(EXPECTED_CHROME_VERSION_SPEC_KEY)
                .and_then(Value::as_str),
        )
        .map_err(|detail| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail,
        })?;
    Ok((root, version))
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
    browser_launched: bool,
    browser_processes: Vec<ProcessStartIdentity>,
    observed_sandbox: SandboxCondition,
    delivery_error: Option<DeliveryError>,
    first_result_ms: Option<f64>,
    last_consumed_ms: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FoxhoundCrawlDrainMode {
    RawOutcomes,
    Extraction(ExtractionFormat),
    ArticleParagraphs,
    RenderedMarker,
}

impl FoxhoundCrawlDrainMode {
    fn extraction(self) -> Value {
        match self {
            Self::Extraction(fmt) => json!({
                "formats": fmt.crawl_formats_json(),
                "follow": "scope",
            }),
            Self::ArticleParagraphs => json!({
                "formats": {},
                "follow": "scope",
                "fields": article_selector_fields(),
            }),
            Self::RenderedMarker => json!({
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
                    "rendered_context": {
                        "locator": { "kind": "css", "selector": "ul.pages" },
                        "attribute": "data-rendered-context",
                    },
                },
            }),
            Self::RawOutcomes => json!({
                "formats": {},
                "follow": "scope",
            }),
        }
    }

    fn snapshot(self) -> Option<SnapshotPayloadMode> {
        match self {
            Self::RawOutcomes => None,
            Self::ArticleParagraphs => Some(SnapshotPayloadMode::ArticleParagraphs),
            Self::Extraction(format) => Some(SnapshotPayloadMode::Extraction(format)),
            Self::RenderedMarker => Some(SnapshotPayloadMode::RenderedMarker),
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "linked Foxhound crawl threads temp home, browsers path, VFS, metrics, seed, settings, drain mode, trial, and label"
)]
fn run_foxhound_linked_crawl_with_mode(
    home_dir: &Path,
    browsers_path: Option<&Path>,
    vfs: &CountingVfs,
    metrics: Metrics,
    start_url: &str,
    settings: &Value,
    drain_mode: FoxhoundCrawlDrainMode,
    trial: &mut FoxhoundTrial,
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
    let deps = build_linked_engine_deps(home_dir, browsers_path, vfs, &work, 4174);

    let crawl_res = run_host_sized_in_memory_engine(
        engine,
        deps,
        label,
        "dialing Foxhound engine failed",
        |reader, writer| {
            foxhound_rpc::cold(
                reader, writer, start_url, settings, drain_mode, trial, label,
            )
        },
    );
    let outcome = crawl_res.map(|reply| reply.record(&mut trial.teardown_error));
    foxhound_output::linked(outcome, &work, 0)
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
    run_attached_engine_with_identity(bin, home_dir, browsers_path, label, |stdout, stdin, _| {
        drive(stdout, stdin)
    })
    .and_then(shutdown::Reply::checked)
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
}

fn run_attached_engine_with_identity<T, F, Fut>(
    bin: &Path,
    home_dir: &Path,
    browsers_path: Option<&Path>,
    label: &str,
    drive: F,
) -> Result<shutdown::Reply<AttachedEngineOutcome<T>>, MicroError>
where
    F: FnOnce(tokio::process::ChildStdout, tokio::process::ChildStdin, u32) -> Fut,
    Fut: std::future::Future<Output = Result<T, MicroError>>,
{
    let runtime = build_foxhound_runtime(label)?;
    runtime.block_on(async {
        let mut spawned = spawn_attached_engine_child(bin, home_dir, browsers_path, label)?;
        let outcome = drive(spawned.stdout, spawned.stdin, spawned.identity.pid).await;
        if outcome.is_err() {
            let _ = spawned.child.kill().await;
        }
        let status = spawned.child.wait().await;
        let exit = shutdown::check_exit(status, label);
        let stderr_bytes = if (outcome.is_err() || exit.is_err())
            && let Ok(Some(Ok(bytes))) =
                tokio::time::timeout(STDERR_DRAIN_TIMEOUT, spawned.stderr_tasks.join_next()).await
        {
            bytes
        } else {
            spawned.stderr_tasks.shutdown().await;
            Vec::new()
        };
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        let diagnostic = |error| append_attached_stderr(error, label, stderr_text.trim());
        // A failed exchange can itself trigger the kill above. Only an
        // independently observed late failure is a teardown error.
        let value = outcome.map_err(&diagnostic)?;
        Ok(shutdown::Reply {
            value: AttachedEngineOutcome {
                value,
                identity: spawned.identity,
            },
            exit: exit.map_err(diagnostic),
        })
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

fn run_foxhound_ts_handled_crawl(
    explicit_bin: Option<&Path>,
    home_dir: &Path,
    browsers_path: Option<&Path>,
    start_url: &str,
    settings: &Value,
    label: &str,
) -> Result<HandledTrialOutput, MicroError> {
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
    cmd.env(
        BROWSERS_PATH_VARIABLE,
        isolated_browsers_path(home_dir, browsers_path),
    );

    let output = cmd.output().map_err(|source| MicroError::Io {
        context: format!(
            "spawning TypeScript handled program `{} {}`",
            node_bin.display(),
            script_path.display()
        ),
        source,
    })?;

    let exit_error = (!output.status.success()).then(|| {
        let start = output
            .stderr
            .len()
            .saturating_sub(MAX_ATTACHED_STDERR_BYTES);
        let tail = String::from_utf8_lossy(&output.stderr[start..]);
        MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!(
                "TypeScript handled program exited with {}: {}",
                output.status,
                tail.trim()
            ),
        }
    });
    let reply = std::fs::read_to_string(&out_path)
        .map_err(|source| MicroError::Io {
            context: format!("reading handled output `{}`", out_path.display()),
            source,
        })
        .and_then(|raw| {
            serde_json::from_str::<HandledTrialOutput>(&raw).map_err(|source| MicroError::Json {
                context: format!("decoding handled output `{}`", out_path.display()),
                source,
            })
        });
    match reply {
        Ok(mut parsed) => {
            shutdown::annotate(&mut parsed.output, exit_error);
            Ok(parsed)
        }
        Err(error) => Err(exit_error.unwrap_or(error)),
    }
}

fn verify_handled_delivery(
    reply: HandledTrialOutput,
    expected_pages: u64,
    settings: &Value,
    trial: &mut FoxhoundTrial,
) -> AdapterTrialOutput {
    if reply.crawl_dispatched {
        trial.submitted(settings);
    }
    let mut parsed = reply.output;
    // The handler protocol has no browser process evidence.
    parsed.rendered_lifetime = None;
    let delivered = parsed.items.len() as u64;
    if parsed.ok
        && (delivered != expected_pages
            || parsed.handler_calls != Some(expected_pages)
            || parsed.pages_fetched != expected_pages)
    {
        parsed.ok = false;
        parsed.error = Some(format!(
            "Foxhound TypeScript handler delivered {delivered}/{expected_pages} records ({} pages fetched, {:?} handler calls)",
            parsed.pages_fetched, parsed.handler_calls
        ));
    }
    parsed
}

#[expect(
    clippy::too_many_arguments,
    reason = "attached Foxhound crawl threads optional shipped bin, temp home, browsers path, seed, settings, drain mode, trial, and label"
)]
fn run_foxhound_attached_crawl_with_mode(
    explicit_bin: Option<&Path>,
    home_dir: &Path,
    browsers_path: Option<&Path>,
    start_url: &str,
    settings: &Value,
    drain_mode: FoxhoundCrawlDrainMode,
    trial: &mut FoxhoundTrial,
    label: &str,
) -> Result<AttachedEngineOutcome<FoxhoundCrawlOutcome>, MicroError> {
    let foxhound_bin = resolve_foxhound_engine_bin(explicit_bin, label)?;

    run_attached_engine_with_identity(
        &foxhound_bin,
        home_dir,
        browsers_path,
        label,
        |stdout, stdin, engine_pid| {
            trial.engine_pid = engine_pid;
            foxhound_rpc::cold(stdout, stdin, start_url, settings, drain_mode, trial, label)
        },
    )
    .map(|reply| reply.record(&mut trial.teardown_error))
}

mod foxhound_rpc {
    //! Drive a crawl on a persistent session or a single cold engine connection.

    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};

    use super::{
        BrowserObservation, DATASET_PAGE_MAX_LIMIT, FoxhoundCrawlDrainMode, FoxhoundCrawlOutcome,
        FoxhoundTrial, LifecycleKind, MicroError, PROTOCOL_VERSION, SnapshotDrainState,
        check_rpc_ok, drain_foxhound_raw_outcomes, drain_snapshot_state, rpc_call,
    };

    pub(super) async fn hello<R, W>(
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
        reason = "JSON-RPC crawl driver needs session handles, lifecycle, run_id, seed, settings, drain mode, trial, and label"
    )]
    pub(super) async fn on_session<R, W>(
        lines: &mut tokio::io::Lines<BufReader<R>>,
        writer: &mut W,
        next_rpc_id: &mut u64,
        lifecycle: LifecycleKind,
        run_id: &str,
        start_url: &str,
        settings: &Value,
        drain_mode: FoxhoundCrawlDrainMode,
        trial: &mut FoxhoundTrial,
        label: &str,
    ) -> Result<FoxhoundCrawlOutcome, MicroError>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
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
                "extraction": drain_mode.extraction(),
                "settings": settings,
            }),
            label,
        )
        .await?;
        // Even a rejection confirms receipt of this job's settings.
        trial.submitted(settings);
        check_rpc_ok(&start, "crawl.start", label)?;

        let finish_id = *next_rpc_id;
        *next_rpc_id = next_rpc_id.saturating_add(1);
        let params = json!({ "run_id": run_id });
        let finish = rpc_call(lines, writer, finish_id, "run.finish", &params, label);
        let (finish, browser) = if drain_mode == FoxhoundCrawlDrainMode::RenderedMarker {
            let engine_pid = trial.engine_pid;
            BrowserObservation::during(finish, move |owner| {
                BrowserObservation::capture(owner, engine_pid)
            })
            .await
        } else {
            (finish.await, BrowserObservation::default())
        };
        let finish = finish?;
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
        let observed_sandbox = browser.sandbox_for_report(report);

        let started = trial.started;
        let delivery = if let Some(mode) = drain_mode.snapshot() {
            let mut state = SnapshotDrainState::with_mode(DATASET_PAGE_MAX_LIMIT, mode, started);
            drain_snapshot_state(lines, writer, next_rpc_id, run_id, label, &mut state).await
        } else {
            drain_foxhound_raw_outcomes(lines, writer, next_rpc_id, run_id, started, label).await
        };
        let (items, delivery_error, first_result_ms, last_consumed_ms) = match delivery {
            Ok(delivery) => delivery,
            Err(source) if lifecycle == LifecycleKind::Warm => return Err(source),
            // A single-shot trial still reports the fetch count observed before delivery failed.
            Err(source) => (Vec::new(), Some(source.into()), None, None),
        };

        Ok(FoxhoundCrawlOutcome {
            succeeded,
            items,
            browser_launched: browser.launched(report_browser_time_ms),
            browser_processes: browser.processes,
            observed_sandbox,
            delivery_error,
            first_result_ms,
            last_consumed_ms,
        })
    }

    pub(super) async fn cold<R, W>(
        reader: R,
        mut writer: W,
        start_url: &str,
        settings: &Value,
        drain_mode: FoxhoundCrawlDrainMode,
        trial: &mut FoxhoundTrial,
        label: &str,
    ) -> Result<FoxhoundCrawlOutcome, MicroError>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut lines = BufReader::new(reader).lines();
        let mut next_rpc_id = 1_u64;
        hello(&mut lines, &mut writer, &mut next_rpc_id, label).await?;
        let outcome = on_session(
            &mut lines,
            &mut writer,
            &mut next_rpc_id,
            LifecycleKind::Cold,
            "compare-layer3",
            start_url,
            settings,
            drain_mode,
            trial,
            label,
        )
        .await;
        let _ = writer.shutdown().await;
        outcome
    }
}

#[derive(Debug, thiserror::Error)]
enum DeliveryError {
    #[error(transparent)]
    Snapshot(#[from] SnapshotDrainError),
    #[error(transparent)]
    Outcomes(#[from] RawOutcomesDrainError),
    #[error(transparent)]
    Rpc(#[from] MicroError),
}

type DrainResult = Result<
    (
        Vec<AdapterItem>,
        Option<DeliveryError>,
        Option<f64>,
        Option<f64>,
    ),
    MicroError,
>;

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
    FReq: FnMut(&S) -> Result<Value, DeliveryError>,
    FAccept: FnMut(
        &mut S,
        &Value,
    )
        -> Result<Option<(Vec<AdapterItem>, Option<f64>, Option<f64>)>, DeliveryError>,
{
    loop {
        let params = match next_params(state) {
            Ok(p) => p,
            Err(err) => return Ok((Vec::new(), Some(err), None, None)),
        };
        let rpc_id = *next_rpc_id;
        *next_rpc_id = next_rpc_id.saturating_add(1);
        let page_resp = rpc_call(lines, writer, rpc_id, method, &params, label).await?;
        if let Err(err) = check_rpc_ok(&page_resp, method, label) {
            return Ok((Vec::new(), Some(err.into()), None, None));
        }
        match accept(state, &page_resp) {
            Ok(Some((items, first, last))) => return Ok((items, None, first, last)),
            Ok(None) => {}
            Err(err) => return Ok((Vec::new(), Some(err), None, None)),
        }
    }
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
            let page_req = s.next_request()?;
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
                .map_err(DeliveryError::from)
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
                .map_err(DeliveryError::from)
        },
    )
    .await
}

/// Executes one real `goodfetch-collie` competitive trial (single-page extraction
/// or pinned-Chrome browser page-load with `A6`/`A7` settings).
fn execute_collie_trial(
    spec: &AdapterTrialSpec,
    chrome: &mut ChromeVersionCache,
) -> AdapterTrialOutput {
    let started = Instant::now();
    match execute_collie_inner(spec, started, chrome) {
        Ok(mut out) => {
            out.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            if let Some(timing) = out.delivery_timing.as_mut() {
                timing.close_completed_ms = out.elapsed_ms;
            }
            out
        }
        Err(err) => AdapterTrialOutput {
            ok: false,
            error: Some(err.to_string()),
            pages_fetched: 0,
            items: Vec::new(),
            browser_launched: false,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            collie_actions: None,
            delivery_timing: None,
            handler_calls: None,
            handled_mode: None,
            rendered_lifetime: None,
            teardown_error: None,
            container_pod: None,
            http_client: None,
        },
    }
}

fn execute_collie_inner(
    spec: &AdapterTrialSpec,
    started: Instant,
    chrome: &mut ChromeVersionCache,
) -> Result<AdapterTrialOutput, MicroError> {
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
        return execute_collie_browser(spec, pg_addr, cfg.ablation_row, started, chrome);
    }

    execute_collie_extraction(spec, pg_addr, cfg.ablation_row, started, chrome)
}

fn collie_browser_item(delivery: ColliePageDelivery, browser: &BrowserObservation) -> AdapterItem {
    AdapterItem {
        url: delivery.url,
        status: delivery.status,
        title: None,
        bytes: delivery.text.len() as u64,
        main_text: Some(delivery.text),
        format: Some("text".to_owned()),
        fields: None,
        script_marker: delivery.marker,
        rendered_page: Some(RenderedPageEvidence {
            account: Some(DEFAULT_RENDERED_ACCOUNT.to_owned()),
            viewport: delivery.viewport,
            sandbox: Some(browser.sandbox.clone()),
            browser_pid: browser.processes.first().map(|process| process.pid),
            ..RenderedPageEvidence::default()
        }),
    }
}

fn execute_collie_browser(
    spec: &AdapterTrialSpec,
    pg_addr: SocketAddr,
    row: CollieRow,
    started: Instant,
    chrome: &mut ChromeVersionCache,
) -> Result<AdapterTrialOutput, MicroError> {
    let label = "compare/collie/browser";
    let (browsers_root, version) = verified_first_party_browser(spec, label, chrome)?;
    let site_ip = resolve_scenario_site_ip(spec, PAGE_LOAD_HOST, pg_addr)?;
    let home = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp home for Collie browser trial".to_owned(),
        source,
    })?;
    let policy = BrowserHomeSettings::from_spec(spec)?;
    policy.write_to(home.path())?;
    let mut settings = row.run_settings_json(&site_ip);
    settings["browser"]["viewport"] = json!(requested_viewport_from_spec(spec)?);
    let driver = current_driver_process_identity();
    let consume = |engine_pid| {
        async move |delivery| {
            let browser = BrowserObservation::snapshot(engine_pid).await;
            let item = collie_browser_item(delivery, &browser);
            let first = started.elapsed().as_secs_f64() * 1000.0;
            (item, first, browser)
        }
    };
    let mut teardown = None;
    let ((item, first, browser), engine_process, digests) = if let Some(shipped_bin) =
        spec_shipped_bin(spec, label)?
    {
        let run = run_attached_engine_with_identity(
            &shipped_bin,
            home.path(),
            Some(&browsers_root),
            label,
            |stdout, stdin, engine_pid| {
                drive_collie_jsonrpc(
                    stdout,
                    stdin,
                    &spec.seed_url,
                    &settings,
                    label,
                    ColliePageRead::BrowserDom,
                    consume(engine_pid),
                )
            },
        )?;
        let run = run.record(&mut teardown);
        (run.value, run.identity, None)
    } else {
        let (engine, work, vfs) = build_linked_collie_engine(label)?;
        let deps = build_linked_engine_deps(home.path(), Some(&browsers_root), &vfs, &work, 4171);
        let value = run_host_sized_in_memory_engine(
            engine,
            deps,
            label,
            "dialing linked Collie engine failed",
            |reader, writer| {
                drive_collie_jsonrpc(
                    reader,
                    writer,
                    &spec.seed_url,
                    &settings,
                    label,
                    ColliePageRead::BrowserDom,
                    consume(driver.pid),
                )
            },
        )?;
        (
            value.record(&mut teardown),
            driver.clone(),
            Some(work.read(Row::CacheDigests)),
        )
    };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let cache_verify = policy.cache_verify();
    let lifetime = RenderedLifetimeEvidence {
        driver_process: driver,
        engine_process: Some(engine_process),
        engine_instance_id: next_engine_instance_id("collie"),
        browser_processes: browser.processes,
        browser_instance_ids: Vec::new(),
        browser_lifetime: BrowserLifetimeScope::FreshPerJob,
        session_reuse: SessionReuseScope::FreshPerJob,
        requested_page_cache: parse_page_cache_mode_value(spec.extra.get("page_cache")),
        applied_page_cache: parse_page_cache_mode_value(spec.extra.get("applied_page_cache")),
        requested_browser_cache_verify: cache_verify,
        applied_browser_cache_verify: cache_verify,
        opening_metrics: BrowserOpeningMetrics {
            cache_verify_mode: cache_verify,
            cache_digests: digests,
            ..BrowserOpeningMetrics::default()
        },
        identity_settings: None,
        lending_isolation: LendingIsolationEvidence::all_preserved(),
        sandbox: browser.sandbox,
        chrome_version: Some(version),
    };
    let mut output = collie_browser_output(item, first, elapsed_ms, lifetime);
    shutdown::annotate(&mut output, teardown);
    Ok(output)
}

fn collie_browser_output(
    item: AdapterItem,
    first: f64,
    elapsed_ms: f64,
    lifetime: RenderedLifetimeEvidence,
) -> AdapterTrialOutput {
    AdapterTrialOutput {
        ok: item.status == 200,
        error: (item.status != 200).then(|| format!("HTTP {}", item.status)),
        pages_fetched: 1,
        items: vec![item],
        browser_launched: true,
        elapsed_ms,
        collie_actions: None,
        delivery_timing: Some(DeliveryTiming::from_milestones(
            Some(first),
            Some(first),
            elapsed_ms,
            1,
        )),
        handler_calls: None,
        handled_mode: None,
        rendered_lifetime: Some(lifetime),
        teardown_error: None,
        container_pod: None,
        http_client: None,
    }
}

fn article_selector_fields() -> Value {
    json!({
        "title": { "locator": { "kind": "css", "selector": "title" } },
        "paragraphs": { "list": { "locator": { "kind": "css", "selector": "article.item > p" } } },
    })
}

#[derive(Clone, Copy)]
enum CollieArticleRead {
    SelectedParagraphs,
    Formats(ExtractionFormat),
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
    started: Instant,
    chrome: &mut ChromeVersionCache,
) -> Result<AdapterTrialOutput, MicroError> {
    let label = "compare/collie/extraction";
    let read = match (spec.guarantee_axis, ExtractionFormat::from_spec(spec)?) {
        (GuaranteeAxis::Matched, ExtractionFormat::Text) => CollieArticleRead::SelectedParagraphs,
        (_, format) => CollieArticleRead::Formats(format),
    };
    let (browsers_root, _) = verified_first_party_browser(spec, label, chrome)?;
    let (host, urls) = collie_extraction_urls(spec, pg_addr)?;
    let site_ip = resolve_scenario_site_ip(spec, &host, pg_addr)?;
    let settings = ablation_row.run_settings_for_hosts([(host.as_str(), site_ip.as_str())]);

    let home_dir = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp home for Collie extraction trial".to_owned(),
        source,
    })?;
    BrowserHomeSettings::from_spec(spec)?.write_to(home_dir.path())?;
    let mut teardown = None;
    let ((items, timing), browser_launched) =
        if let Some(shipped_bin) = spec_shipped_bin(spec, label)? {
            let items = run_attached_engine_with_identity(
                &shipped_bin,
                home_dir.path(),
                Some(&browsers_root),
                label,
                |stdout, stdin, _| {
                    collie_extraction::drive(stdout, stdin, &urls, &settings, read, started, label)
                },
            )?;
            let items = items.record(&mut teardown).value;
            let launched = !items.0.is_empty();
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
                    collie_extraction::drive(reader, writer, &urls, &settings, read, started, label)
                },
            )?;
            let launched = linked_browser_launched(&work, 0);
            (items.record(&mut teardown), launched)
        };
    let pages_fetched = items.iter().filter(|item| item.status == 200).count() as u64;
    let ok = pages_fetched == spec.expected_pages && items.len() as u64 == spec.expected_pages;
    let mut output = AdapterTrialOutput {
        ok,
        error: if ok {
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
        delivery_timing: Some(timing),
        handler_calls: None,
        handled_mode: None,
        rendered_lifetime: None,
        teardown_error: None,
        container_pod: None,
        http_client: None,
    };
    shutdown::annotate(&mut output, teardown);
    Ok(output)
}

mod collie_extraction {
    //! Drive one Collie article run over either the linked or attached connection.

    use std::time::Instant;

    use serde_json::{Value, json};
    use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};

    use super::{
        AdapterItem, CollieArticleRead, DeliveryTiming, ExtractionFormat, MicroError,
        article_selector_fields, check_rpc_ok, collie_navigation, open_collie_run_page, rpc_call,
    };

    const COLLIE_EXTRACTION_RUN_ID: &str = "collie-extraction";

    pub(super) async fn drive<R, W>(
        reader: R,
        mut writer: W,
        urls: &[String],
        settings: &Value,
        read: CollieArticleRead,
        started: Instant,
        label: &str,
    ) -> Result<(Vec<AdapterItem>, DeliveryTiming), MicroError>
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
        let mut first = None;
        let mut last = None;
        for url in urls {
            items.push(
                extract_single_collie_page(
                    &mut lines,
                    &mut writer,
                    &mut next_id,
                    &page_id,
                    url,
                    read,
                    label,
                )
                .await?,
            );
            let delivered = started.elapsed().as_secs_f64() * 1000.0;
            first.get_or_insert(delivered);
            last = Some(delivered);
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
        let timing = DeliveryTiming::from_milestones(
            first,
            last,
            started.elapsed().as_secs_f64() * 1000.0,
            items.len() as u64,
        );
        Ok((items, timing))
    }

    async fn extract_single_collie_page<R, W>(
        lines: &mut tokio::io::Lines<BufReader<R>>,
        writer: &mut W,
        next_id: &mut u64,
        page_id: &str,
        url: &str,
        read: CollieArticleRead,
        label: &str,
    ) -> Result<AdapterItem, MicroError>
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

        let (final_url, status) = collie_navigation(&navigated, label)?;
        if status != 200 {
            return Ok(AdapterItem {
                url: final_url,
                status,
                title: None,
                main_text: None,
                format: None,
                fields: None,
                script_marker: None,
                rendered_page: None,
                bytes: 0,
            });
        }

        let (method, params) = match read {
            CollieArticleRead::SelectedParagraphs => (
                "page.read",
                json!({
                    "page_id": page_id, "fields": article_selector_fields()
                }),
            ),
            CollieArticleRead::Formats(format) => (
                "page.formats",
                json!({
                    "page_id": page_id, "formats": format.crawl_formats_json(),
                }),
            ),
        };
        let reply = rpc_call(lines, writer, *next_id, method, &params, label).await?;
        *next_id += 1;
        check_rpc_ok(&reply, method, label)?;
        let document = &reply["result"];
        if let Some(document_url) = document["url"].as_str()
            && document_url != final_url
        {
            return Err(MicroError::WorkerFailed {
                brick: label.to_owned(),
                detail: format!("Collie read {document_url} after navigating to {final_url}"),
            });
        }
        let (title, main_text, format) = match read {
            CollieArticleRead::SelectedParagraphs => {
                let fields = &document["values"];
                (
                    fields["title"].as_str(),
                    crate::witness::snapshot::selected_article_text(fields),
                    ExtractionFormat::Text,
                )
            }
            CollieArticleRead::Formats(format) => (
                document["metadata"]["title"].as_str(),
                document[format.label()].as_str().map(str::to_owned),
                format,
            ),
        };
        let title = title.map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "));
        let bytes = main_text.as_deref().map_or(0, str::len) as u64;
        Ok(AdapterItem {
            url: final_url,
            status,
            title,
            main_text,
            format: Some(format.label().to_owned()),
            fields: None,
            script_marker: None,
            rendered_page: None,
            bytes,
        })
    }
}

/// Ensures `AD_HOSTS` stays referenced by Collie page-load checks.
#[must_use]
pub const fn collie_ad_hosts() -> &'static [&'static str; 6] {
    &AD_HOSTS
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt as _;

    use super::*;
    use crate::types::{Metric, ViewportSize};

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
            let outcome = foxhound_rpc::cold(
                cli_r,
                cli_w,
                "http://rendered.localhost:8080/sites/5/1",
                &json!({}),
                FoxhoundCrawlDrainMode::RawOutcomes,
                &mut FoxhoundTrial::start("rendered"),
                "test/foxhound-rpc",
            )
            .await
            .expect("drive_foxhound_crawl succeeds");
            assert_eq!(outcome.succeeded, 5);
            assert!(outcome.browser_launched);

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
            let outcome = foxhound_rpc::cold(
                cli_r,
                cli_w,
                "http://rendered.localhost:8080/sites/5/1",
                &json!({}),
                FoxhoundCrawlDrainMode::RawOutcomes,
                &mut FoxhoundTrial::start("rendered"),
                "test/foxhound-rpc-absent",
            )
            .await
            .expect("drive_foxhound_crawl succeeds");
            assert_eq!(outcome.succeeded, 0);
            assert!(
                !outcome.browser_launched,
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

    #[rstest::rstest]
    #[case::no_evidence(None, 0, false)]
    #[case::reported_browser_time(None, 15, true)]
    #[case::created_context(Some(Row::ContextsCreated), 0, true)]
    #[case::opened_page(Some(Row::PageOpeningCommands), 0, true)]
    fn linked_browser_launch_uses_counted_work_or_reported_time(
        #[case] row: Option<Row>,
        #[case] browser_time_ms: u64,
        #[case] expected: bool,
    ) {
        let work = CountedWork::default();
        if let Some(row) = row {
            work.count(row);
        }
        assert_eq!(
            browser_process::linked_browser_launched(&work, browser_time_ms),
            expected
        );
    }

    #[rstest::rstest]
    #[case::no_evidence(Vec::new(), 0, false)]
    #[case::reported_browser_time(Vec::new(), 10, true)]
    #[case::observed_root(
        vec![ProcessStartIdentity {pid: 123, start_time_ticks: Some(456), boot_id: None}],
        0,
        true
    )]
    fn attached_browser_launch_uses_observed_roots_or_reported_time(
        #[case] processes: Vec<ProcessStartIdentity>,
        #[case] browser_time_ms: u64,
        #[case] expected: bool,
    ) {
        let observation = BrowserObservation {
            processes,
            ..BrowserObservation::default()
        };
        assert_eq!(observation.launched(browser_time_ms), expected);
    }

    #[rstest::rstest]
    #[case::absent(json!({}), SandboxCondition::Unknown, SandboxCondition::Unknown)]
    #[case::unreported(json!({"weakened":[]}), SandboxCondition::Reduced, SandboxCondition::Reduced)]
    #[case::weakened(
        json!({"weakened":[{"key":"security.browser_sandbox","value":false}]}),
        SandboxCondition::Full,
        SandboxCondition::Disabled
    )]
    fn reported_weakening_takes_precedence_over_the_observed_sandbox(
        #[case] report: Value,
        #[case] sandbox: SandboxCondition,
        #[case] expected: SandboxCondition,
    ) {
        let observation = BrowserObservation {
            sandbox,
            ..BrowserObservation::default()
        };
        assert_eq!(observation.sandbox_for_report(&report), expected);
    }

    #[rstest::rstest]
    #[case::context_created(Some(Row::ContextsCreated), 0, true)]
    #[case::empty(None, 0, false)]
    #[case::previous_job_only(Some(Row::ContextsCreated), 1, false)]
    #[tokio::test]
    async fn linked_error_path_preserves_browser_launched_from_counted_work(
        #[case] row: Option<Row>,
        #[case] before: u64,
        #[case] expected: bool,
    ) {
        let work = CountedWork::default();
        if let Some(row) = row {
            work.count(row);
        }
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
                    "hello" => json!({
                        "product": "foxhound", "product_version": "0.0.0",
                        "protocol_version": PROTOCOL_VERSION.to_string(), "engine_instance": "linked",
                    }),
                    "crawl.start" => json!({
                        "run_id": "compare-layer3", "started_as": "new",
                        "lifecycle": "running", "needs": "foxhound",
                    }),
                    other => panic!("unexpected RPC {other}"),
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
        let result = foxhound_rpc::cold(
            cli_r,
            cli_w,
            "http://rendered.localhost:8080/sites/5/1",
            &json!({}),
            FoxhoundCrawlDrainMode::RawOutcomes,
            &mut FoxhoundTrial::start("rendered"),
            "test/foxhound-linked-err",
        )
        .await;
        srv_set.join_next().await.unwrap().unwrap();
        assert!(matches!(result, Err(MicroError::WorkerFailed { .. })));

        let Err(failure) = foxhound_output::linked(result, &work, before) else {
            panic!("a failed run must produce a trial failure");
        };
        let out = foxhound_output::finish(Err(failure), 12.5);

        assert!(!out.ok);
        assert!(out.error.is_some());
        assert_eq!(out.browser_launched, expected);
        assert_eq!(out.items, Vec::<AdapterItem>::new());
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
    fn matched_collie_extraction_resolves_the_article_host_and_disables_filter_lists() {
        let matched = CollieRow::Row0.run_settings_for_hosts([("article.localhost", "127.0.0.1")]);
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
    }

    #[test]
    fn default_collie_extraction_keeps_filter_lists_and_action_checks() {
        let default_settings =
            CollieRow::Default.run_settings_for_hosts([("article.localhost", "127.0.0.1")]);
        assert_eq!(
            default_settings["filter_lists"],
            json!({ "ads": true, "trackers": true, "annoyances": true })
        );
        assert_eq!(default_settings["action"]["force"], false);
    }

    const REQUESTED: &str = "http://article.localhost:8080/sites/2/1";
    const REDIRECTED: &str = "http://article.localhost:8080/sites/2/2";

    async fn collie_articles(
        urls: &[String],
        responses: &[Value],
    ) -> (
        Result<(Vec<AdapterItem>, DeliveryTiming), MicroError>,
        Vec<String>,
        Vec<Value>,
    ) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (reader, mut writer) = tokio::io::split(server);
        let serve = async {
            let mut lines = BufReader::new(reader).lines();
            let mut methods = Vec::new();
            let mut formats = Vec::new();
            let mut pages = urls.iter().zip(responses);
            let mut current = &Value::Null;
            while let Some(line) = lines.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let method = request["method"].as_str().unwrap();
                methods.push(method.to_owned());
                let result = match method {
                    "hello" => {
                        assert_eq!(request["params"]["needs"], "collie");
                        json!({
                            "protocol_version": PROTOCOL_VERSION.to_string(), "product": "collie",
                            "product_version": "0.0.0", "engine_instance": "articles",
                        })
                    }
                    "run.start" => json!({
                        "run_id": "collie-extraction", "started_as": "new",
                        "lifecycle": "running", "needs": "collie",
                    }),
                    "run.new_page" => json!({"page_id": "page-1"}),
                    "page.goto" => {
                        let (requested, response) =
                            pages.next().expect("one navigation per article");
                        assert_eq!(request["params"]["url"], requested.as_str());
                        current = response;
                        json!({"response": current})
                    }
                    "page.formats" => {
                        formats.push(request["params"]["formats"].clone());
                        let index = formats.len();
                        json!({
                            "url": current["url"],
                            "base_url": current["url"],
                            "main_content": "found",
                            "text": format!("Full body paragraph for article {index}."),
                            "metadata": {"title": format!("Article Title {index}")},
                        })
                    }
                    "run.finish" => json!({"run_id":"collie-extraction","lifecycle":"finished"}),
                    other => panic!("unexpected RPC {other}"),
                };
                let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":result});
                writer
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
            (methods, formats)
        };
        let settings = CollieRow::Row0.run_settings_for_hosts([("article.localhost", "127.0.0.1")]);
        let (reader, writer) = tokio::io::split(client);
        let drive = collie_extraction::drive(
            reader,
            writer,
            urls,
            &settings,
            CollieArticleRead::Formats(ExtractionFormat::Text),
            Instant::now(),
            "test/collie-extract",
        );
        let (delivery, (methods, formats)) = tokio::join!(drive, serve);
        (delivery, methods, formats)
    }

    #[rstest::rstest]
    #[case::missing_status(json!({"url": REDIRECTED}))]
    #[case::missing_final_url(json!({"status": 200}))]
    #[tokio::test]
    async fn collie_extraction_never_substitutes_a_requested_url_or_a_success_status(
        #[case] response: Value,
    ) {
        let (result, methods, formats) =
            collie_articles(&[REQUESTED.to_owned()], &[response]).await;

        assert!(matches!(result, Err(MicroError::WorkerFailed { .. })));
        assert_eq!(methods, ["hello", "run.start", "run.new_page", "page.goto"]);
        assert_eq!(formats, Vec::<Value>::new());
    }

    #[rstest::rstest]
    #[case::failed_navigation(
        json!({"url": REDIRECTED, "status": 503}), 503,
        &["hello", "run.start", "run.new_page", "page.goto", "run.finish"], None
    )]
    #[case::success(
        json!({"url": REDIRECTED, "status": 200}), 200,
        &["hello", "run.start", "run.new_page", "page.goto", "page.formats", "run.finish"],
        Some("Full body paragraph for article 1.")
    )]
    #[tokio::test]
    async fn collie_extraction_keeps_the_final_navigation_url_and_status(
        #[case] response: Value,
        #[case] status: u16,
        #[case] expected_methods: &[&str],
        #[case] text: Option<&str>,
    ) {
        let (result, methods, _) = collie_articles(&[REQUESTED.to_owned()], &[response]).await;

        let (items, _) = result.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].url, REDIRECTED);
        assert_eq!(items[0].status, status);
        assert_eq!(items[0].main_text.as_deref(), text);
        assert_eq!(methods, expected_methods);
    }

    #[tokio::test]
    async fn drive_collie_extraction_jsonrpc_uses_collie_page_goto_and_formats() {
        let urls = [REQUESTED.to_owned(), REDIRECTED.to_owned()];
        let responses = [
            json!({"url": REQUESTED, "status": 200, "status_text": "OK"}),
            json!({"url": REDIRECTED, "status": 200, "status_text": "OK"}),
        ];

        let (delivery, methods, formats) = collie_articles(&urls, &responses).await;

        let (items, timing) = delivery.unwrap();
        assert!(timing.first_result_ms.is_some());
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].url, REQUESTED);
        assert_eq!(items[0].status, 200);
        assert_eq!(items[0].title.as_deref(), Some("Article Title 1"));
        assert_eq!(
            items[0].main_text.as_deref(),
            Some("Full body paragraph for article 1.")
        );
        assert_eq!(items[0].bytes, 34);
        assert_eq!(items[1].url, REDIRECTED);
        assert_eq!(items[1].title.as_deref(), Some("Article Title 2"));
        assert_eq!(
            methods,
            [
                "hello",
                "run.start",
                "run.new_page",
                "page.goto",
                "page.formats",
                "page.goto",
                "page.formats",
                "run.finish",
            ]
        );
        assert_eq!(
            formats,
            [
                json!({"text":true,"metadata":true}),
                json!({"text":true,"metadata":true}),
            ]
        );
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
    fn an_attached_exit_error_overrides_a_complete_reply() {
        let dir = tempfile::tempdir().unwrap();
        let engine = write_executable_script(
            dir.path(),
            "exit-late.sh",
            "#!/bin/sh\necho done\necho late-failure >&2\nexit 23\n",
        );
        let error = run_attached_engine(
            &engine,
            dir.path(),
            None,
            "late exit",
            |stdout, _stdin| async move {
                let mut lines = BufReader::new(stdout).lines();
                assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("done"));
                Ok(1)
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("23") && error.contains("late-failure"),
            "{error}"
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

            let outcome = foxhound_rpc::cold(
                client_r,
                client_w,
                "http://article.localhost:8080/sites/1002/1",
                &json!({}),
                FoxhoundCrawlDrainMode::Extraction(ExtractionFormat::Text),
                &mut FoxhoundTrial::start("extraction"),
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
        assert!(outcome.0.delivery_error.is_none());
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

            let outcome = foxhound_rpc::cold(
                client_r,
                client_w,
                "http://article.localhost:8080/sites/1001/1",
                &json!({}),
                FoxhoundCrawlDrainMode::Extraction(ExtractionFormat::Text),
                &mut FoxhoundTrial::start("extraction"),
                "test-1001-broken",
            )
            .await
            .expect("drive returns outcome preserving fetch count");
            srv_set.join_next().await.unwrap().unwrap();
            outcome
        });

        assert_eq!(
            failed.succeeded, 1001,
            "observed fetch count must be preserved when delivery fails"
        );
        assert!(matches!(
            failed.delivery_error,
            Some(DeliveryError::Snapshot(
                SnapshotDrainError::MissingContinuation {
                    last_seen: 1000,
                    fixed_through: 1001,
                }
            ))
        ));
        assert_eq!(failed.items, Vec::<AdapterItem>::new());
        assert_eq!(failed.first_result_ms, None);
        assert_eq!(failed.last_consumed_ms, None);
    }

    #[test]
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

            let outcome = foxhound_rpc::cold(
                client_r,
                client_w,
                "http://realistic.localhost:8080/sites/1001/1",
                &json!({}),
                FoxhoundCrawlDrainMode::RawOutcomes,
                &mut FoxhoundTrial::start("raw"),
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
        assert!(outcome.delivery_error.is_none());
        assert!(outcome.first_result_ms.is_some());
        assert!(outcome.last_consumed_ms.is_some());
    }

    #[rstest::rstest]
    #[case::raw_matched("raw", GuaranteeAxis::Matched, Some(json!(0)))]
    #[case::raw_default("raw", GuaranteeAxis::Default, None)]
    #[case::realistic_matched("realistic", GuaranteeAxis::Matched, Some(json!(0)))]
    #[case::realistic_default("realistic", GuaranteeAxis::Default, None)]
    #[case::polite_matched("polite", GuaranteeAxis::Matched, Some(json!(0)))]
    #[case::polite_default("polite", GuaranteeAxis::Default, None)]
    #[case::handled_matched("handled", GuaranteeAxis::Matched, Some(json!(0)))]
    #[case::handled_default("handled", GuaranteeAxis::Default, None)]
    #[case::extraction_matched("extraction", GuaranteeAxis::Matched, Some(json!(0)))]
    #[case::extraction_default("extraction", GuaranteeAxis::Default, None)]
    #[case::rendered_matched("rendered", GuaranteeAxis::Matched, Some(json!(0)))]
    #[case::rendered_default("rendered", GuaranteeAxis::Default, None)]
    #[case::auto_matched("auto", GuaranteeAxis::Matched, Some(json!(0)))]
    #[case::auto_default("auto", GuaranteeAxis::Default, None)]
    fn matched_foxhound_disables_retries_without_changing_default_attempts(
        #[case] scenario: &str,
        #[case] axis: GuaranteeAxis,
        #[case] expected: Option<Value>,
    ) {
        let config = foxhound_settings_for_scenario(
            scenario,
            axis,
            "127.0.0.1",
            &["article.localhost".to_owned()],
            7,
            EngineTransportMode::Linked,
        );
        assert_eq!(
            config.settings_json.pointer("/crawl/retry/max"),
            expected.as_ref()
        );
    }

    #[test]
    fn handled_delivery_uses_one_consumer_clock_through_close() {
        let output: AdapterTrialOutput = serde_json::from_value(json!({
            "ok": true,
            "browser_launched": false,
            "handled_mode": "read",
            "elapsed_ms": 8.0,
            "delivery_timing": {
                "first_result_ms": 3.0,
                "last_consumed_ms": 6.0,
                "close_completed_ms": 8.0,
                "steady_rate_per_sec": null
            }
        }))
        .expect("Node delivery");
        let wrapped = foxhound_output::finish(Ok(output.clone()), 500.0);
        assert_eq!(wrapped, output, "outer harness time must stay external");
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
                                    == Some("data-rendered-viewport")
                                && req["params"]["extraction"]["fields"]["rendered_context"]
                                    ["attribute"]
                                    .as_str()
                                    == Some("data-rendered-context");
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
                                            "rendered_context": "fixture-origin",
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

            let outcome = foxhound_rpc::cold(
                client_r,
                client_w,
                "http://rendered.localhost:8080/sites/5/1",
                &json!({}),
                FoxhoundCrawlDrainMode::RenderedMarker,
                &mut FoxhoundTrial::start("rendered"),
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
        assert_eq!(
            outcome.items[4]
                .rendered_page
                .as_ref()
                .and_then(|p| p.public_context_marker.as_deref()),
            Some("fixture-origin"),
        );
        assert_eq!(outcome.observed_sandbox, SandboxCondition::Unknown);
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

    fn rendered_settings(spec: &AdapterTrialSpec) -> Result<TrialSettings, MicroError> {
        TrialSettings::from_spec(spec, "127.0.0.1", &["rendered.localhost".to_owned()])
    }

    #[test]
    fn matched_rendered_keeps_one_public_session_at_the_requested_concurrency() {
        let mut spec = rendered_spec_with_mismatched_expectations();
        spec.expected_pages = 500;
        spec.concurrency = 7;
        let matched = rendered_settings(&spec).unwrap();
        let identity = matched.rendered_identity.unwrap();
        assert_eq!(identity.profile.as_str(), "shared_public_identity");
        assert_eq!(identity.concurrent_pages, 7);
        assert_eq!(identity.session_pool_concurrency, None);
        assert!(identity.rotation.max_uses >= spec.expected_pages);
        let effective = &identity.resolved_settings;
        assert_eq!(effective["crawl"]["retry"]["max"], 0);
        assert_eq!(effective["browser"]["viewport"]["width"], 1280);
        assert_eq!(effective["security"]["browser_sandbox"], true);
        assert_eq!(effective["browser_cache"]["verify"], "changed");
        assert_eq!(matched.crawl.settings_json["crawl"], effective["crawl"]);
        assert_eq!(matched.crawl.settings_json["session"], effective["session"]);
    }

    #[rstest::rstest]
    #[case::single_page(1, 2)]
    #[case::many_pages(500, 7)]
    fn default_rendered_uses_the_shipped_session_pool_and_rotation(
        #[case] pages: u64,
        #[case] concurrency: u32,
    ) {
        let mut spec = rendered_spec_with_mismatched_expectations();
        spec.expected_pages = pages;
        spec.concurrency = concurrency;
        spec.guarantee_axis = GuaranteeAxis::Default;

        let default = rendered_settings(&spec).unwrap().rendered_identity.unwrap();

        assert_eq!(default.profile.as_str(), "actual_defaults");
        assert_eq!(default.session_pool_concurrency, Some(1));
        assert_eq!(default.rotation.max_uses, 50);
    }

    #[rstest::rstest]
    #[case::unknown_profile("identity_profile", json!("bad-label"))]
    #[case::page_reuse_override("page_reuse", json!(false))]
    #[case::page_reuse_string("page_reuse", json!("false"))]
    #[case::different_spare_page("spare_page", json!("blank"))]
    #[case::contexts_override("contexts_per_process", json!(1))]
    #[case::contexts_overflow("contexts_per_process", json!(u64::MAX))]
    #[case::session_age_override("session_max_age_ms", json!(5))]
    #[case::uses_string("session_max_uses", json!("600"))]
    #[case::negative_error_score("session_max_error_score", json!(-1))]
    #[case::zero_height("viewport", json!({ "width": 1280, "height": 0 }))]
    #[case::missing_height("viewport", json!({ "width": 1280 }))]
    #[case::unknown_cache_verification("browser_cache_verify", json!("invalid"))]
    #[case::sandbox_string("require_sandbox", json!("true"))]
    fn invalid_or_mislabeled_browser_controls_never_turn_into_defaults(
        #[case] name: &str,
        #[case] value: Value,
    ) {
        let mut spec = rendered_spec_with_mismatched_expectations();
        spec.guarantee_axis = GuaranteeAxis::Default;
        spec.extra.insert(name.to_owned(), value);

        assert!(matches!(
            rendered_settings(&spec),
            Err(MicroError::InvalidArgument(_))
        ));
    }

    #[test]
    fn sixteen_separate_identities_can_request_one_context_per_browser() {
        let mut spec = rendered_spec_with_mismatched_expectations();
        spec.guarantee_axis = GuaranteeAxis::Default;
        spec.extra.insert(
            "identity_profile".to_owned(),
            json!("sixteen_separate_identities"),
        );
        spec.extra
            .insert("contexts_per_process".to_owned(), json!(1));

        let diagnostic = rendered_settings(&spec).unwrap().rendered_identity.unwrap();

        assert_eq!(diagnostic.concurrent_pages, 16);
        assert_eq!(diagnostic.target_browser_processes, 16);
    }

    #[test]
    fn foxhound_rendered_browser_controls_stay_in_the_trial_home() {
        let env = goodfetch_test_support::TestEnv::new();
        let home = env.home().join("trial");
        let mut spec = rendered_spec_with_mismatched_expectations();
        spec.extra
            .insert("require_sandbox".to_owned(), json!(false));
        spec.extra
            .insert("browser_cache_verify".to_owned(), json!("every_launch"));

        let settings =
            TrialSettings::from_spec(&spec, "127.0.0.1", &["rendered.localhost".to_owned()])
                .expect("rendered trial settings");
        settings
            .browser_home()
            .expect("rendered trial has a browser policy")
            .write_to(&home)
            .expect("write trial configuration");

        let crawl = &settings.crawl.settings_json;
        assert!(crawl.pointer("/browser_cache/verify").is_none());
        assert!(crawl.pointer("/security/browser_sandbox").is_none());
        let version = ProductVersion::parse("0.0.0").expect("version");
        let files = goodfetch_engine::settings::SettingsFiles::of(&Home::new(home), &version);
        let cfg_text =
            std::fs::read_to_string(files.user_configuration()).expect("read configuration.toml");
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
    }

    #[test]
    fn rendered_settings_ignore_expected_viewport_and_keep_cache_in_the_trial_home() {
        let mut spec = rendered_spec_with_mismatched_expectations();
        spec.extra
            .insert("browser_cache_verify".to_owned(), json!("every_launch"));
        let settings =
            TrialSettings::from_spec(&spec, "127.0.0.1", &["rendered.localhost".to_owned()])
                .expect("rendered trial settings");
        let crawl = &settings.crawl.settings_json;
        assert_eq!(crawl["browser"]["viewport"]["width"], json!(1280));
        assert_eq!(crawl["browser"]["viewport"]["height"], json!(720));
        assert!(crawl.pointer("/browser_cache/verify").is_none());
    }

    fn rendered_trial_output(
        spec: &AdapterTrialSpec,
        items: Vec<AdapterItem>,
    ) -> AdapterTrialOutput {
        let process = ProcessStartIdentity {
            pid: 42,
            start_time_ticks: Some(100),
            boot_id: Some("boot".to_owned()),
        };
        let run = FoxhoundTransportRun {
            outcome: FoxhoundCrawlOutcome {
                succeeded: 1,
                items,
                browser_launched: true,
                browser_processes: Vec::new(),
                observed_sandbox: SandboxCondition::Disabled,
                delivery_error: None,
                first_result_ms: Some(5_555.0),
                last_consumed_ms: Some(6_000.0),
            },
            engine_process: process.clone(),
            engine_instance_id: "eng-1".to_owned(),
            cache_digests: Some(1),
        };
        foxhound_output::crawl(
            spec,
            &process,
            rendered_settings(spec).unwrap(),
            None,
            run,
            Instant::now(),
        )
    }

    #[test]
    fn rendered_delivery_uses_the_observed_viewport_and_sandbox_with_the_public_account() {
        let mut spec = rendered_spec_with_mismatched_expectations();
        spec.extra
            .insert("account".to_owned(), json!("not-configured"));
        spec.extra
            .insert("browser_cache_verify".to_owned(), json!("every_launch"));
        let items = vec![AdapterItem {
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

        let output = rendered_trial_output(&spec, items);

        let rp = output.items[0]
            .rendered_page
            .as_ref()
            .expect("rendered_page");
        assert_eq!(rp.account.as_deref(), Some("public"));
        assert_eq!(
            rp.viewport,
            Some(ViewportSize {
                width: 1280,
                height: 720,
            })
        );
        assert_eq!(rp.sandbox, Some(SandboxCondition::Disabled));
    }

    fn run_cold_trial(
        spec: &AdapterTrialSpec,
        run: impl FnOnce(Option<&Path>, Option<&Path>, bool) -> Result<(), MicroError>,
    ) -> AdapterTrialOutput {
        let env = goodfetch_test_support::TestEnv::new();
        let input = env.folder().join("spec.json");
        let output = env.folder().join("output.json");
        std::fs::write(&input, serde_json::to_vec(spec).unwrap()).unwrap();

        run(Some(&input), Some(&output), false).unwrap();
        serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap()
    }

    #[test]
    fn collie_does_not_count_an_invalid_target_as_a_browser_launch() {
        let mut spec = rendered_spec_with_mismatched_expectations();
        spec.scenario = "browser".to_owned();
        spec.proving_ground_addr = "bad addr".to_owned();
        let output = run_cold_trial(&spec, run_collie_competitor_cli);
        assert!(!output.ok);
        assert!(!output.browser_launched);
        assert!(output.rendered_lifetime.is_none());
        assert_eq!(output.pages_fetched, 0);
        assert_eq!(output.items, Vec::<AdapterItem>::new());
    }

    #[test]
    fn foxhound_lifetime_evidence_separates_opening_metrics_and_cache_and_sandbox() {
        let spec = rendered_spec_with_mismatched_expectations();
        let lt = rendered_trial_output(&spec, Vec::new())
            .rendered_lifetime
            .unwrap();
        // The engine startup interval and whole-crawl IO are not isolated
        // browser opening measurements. Only cache digests are counted here.
        assert!(matches!(
            lt.opening_metrics.elapsed_opening_ms,
            Metric::Missing(_)
        ));
        assert!(matches!(lt.opening_metrics.cpu_seconds, Metric::Missing(_)));
        assert!(matches!(lt.opening_metrics.bytes_read, Metric::Missing(_)));
        assert_eq!(lt.opening_metrics.cache_digests, Some(1));
        assert_eq!(lt.requested_page_cache, PageCacheMode::Cold);
        assert_eq!(lt.applied_page_cache, PageCacheMode::Unchanged);
        assert_eq!(lt.sandbox, SandboxCondition::Disabled);
        assert!(lt.lending_isolation.is_preserved());
    }

    #[test]
    fn matched_text_crawl_delivers_the_selected_article_paragraphs_and_observed_title() {
        let pg = crate::proving_ground::ProvingGroundHandle::start(4144, None)
            .expect("start proving ground");
        let mut spec = rendered_spec_with_mismatched_expectations();
        spec.scenario = "extraction".to_owned();
        spec.seed_url = format!("http://article.localhost:{}/sites/8/1", pg.address().port());
        spec.proving_ground_addr = pg.address().to_string();
        spec.expected_pages = 8;
        spec.render_js = false;
        spec.extract_main_content = true;
        spec.extra.clear();
        let answers = pg
            .get_json::<goodfetch_test_support::ArticleAnswers>(&format!(
                "{}/8",
                goodfetch_test_support::ROUTES.article_answers
            ))
            .expect("article oracle");
        let result = run_cold_trial(&spec, run_foxhound_competitor_cli);
        assert!(result.ok, "{:?}", result.error);
        assert!(!result.browser_launched);
        let verdict = crate::witness::snapshot::verify_article_delivery(
            &result.items,
            &answers,
            8,
            Some(ExtractionFormat::Text),
            &spec.seed_url,
        );
        assert!(verdict.ok, "{:?}", verdict.failure_reason);
        for page in &answers.pages {
            let item = result
                .items
                .iter()
                .find(|item| item.url.ends_with(&page.path))
                .unwrap();
            assert_eq!(item.title.as_deref(), Some(page.title.as_str()));
            assert_eq!(
                item.main_text.as_deref(),
                Some(page.paragraphs.join("\n\n").as_str())
            );
            assert_eq!(item.status, 0);
        }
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
        let out1 = runner.run_trial(&spec).expect("live session");
        assert!(out1.ok, "warm run 1 failed: {:?}", out1.error);
        let first_engine = runner.linked.as_ref().unwrap().engine_instance_id.clone();
        let out2 = runner.run_trial(&spec).expect("live session");
        assert!(out2.ok, "warm run 2 failed: {:?}", out2.error);
        assert_eq!(
            runner.linked.as_ref().unwrap().engine_instance_id,
            first_engine
        );
        for out in [out1, out2] {
            assert!(!out.browser_launched);
            assert!(out.rendered_lifetime.is_none());
        }
    }

    #[test]
    fn non_browser_trials_isolate_browsers_path_to_empty_no_browser_dir() {
        let home = TempDir::new().expect("temp home");
        let work = Metrics::default().counted_work().clone();
        let vfs = CountingVfs::register();

        let expected_empty = home.path().join("no-browser");
        assert_eq!(isolated_browsers_path(home.path(), None), expected_empty);

        let effective = isolated_browsers_path(home.path(), None);
        let deps_none =
            build_linked_engine_deps(home.path(), Some(effective.as_path()), &vfs, &work, 4174);
        assert_eq!(
            deps_none.home.browsers_path(),
            Some(expected_empty.as_path())
        );
        assert_eq!(
            deps_none
                .environment
                .get(OsStr::new(BROWSERS_PATH_VARIABLE)),
            Some(&expected_empty.as_os_str().to_os_string())
        );

        let custom = home.path().join("pinned-browsers");
        assert_eq!(isolated_browsers_path(home.path(), Some(&custom)), custom);
        let deps_some = build_linked_engine_deps(home.path(), Some(&custom), &vfs, &work, 4174);
        assert_eq!(deps_some.home.browsers_path(), Some(custom.as_path()));
        assert_eq!(
            deps_some
                .environment
                .get(OsStr::new(BROWSERS_PATH_VARIABLE)),
            Some(&custom.as_os_str().to_os_string())
        );
    }
}
