//! Foxhound Layer 2 minimal HTTP core, 12 single-feature ablation toggles,
//! full `Default` composite row, and real `goodfetch-foxhound` execution
//! (`Linked` in-process and `Attached` engine JSON-RPC; spec #4143, #4170).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use goodfetch_counted_work::CountedWork;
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
use goodfetch_protocol::settings::BROWSERS_PATH_VARIABLE;
use goodfetch_test_support::{CountingVfs, peak_resident_bytes, private_resident_bytes_of};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::task::JoinSet;

use crate::ablation::{
    AblationRowKind, AblationWorkerOutput, SettingDiff, check_rpc_ok, diff_settings, rpc_call,
};
use crate::bricks::build_runtime;
use crate::platform::{accumulate_ram_gb_seconds, self_cpu_time_ns};
use crate::schema::{CountingVfsMetrics, MicroError};
use crate::session::write_pretty_json;
use crate::telemetry::{merge_counted_work, snapshot_counted_work};
use crate::types::Metric;

/// Host served by the local Proving ground for Foxhound ablation crawls.
pub const FOXHOUND_ABLATION_HOST: &str = "article.localhost";

/// Constant handler concurrency held fixed across all Foxhound ablation rows so
/// Politeness rows isolate Politeness alone without confounding concurrency.
pub const FOXHOUND_HANDLER_CONCURRENCY: u64 = 8;

/// Canonical Foxhound ablation rows: minimal HTTP core, 12 single-feature
/// toggles, and the full `Default` composite row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FoxhoundRow {
    /// Minimal HTTP core (all optional features off, `run_state.durability: off`, `Linked` in-process).
    Core,
    /// Single-feature toggle: `site_preferences.respect_robots_txt = true`.
    RobotsTxt,
    /// Single-feature toggle: in-memory run-private Politeness (`politeness.sharing = "run"`, `domain.concurrency = 8`).
    PolitenessRam,
    /// Single-feature toggle: SQLite shared Politeness (`politeness.sharing = "shared"`, `domain.concurrency = 8`).
    PolitenessShared,
    /// Single-feature toggle: `frontier.learning = true`.
    Learning,
    /// Single-feature toggle: `provenance.log = true`.
    Provenance,
    /// Single-feature toggle: `dataset.records = true`.
    Records,
    /// Single-feature toggle: `fetch.block_classification = true`.
    BlockClassification,
    /// Single-feature toggle: embedded Filter lists (`ads`, `trackers`, `annoyances` all `true`).
    FilterLists,
    /// Single-feature toggle: `run_state.durability = "fast"`.
    DurabilityFast,
    /// Single-feature toggle: `run_state.durability = "batch"`.
    DurabilityBatch,
    /// Single-feature toggle: `run_state.durability = "full"`.
    DurabilityFull,
    /// Single-feature toggle: Attached engine JSON-RPC (`Attached`) vs in-process (`Linked`).
    AttachedIpc,
    /// Composite row representing Foxhound's default HTTP crawl profile.
    Default,
}

impl FoxhoundRow {
    /// All 14 Foxhound ablation rows in canonical report order (`Core`, 12 single toggles, `Default`).
    #[must_use]
    pub const fn all() -> [Self; 14] {
        [
            Self::Core,
            Self::RobotsTxt,
            Self::PolitenessRam,
            Self::PolitenessShared,
            Self::Learning,
            Self::Provenance,
            Self::Records,
            Self::BlockClassification,
            Self::FilterLists,
            Self::DurabilityFast,
            Self::DurabilityBatch,
            Self::DurabilityFull,
            Self::AttachedIpc,
            Self::Default,
        ]
    }

    /// All 12 single-feature ablation toggles.
    #[must_use]
    pub const fn single_toggles() -> [Self; 12] {
        [
            Self::RobotsTxt,
            Self::PolitenessRam,
            Self::PolitenessShared,
            Self::Learning,
            Self::Provenance,
            Self::Records,
            Self::BlockClassification,
            Self::FilterLists,
            Self::DurabilityFast,
            Self::DurabilityBatch,
            Self::DurabilityFull,
            Self::AttachedIpc,
        ]
    }

    /// Single-feature toggles that are active in Foxhound's `Default` profile
    /// (used to compute interaction overhead `Default - (Core + sum(marginals))`).
    #[must_use]
    pub const fn default_active_toggles() -> [Self; 8] {
        [
            Self::RobotsTxt,
            Self::PolitenessShared,
            Self::Learning,
            Self::Provenance,
            Self::Records,
            Self::BlockClassification,
            Self::FilterLists,
            Self::DurabilityBatch,
        ]
    }

    /// Stable CLI/report identifier (e.g. `core`, `+robots_txt`, `+durability:batch`, `default`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::RobotsTxt => "+robots_txt",
            Self::PolitenessRam => "+politeness_ram",
            Self::PolitenessShared => "+politeness_shared",
            Self::Learning => "+learning",
            Self::Provenance => "+provenance",
            Self::Records => "+records",
            Self::BlockClassification => "+block_classification",
            Self::FilterLists => "+filter_lists",
            Self::DurabilityFast => "+durability:fast",
            Self::DurabilityBatch => "+durability:batch",
            Self::DurabilityFull => "+durability:full",
            Self::AttachedIpc => "+attached_ipc",
            Self::Default => "default",
        }
    }

    /// Parses a CLI `--feature <name>` selector (accepting with or without leading `+`).
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::UnknownTarget`] if `raw` does not match any Foxhound row.
    pub fn parse(raw: &str) -> Result<Self, MicroError> {
        let normalized = raw.trim().strip_prefix('+').unwrap_or(raw.trim());
        match normalized {
            "core" => Ok(Self::Core),
            "robots_txt" => Ok(Self::RobotsTxt),
            "politeness_ram" => Ok(Self::PolitenessRam),
            "politeness_shared" => Ok(Self::PolitenessShared),
            "learning" => Ok(Self::Learning),
            "provenance" => Ok(Self::Provenance),
            "records" => Ok(Self::Records),
            "block_classification" => Ok(Self::BlockClassification),
            "filter_lists" => Ok(Self::FilterLists),
            "durability:fast" => Ok(Self::DurabilityFast),
            "durability:batch" => Ok(Self::DurabilityBatch),
            "durability:full" => Ok(Self::DurabilityFull),
            "attached_ipc" => Ok(Self::AttachedIpc),
            "default" => Ok(Self::Default),
            _ => Err(MicroError::UnknownTarget {
                target: format!("foxhound/{raw}"),
            }),
        }
    }

    /// Classifies this row as baseline core, single-feature toggle, or composite default.
    #[must_use]
    pub const fn kind(self) -> AblationRowKind {
        match self {
            Self::Core => AblationRowKind::Core,
            Self::Default => AblationRowKind::DefaultComposite,
            _ => AblationRowKind::SingleFeatureToggle,
        }
    }

    /// Human-readable description of what this row measures.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Core => {
                "Foxhound minimal HTTP core (all optional features off, durability=off, Linked)"
            }
            Self::RobotsTxt => "Enable RFC 9309 robots.txt fetch and evaluation",
            Self::PolitenessRam => "Enable in-memory run-private Politeness pacing",
            Self::PolitenessShared => "Enable SQLite shared Politeness Delegations",
            Self::Learning => "Enable Frontier URL pattern learning",
            Self::Provenance => "Enable per-record Provenance logging",
            Self::Records => "Enable Dataset Record persistence",
            Self::BlockClassification => "Enable HTTP block-page classification",
            Self::FilterLists => "Enable embedded EasyList/EasyPrivacy/Annoyances Filter lists",
            Self::DurabilityFast => "Set run_state.durability = fast (synchronous=NORMAL)",
            Self::DurabilityBatch => "Set run_state.durability = batch (batched synced commits)",
            Self::DurabilityFull => "Set run_state.durability = full (per-attempt synced commits)",
            Self::AttachedIpc => {
                "Switch engine transport from in-process Linked to Attached engine JSON-RPC"
            }
            Self::Default => {
                "Full Foxhound default HTTP profile (composite of default-active features)"
            }
        }
    }

    /// Whether this row runs over Attached engine JSON-RPC IPC rather than `Linked` in-process.
    #[must_use]
    pub const fn uses_attached_ipc(self) -> bool {
        matches!(self, Self::AttachedIpc)
    }

    /// Canonical resolved settings map verified by `--dry-run`.
    ///
    /// Every single-feature toggle differs from [`Self::Core`] in **strictly one**
    /// key so single-factor ablation isolation is mechanically verifiable.
    #[must_use]
    pub fn resolved_settings(self) -> BTreeMap<String, Value> {
        let mut map = core_settings_map();
        match self {
            Self::Core => {}
            Self::RobotsTxt => {
                map.insert(
                    "site_preferences.respect_robots_txt".to_owned(),
                    json!(true),
                );
            }
            Self::PolitenessRam => {
                map.insert(
                    "politeness".to_owned(),
                    json!({
                        "sharing": "run",
                        "domain": { "delay": 0, "concurrency": FOXHOUND_HANDLER_CONCURRENCY },
                    }),
                );
            }
            Self::PolitenessShared => {
                map.insert(
                    "politeness".to_owned(),
                    json!({
                        "sharing": "shared",
                        "domain": { "delay": 0, "concurrency": FOXHOUND_HANDLER_CONCURRENCY },
                    }),
                );
            }
            Self::Learning => {
                map.insert("frontier.learning".to_owned(), json!(true));
            }
            Self::Provenance => {
                map.insert("provenance.log".to_owned(), json!(true));
            }
            Self::Records => {
                map.insert("dataset.records".to_owned(), json!(true));
            }
            Self::BlockClassification => {
                map.insert("fetch.block_classification".to_owned(), json!(true));
            }
            Self::FilterLists => {
                map.insert(
                    "filter_lists".to_owned(),
                    json!({ "ads": true, "trackers": true, "annoyances": true }),
                );
            }
            Self::DurabilityFast => {
                map.insert("run_state.durability".to_owned(), json!("fast"));
            }
            Self::DurabilityBatch => {
                map.insert("run_state.durability".to_owned(), json!("batch"));
            }
            Self::DurabilityFull => {
                map.insert("run_state.durability".to_owned(), json!("full"));
            }
            Self::AttachedIpc => {
                map.insert("engine.transport".to_owned(), json!("attached_ipc"));
            }
            Self::Default => {
                map.insert(
                    "site_preferences.respect_robots_txt".to_owned(),
                    json!(true),
                );
                map.insert(
                    "politeness".to_owned(),
                    json!({
                        "sharing": "shared",
                        "domain": { "delay": 0, "concurrency": FOXHOUND_HANDLER_CONCURRENCY },
                    }),
                );
                map.insert("frontier.learning".to_owned(), json!(true));
                map.insert("provenance.log".to_owned(), json!(true));
                map.insert("dataset.records".to_owned(), json!(true));
                map.insert("fetch.block_classification".to_owned(), json!(true));
                map.insert(
                    "filter_lists".to_owned(),
                    json!({ "ads": true, "trackers": true, "annoyances": true }),
                );
                map.insert("run_state.durability".to_owned(), json!("batch"));
            }
        }
        map
    }

    /// Computes exact key-level differences between `self` and [`Self::Core`].
    #[must_use]
    pub fn diff_from_core(self) -> Vec<SettingDiff> {
        diff_settings(&Self::Core.resolved_settings(), &self.resolved_settings())
    }

    /// Emits the real Foxhound `crawl.start` `settings` JSON passed to the
    /// engine when crawling `host` resolved to `site_ip`.
    #[must_use]
    pub fn crawl_settings_json(self, site_ip: &str, host: &str) -> Value {
        let resolved = self.resolved_settings();
        let durability = resolved["run_state.durability"].as_str().unwrap_or("off");
        let robots = resolved["site_preferences.respect_robots_txt"]
            .as_bool()
            .unwrap_or(false);
        let politeness = &resolved["politeness"];
        let handler_concurrency = resolved["crawl.handler.concurrency"]
            .as_u64()
            .unwrap_or(FOXHOUND_HANDLER_CONCURRENCY);
        let learning = resolved["frontier.learning"].as_bool().unwrap_or(false);
        let provenance = resolved["provenance.log"].as_bool().unwrap_or(false);
        let records = resolved["dataset.records"].as_bool().unwrap_or(false);
        let block_class = resolved["fetch.block_classification"]
            .as_bool()
            .unwrap_or(false);
        let filter_lists = &resolved["filter_lists"];

        json!({
            "network": { "resolve": { host: [site_ip] } },
            "egress": { "private_ranges": [host], "offline": true },
            "browser_cache": { "read_only": true },
            "fetch": {
                "tier": "http",
                "block_classification": block_class,
            },
            "run_state": { "durability": durability },
            "site_preferences": { "respect_robots_txt": robots },
            "politeness": politeness,
            "crawl": { "handler": { "concurrency": handler_concurrency } },
            "frontier": { "learning": learning },
            "provenance": { "log": provenance },
            "dataset": { "records": records },
            "filter_lists": filter_lists,
        })
    }
}

fn core_settings_map() -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    map.insert("fetch.tier".to_owned(), json!("http"));
    map.insert("run_state.durability".to_owned(), json!("off"));
    map.insert(
        "site_preferences.respect_robots_txt".to_owned(),
        json!(false),
    );
    // `goodfetch-frontier` disables Politeness when `domain.concurrency` is null and `domain.delay` is 0.
    map.insert(
        "politeness".to_owned(),
        json!({
            "sharing": "run",
            "domain": { "delay": 0, "concurrency": Value::Null },
        }),
    );
    map.insert(
        "crawl.handler.concurrency".to_owned(),
        json!(FOXHOUND_HANDLER_CONCURRENCY),
    );
    map.insert("frontier.learning".to_owned(), json!(false));
    map.insert("provenance.log".to_owned(), json!(false));
    map.insert("dataset.records".to_owned(), json!(false));
    map.insert("fetch.block_classification".to_owned(), json!(false));
    map.insert(
        "filter_lists".to_owned(),
        json!({ "ads": false, "trackers": false, "annoyances": false }),
    );
    map.insert("engine.transport".to_owned(), json!("linked"));
    map
}

/// Telemetry emitted by the Attached engine subprocess on clean EOF shutdown so
/// `+attached_ipc` reports real engine-side `CountingVfs`, `CountedWork`, CPU,
/// and memory counters instead of zeroed client-side counters.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct AttachedEngineTelemetry {
    counting_vfs: CountingVfsMetrics,
    counted_work: Metric<BTreeMap<String, u64>>,
    cpu_user_s: f64,
    cpu_sys_s: f64,
    memory_peak_bytes: u64,
}

/// Runs the real `goodfetch-foxhound` engine over stdin/stdout JSON-RPC for
/// the `+attached_ipc` Attached engine subprocess (`__ablation-attached-engine`).
///
/// # Errors
///
/// Returns [`MicroError`] if engine initialization, attached execution, or
/// telemetry persistence fails.
#[inline(never)]
#[expect(
    clippy::cast_precision_loss,
    reason = "nanosecond CPU durations in attached engine telemetry fit cleanly in f64"
)]
pub fn run_foxhound_attached_engine(
    home_dir: &Path,
    telemetry_out: Option<&Path>,
) -> Result<(), MicroError> {
    let metrics = Metrics::default();
    let work = metrics.counted_work().clone();
    let engine = build_foxhound_engine("ablation/foxhound-attached-engine", metrics)?;
    let runtime = build_runtime("ablation/foxhound-attached-engine", 2, 2)?;
    let vfs = CountingVfs::register();
    let deps = foxhound_dependencies(home_dir, Some(vfs.name().to_owned()), work.clone());

    let pid = std::process::id();
    let rss_before = private_resident_bytes_of(pid)
        .or_else(|_| peak_resident_bytes())
        .unwrap_or(0);
    let (user_before, sys_before) = self_cpu_time_ns();

    runtime
        .block_on(engine.run_attached(Network::Os, deps))
        .map_err(|err| MicroError::WorkerFailed {
            brick: "ablation/foxhound-attached-engine".to_owned(),
            detail: format!("Foxhound Attached engine failed: {err}"),
        })?;

    if let Some(path) = telemetry_out {
        let (user_after, sys_after) = self_cpu_time_ns();
        let rss_after = private_resident_bytes_of(pid)
            .or_else(|_| peak_resident_bytes())
            .unwrap_or(rss_before);
        let peak_rss = peak_resident_bytes()
            .unwrap_or(rss_after)
            .max(rss_after)
            .max(rss_before);
        let telemetry = AttachedEngineTelemetry {
            counting_vfs: CountingVfsMetrics {
                syncs: vfs.syncs(),
                opens: vfs.opens(),
            },
            counted_work: snapshot_counted_work(&work),
            cpu_user_s: user_after.saturating_sub(user_before) as f64 / 1_000_000_000.0,
            cpu_sys_s: sys_after.saturating_sub(sys_before) as f64 / 1_000_000_000.0,
            memory_peak_bytes: peak_rss,
        };
        write_pretty_json(Some(path), &telemetry, "AttachedEngineTelemetry")?;
    }
    Ok(())
}

/// Executes one real Foxhound ablation crawl of `pages` pages against the local
/// Proving ground at `pg_addr` (`article.localhost/sites/<pages>/1`), capturing
/// `CountedWork`, `CountingVfs` (`fsync`s), wall time, CPU time, and RSS.
///
/// # Errors
///
/// Returns [`MicroError`] if the crawl fails or does not complete cleanly.
#[expect(
    clippy::cast_precision_loss,
    reason = "wall and CPU durations in ablation worker telemetry fit cleanly in f64"
)]
#[inline(never)]
#[expect(
    clippy::disallowed_methods,
    reason = "creates an isolated temporary home directory for one Foxhound ablation run"
)]
pub fn run_foxhound_worker(
    row: FoxhoundRow,
    pg_addr: SocketAddr,
    pages: u64,
    attached_engine_bin: &Path,
) -> Result<AblationWorkerOutput, MicroError> {
    let label = format!("ablation/foxhound/{}", row.name());
    let home = TempDir::new().map_err(|source| MicroError::Io {
        context: format!("creating temp home for {label}"),
        source,
    })?;
    let site_ip = pg_addr.ip().to_string();
    let start_url = format!(
        "http://{FOXHOUND_ABLATION_HOST}:{}/sites/{pages}/1",
        pg_addr.port()
    );
    let settings = row.crawl_settings_json(&site_ip, FOXHOUND_ABLATION_HOST);
    let metrics = Metrics::default();
    let work = metrics.counted_work().clone();
    let vfs = CountingVfs::register();

    let pid = std::process::id();
    let rss_before = private_resident_bytes_of(pid)
        .or_else(|_| peak_resident_bytes())
        .unwrap_or(0);
    let (user_before, sys_before) = self_cpu_time_ns();
    let wall_start = Instant::now();

    let (verified_pages, child_telemetry) = if row.uses_attached_ipc() {
        let (verified, telemetry) = run_crawl_over_attached_engine(
            attached_engine_bin,
            home.path(),
            &start_url,
            &settings,
            &label,
        )?;
        (verified, Some(telemetry))
    } else {
        let verified = run_crawl_linked(home.path(), &vfs, metrics, &start_url, &settings, &label)?;
        (verified, None)
    };

    let wall_elapsed = wall_start.elapsed();
    let (user_after, sys_after) = self_cpu_time_ns();
    let rss_after = private_resident_bytes_of(pid)
        .or_else(|_| peak_resident_bytes())
        .unwrap_or(rss_before);
    let mut peak_rss = peak_resident_bytes()
        .unwrap_or(rss_after)
        .max(rss_after)
        .max(rss_before);

    let wall_s = wall_elapsed.as_secs_f64();
    let mut cpu_user_s = user_after.saturating_sub(user_before) as f64 / 1_000_000_000.0;
    let mut cpu_sys_s = sys_after.saturating_sub(sys_before) as f64 / 1_000_000_000.0;
    let mut counted_work = snapshot_counted_work(&work);
    let mut counting_vfs = CountingVfsMetrics {
        syncs: vfs.syncs(),
        opens: vfs.opens(),
    };

    if let Some(child) = child_telemetry {
        cpu_user_s += child.cpu_user_s;
        cpu_sys_s += child.cpu_sys_s;
        peak_rss = peak_rss.saturating_add(child.memory_peak_bytes);
        counting_vfs.syncs = counting_vfs.syncs.saturating_add(child.counting_vfs.syncs);
        counting_vfs.opens = counting_vfs.opens.saturating_add(child.counting_vfs.opens);
        counted_work = merge_counted_work([counted_work, child.counted_work]);
    }

    let ram_gb_s = accumulate_ram_gb_seconds(peak_rss, wall_s);

    Ok(AblationWorkerOutput {
        row_name: row.name().to_owned(),
        pages_requested: pages,
        verified_results: verified_pages.max(1),
        wall_ms: wall_s * 1_000.0,
        cpu_user_s,
        cpu_sys_s,
        ram_gb_s,
        memory_peak_bytes: peak_rss,
        bytes_transferred: 0,
        counted_work,
        counting_vfs,
    })
}

fn build_foxhound_engine(label: &str, metrics: Metrics) -> Result<Engine, MicroError> {
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition();
    Engine::new(identity, &composition)
        .map(|engine| engine.with_metrics(metrics))
        .map_err(|err| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("Foxhound Engine::new failed: {err}"),
        })
}

/// Returns an isolated empty browser cache path under `home_dir` for
/// HTTP-only Foxhound ablation runs (`fetch.tier = "http"`) so
/// `BrowserSource::Installed` hosts (Linux arm64 / musl) never probe
/// `/usr/bin/chromium` and fire `ForcedWallTest::Probe`.
fn no_browser_path(home_dir: &Path) -> PathBuf {
    home_dir.join("no-browser")
}

#[expect(
    clippy::disallowed_methods,
    reason = "uses deterministic seeded Entropy for repeatable Foxhound ablation benchmark runs (ADR 0059)"
)]
fn foxhound_dependencies(
    home_dir: &Path,
    vfs_name: Option<String>,
    work: CountedWork,
) -> Dependencies {
    let browsers_path = no_browser_path(home_dir);
    let mut environment = BTreeMap::new();
    environment.insert(
        OsString::from(BROWSERS_PATH_VARIABLE),
        browsers_path.as_os_str().to_os_string(),
    );
    Dependencies {
        environment,
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(home_dir.to_owned()).with_browsers_path(Some(browsers_path)),
        clock: Clock::system(),
        entropy: Entropy::seeded(4170),
        blocking: BlockingPolicy::Threads,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions {
            vfs: vfs_name.clone(),
            work: work.clone(),
            ..RunStateOptions::default()
        },
        politeness: PolitenessOptions {
            vfs: vfs_name,
            work,
            ..PolitenessOptions::default()
        },
    }
}

fn run_crawl_linked(
    home_dir: &Path,
    vfs: &CountingVfs,
    metrics: Metrics,
    start_url: &str,
    settings: &Value,
    label: &str,
) -> Result<u64, MicroError> {
    let work = metrics.counted_work().clone();
    let engine = build_foxhound_engine(label, metrics)?;
    let runtime = build_runtime(label, 2, 2)?;
    let deps = foxhound_dependencies(home_dir, Some(vfs.name().to_owned()), work);
    runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let mut server_set = JoinSet::new();
        server_set
            .spawn(async move { engine.run_attached(Network::InMemory(network), deps).await });

        let (reader, writer) = dialer
            .connect()
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: label.to_owned(),
                detail: format!("dialing linked Foxhound engine failed: {err}"),
            })?
            .split();

        let verified = drive_foxhound_jsonrpc(reader, writer, start_url, settings, label).await?;
        drop(dialer);
        let _ = server_set.join_next().await;
        Ok(verified)
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "spawns the Foxhound Attached engine subprocess and reads its telemetry JSON synchronously"
)]
fn run_crawl_over_attached_engine(
    attached_engine_bin: &Path,
    home_dir: &Path,
    start_url: &str,
    settings: &Value,
    label: &str,
) -> Result<(u64, AttachedEngineTelemetry), MicroError> {
    let telemetry_path = home_dir.join("attached-engine-telemetry.json");
    let browsers_path = no_browser_path(home_dir);
    let mut child = Command::new(attached_engine_bin)
        .args([
            "__ablation-attached-engine",
            "--product",
            "foxhound",
            "--home",
            &home_dir.display().to_string(),
            "--telemetry-out",
            &telemetry_path.display().to_string(),
        ])
        .env(BROWSERS_PATH_VARIABLE, &browsers_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|source| MicroError::Io {
            context: format!(
                "spawning Foxhound Attached engine `{}`",
                attached_engine_bin.display()
            ),
            source,
        })?;

    let stdin = child.stdin.take().ok_or_else(|| MicroError::WorkerFailed {
        brick: label.to_owned(),
        detail: "Foxhound Attached engine stdin unavailable".to_owned(),
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: "Foxhound Attached engine stdout unavailable".to_owned(),
        })?;

    let runtime = build_runtime(label, 2, 2)?;
    let result = runtime.block_on(async {
        let tokio_stdout =
            tokio::process::ChildStdout::from_std(stdout).map_err(|source| MicroError::Io {
                context: "wrapping Attached engine stdout".to_owned(),
                source,
            })?;
        let tokio_stdin =
            tokio::process::ChildStdin::from_std(stdin).map_err(|source| MicroError::Io {
                context: "wrapping Attached engine stdin".to_owned(),
                source,
            })?;
        drive_foxhound_jsonrpc(tokio_stdout, tokio_stdin, start_url, settings, label).await
    });

    // Wait cleanly after stdin EOF so the Attached engine flushes its telemetry file.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut exited = false;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => {
                exited = true;
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    if !exited {
        let _ = child.kill();
        let _ = child.wait();
    }

    let verified = result?;
    let raw =
        std::fs::read_to_string(&telemetry_path).map_err(|source| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!(
                "missing Foxhound Attached engine telemetry `{}`: {source}",
                telemetry_path.display()
            ),
        })?;
    let telemetry: AttachedEngineTelemetry =
        serde_json::from_str(&raw).map_err(|source| MicroError::Json {
            context: format!(
                "parsing Foxhound Attached engine telemetry `{}`",
                telemetry_path.display()
            ),
            source,
        })?;
    Ok((verified, telemetry))
}

async fn drive_foxhound_jsonrpc<R, W>(
    reader: R,
    mut writer: W,
    start_url: &str,
    settings: &Value,
    label: &str,
) -> Result<u64, MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = BufReader::new(reader).lines();

    let hello_reply = rpc_call(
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
    check_rpc_ok(&hello_reply, "hello", label)?;

    let start_reply = rpc_call(
        &mut lines,
        &mut writer,
        2,
        "crawl.start",
        &json!({
            "run_id": "ablation",
            "seeds": [{ "url": start_url, "label": "page" }],
            "datasets": [],
            "extraction": { "formats": { "text": true }, "follow": "scope" },
            "settings": settings,
        }),
        label,
    )
    .await?;
    check_rpc_ok(&start_reply, "crawl.start", label)?;

    let finish_reply = rpc_call(
        &mut lines,
        &mut writer,
        3,
        "run.finish",
        &json!({ "run_id": "ablation" }),
        label,
    )
    .await?;
    check_rpc_ok(&finish_reply, "run.finish", label)?;

    let _ = writer.shutdown().await;

    let report = &finish_reply["result"];
    let lifecycle = report["lifecycle"].as_str().unwrap_or("");
    if lifecycle != "finished" {
        return Err(MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("Foxhound crawl did not finish cleanly: {report}"),
        });
    }
    let succeeded = report["requests"]["succeeded"]
        .as_u64()
        .or_else(|| report["pages"]["succeeded"].as_u64())
        .or_else(|| report["counts"]["succeeded"].as_u64())
        .unwrap_or(1);
    Ok(succeeded)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn foxhound_ablation_deps_isolate_browsers_path_to_empty_no_browser_dir() {
        let home = TempDir::new().expect("temp home");
        let work = Metrics::default().counted_work().clone();
        let expected = home.path().join("no-browser");

        let deps = foxhound_dependencies(home.path(), None, work);
        assert_eq!(deps.home.browsers_path(), Some(expected.as_path()));
        assert_eq!(
            deps.environment.get(OsStr::new(BROWSERS_PATH_VARIABLE)),
            Some(&expected.as_os_str().to_os_string())
        );
    }
}
