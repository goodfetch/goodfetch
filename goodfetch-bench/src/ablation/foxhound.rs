//! Foxhound Layer 2 minimal HTTP core, 12 single-feature ablation toggles,
//! full `Default` composite row, and real `goodfetch-foxhound` execution
//! (`Linked` in-process and `Attached` sidecar JSON-RPC; spec #4143, #4170).
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench spawns isolated sidecar processes and temp homes synchronously (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_test_support::{CountingVfs, peak_resident_bytes, private_resident_bytes_of};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::task::JoinSet;

use crate::ablation::{AblationRowKind, AblationWorkerOutput, SettingDiff};
use crate::bricks::build_runtime;
use crate::platform::{accumulate_ram_gb_seconds, self_cpu_time_ns};
use crate::schema::{CountingVfsMetrics, MicroError};
use crate::telemetry::snapshot_counted_work;

/// Host served by the local Proving ground for Foxhound ablation crawls.
pub const FOXHOUND_ABLATION_HOST: &str = "article.localhost";

/// Canonical Foxhound ablation rows: minimal HTTP core, 12 single-feature
/// toggles, and the full `Default` composite row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FoxhoundRow {
    /// Minimal HTTP core (all optional features off, `run_state.durability: off`, `Linked` in-process).
    Core,
    /// Single-feature toggle: `site_preferences.respect_robots_txt = true`.
    RobotsTxt,
    /// Single-feature toggle: in-memory run-private Politeness (`politeness.sharing = "run"`).
    PolitenessRam,
    /// Single-feature toggle: SQLite shared Politeness (`politeness.sharing = "shared"`).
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
    /// Single-feature toggle: sidecar JSON-RPC (`Attached`) vs in-process (`Linked`).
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
                "Switch engine transport from in-process Linked to sidecar JSON-RPC"
            }
            Self::Default => {
                "Full Foxhound default HTTP profile (composite of default-active features)"
            }
        }
    }

    /// Whether this row runs over sidecar JSON-RPC IPC rather than `Linked` in-process.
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
                    json!({ "mode": "ram", "sharing": "run", "delay_ms": 0, "concurrency": 4 }),
                );
            }
            Self::PolitenessShared => {
                map.insert(
                    "politeness".to_owned(),
                    json!({ "mode": "shared", "sharing": "shared", "delay_ms": 0, "concurrency": 4 }),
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
                    json!({ "mode": "shared", "sharing": "shared", "delay_ms": 0, "concurrency": 4 }),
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
        let base = Self::Core.resolved_settings();
        let current = self.resolved_settings();
        let mut diffs = Vec::new();
        for (key, value) in &current {
            if base.get(key) != Some(value) {
                diffs.push(SettingDiff {
                    key: key.clone(),
                    baseline: base.get(key).cloned().unwrap_or(Value::Null),
                    active: value.clone(),
                });
            }
        }
        diffs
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
        let sharing = politeness["sharing"].as_str().unwrap_or("run");
        let delay = politeness["delay_ms"].as_u64().unwrap_or(0);
        let concurrency = politeness["concurrency"].as_u64().unwrap_or(8);
        let learning = resolved["frontier.learning"].as_bool().unwrap_or(false);
        let provenance = resolved["provenance.log"].as_bool().unwrap_or(false);
        let records = resolved["dataset.records"].as_bool().unwrap_or(false);
        let block_class = resolved["fetch.block_classification"]
            .as_bool()
            .unwrap_or(false);
        let filter_lists = &resolved["filter_lists"];

        json!({
            "network": { "resolve": { host: [site_ip] } },
            "egress": { "private_ranges": [host] },
            "fetch": {
                "tier": "http",
                "block_classification": block_class,
            },
            "run_state": { "durability": durability },
            "site_preferences": { "respect_robots_txt": robots },
            "politeness": {
                "sharing": sharing,
                "domain": { "delay": delay, "concurrency": concurrency },
            },
            "crawl": { "handler": { "concurrency": concurrency } },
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
    map.insert(
        "politeness".to_owned(),
        json!({ "mode": "off", "sharing": "run", "delay_ms": 0, "concurrency": 8 }),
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

/// Runs the real `goodfetch-foxhound` engine over stdin/stdout JSON-RPC for
/// the `+attached_ipc` sidecar subprocess (`__ablation-sidecar`).
///
/// # Errors
///
/// Returns [`MicroError`] if engine initialization or attached execution fails.
pub fn run_foxhound_sidecar(home_dir: &Path) -> Result<(), MicroError> {
    let engine = build_foxhound_engine("ablation/foxhound-sidecar")?;
    let runtime = build_runtime("ablation/foxhound-sidecar", 2, 2)?;
    let deps = foxhound_dependencies(home_dir, None, CountedWork::default());
    runtime
        .block_on(engine.run_attached(Network::Os, deps))
        .map_err(|err| MicroError::WorkerFailed {
            brick: "ablation/foxhound-sidecar".to_owned(),
            detail: format!("Foxhound attached sidecar failed: {err}"),
        })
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
pub fn run_foxhound_worker(
    row: FoxhoundRow,
    pg_addr: SocketAddr,
    pages: u64,
    sidecar_bin: &Path,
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
    let work = CountedWork::default();
    let vfs = CountingVfs::register();

    let pid = std::process::id();
    let rss_before = private_resident_bytes_of(pid)
        .or_else(|_| peak_resident_bytes())
        .unwrap_or(0);
    let (user_before, sys_before) = self_cpu_time_ns();
    let wall_start = Instant::now();

    let verified_pages = if row.uses_attached_ipc() {
        run_crawl_over_sidecar(sidecar_bin, home.path(), &start_url, &settings, &label)?
    } else {
        run_crawl_linked(home.path(), &vfs, &work, &start_url, &settings, &label)?
    };

    let wall_elapsed = wall_start.elapsed();
    let (user_after, sys_after) = self_cpu_time_ns();
    let rss_after = private_resident_bytes_of(pid)
        .or_else(|_| peak_resident_bytes())
        .unwrap_or(rss_before);
    let peak_rss = peak_resident_bytes()
        .unwrap_or(rss_after)
        .max(rss_after)
        .max(rss_before);

    let wall_s = wall_elapsed.as_secs_f64();
    let cpu_user_s = user_after.saturating_sub(user_before) as f64 / 1_000_000_000.0;
    let cpu_sys_s = sys_after.saturating_sub(sys_before) as f64 / 1_000_000_000.0;
    let ram_gb_s = accumulate_ram_gb_seconds(rss_after.max(rss_before), wall_s);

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
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics {
            syncs: vfs.syncs(),
            opens: vfs.opens(),
        },
    })
}

fn build_foxhound_engine(label: &str) -> Result<Engine, MicroError> {
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition();
    Engine::new(identity, &composition).map_err(|err| MicroError::WorkerFailed {
        brick: label.to_owned(),
        detail: format!("Foxhound Engine::new failed: {err}"),
    })
}

fn foxhound_dependencies(
    home_dir: &Path,
    vfs_name: Option<String>,
    work: CountedWork,
) -> Dependencies {
    Dependencies {
        environment: BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(home_dir.to_owned()),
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
    work: &CountedWork,
    start_url: &str,
    settings: &Value,
    label: &str,
) -> Result<u64, MicroError> {
    let engine = build_foxhound_engine(label)?;
    let runtime = build_runtime(label, 2, 2)?;
    let deps = foxhound_dependencies(home_dir, Some(vfs.name().to_owned()), work.clone());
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

fn run_crawl_over_sidecar(
    sidecar_bin: &Path,
    home_dir: &Path,
    start_url: &str,
    settings: &Value,
    label: &str,
) -> Result<u64, MicroError> {
    let mut child = Command::new(sidecar_bin)
        .args([
            "__ablation-sidecar",
            "--product",
            "foxhound",
            "--home",
            &home_dir.display().to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| MicroError::Io {
            context: format!("spawning Foxhound sidecar `{}`", sidecar_bin.display()),
            source,
        })?;

    let stdin = child.stdin.take().ok_or_else(|| MicroError::WorkerFailed {
        brick: label.to_owned(),
        detail: "Foxhound sidecar stdin unavailable".to_owned(),
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: "Foxhound sidecar stdout unavailable".to_owned(),
        })?;

    let runtime = build_runtime(label, 2, 2)?;
    let result = runtime.block_on(async {
        let tokio_stdout =
            tokio::process::ChildStdout::from_std(stdout).map_err(|source| MicroError::Io {
                context: "wrapping sidecar stdout".to_owned(),
                source,
            })?;
        let tokio_stdin =
            tokio::process::ChildStdin::from_std(stdin).map_err(|source| MicroError::Io {
                context: "wrapping sidecar stdin".to_owned(),
                source,
            })?;
        drive_foxhound_jsonrpc(tokio_stdout, tokio_stdin, start_url, settings, label).await
    });

    let _ = child.kill();
    let _ = child.wait();
    result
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

async fn rpc_call<R, W>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    writer: &mut W,
    id: u64,
    method: &str,
    params: &Value,
    label: &str,
) -> Result<Value, MicroError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    writer
        .write_all(format!("{req}\n").as_bytes())
        .await
        .map_err(|source| MicroError::Io {
            context: format!("{label}: writing {method}"),
            source,
        })?;
    writer.flush().await.map_err(|source| MicroError::Io {
        context: format!("{label}: flushing {method}"),
        source,
    })?;

    loop {
        let next = tokio::time::timeout(Duration::from_secs(60), lines.next_line())
            .await
            .map_err(|_| MicroError::WorkerFailed {
                brick: label.to_owned(),
                detail: format!("timed out waiting for `{method}` reply"),
            })?
            .map_err(|source| MicroError::Io {
                context: format!("{label}: reading `{method}` reply"),
                source,
            })?
            .ok_or_else(|| MicroError::WorkerFailed {
                brick: label.to_owned(),
                detail: format!("engine closed before `{method}` reply"),
            })?;
        let parsed: Value = serde_json::from_str(&next).map_err(|source| MicroError::Json {
            context: format!("{label}: parsing `{method}` JSON-RPC line"),
            source,
        })?;
        let matches_id = parsed
            .get("id")
            .is_some_and(|v| v.as_u64() == Some(id) || v.as_str() == Some(&id.to_string()));
        if matches_id {
            return Ok(parsed);
        }
    }
}

fn check_rpc_ok(reply: &Value, method: &str, label: &str) -> Result<(), MicroError> {
    if let Some(err) = reply.get("error") {
        return Err(MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("JSON-RPC `{method}` returned error: {err}"),
        });
    }
    Ok(())
}
