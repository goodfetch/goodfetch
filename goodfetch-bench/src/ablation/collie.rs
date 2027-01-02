//! Collie Layer 2 all-controls-off Row 0 baseline (resolving `A6`), 6
//! single-control ablation toggles (`+filter_lists`, `+consent`,
//! `+live_hiding`, `+page_check`, `+egress_proxy`, `+guard` via `action.force`),
//! and full `Default` measured on both `/plain` and `/ads` (spec #4143, #4171, #2440).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Instant;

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
use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::settings::BROWSERS_PATH_VARIABLE;
use goodfetch_test_support::{CountingVfs, ROUTES, peak_resident_bytes, private_resident_bytes_of};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::task::JoinSet;

use crate::ablation::{
    AblationRowKind, AblationRowStatus, AblationWorkerOutput, SettingDiff, check_rpc_ok,
    diff_settings, rpc_call,
};
use crate::bricks::build_runtime;
use crate::platform::{accumulate_ram_gb_seconds, self_cpu_time_ns};
use crate::proving_ground::ProvingGroundHandle;
use crate::schema::{CountingVfsMetrics, MicroError};
use crate::telemetry::snapshot_counted_work;

/// Host serving `/plain` and `/ads` on the local Proving ground.
pub const PAGE_LOAD_HOST: &str = "page-load.test";

/// Ad subresource hosts referenced by `page-load.test/ads` (matching
/// `proving-ground/src/page_load.rs::AD_HOSTS`).
pub const AD_HOSTS: [&str; 6] = [
    "ib.adnxs.com",
    "ads.pubmatic.com",
    "fastlane.rubiconproject.com",
    "u.openx.net",
    "js-sec.casalemedia.com",
    "z.moatads.com",
];

/// Page variant measured in Collie Layer 2 ablation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ColliePage {
    /// Clean page with 150 first-party subresources (pure control tax).
    Plain,
    /// Ad-heavy page with 120 first-party + 30 EasyList-blocked ad subresources (net savings).
    Ads,
}

impl ColliePage {
    /// Both page variants in canonical order (`/plain`, `/ads`).
    #[must_use]
    pub const fn all() -> [Self; 2] {
        [Self::Plain, Self::Ads]
    }

    /// URL path on `page-load.test`.
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::Plain => "/plain",
            Self::Ads => "/ads",
        }
    }

    /// Parses a page label (`plain`, `/plain`, `ads`, `/ads`).
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::InvalidArgument`] on unknown page labels.
    pub fn parse(raw: &str) -> Result<Self, MicroError> {
        match raw.trim().trim_start_matches('/') {
            "plain" => Ok(Self::Plain),
            "ads" => Ok(Self::Ads),
            other => Err(MicroError::InvalidArgument(format!(
                "unknown Collie ablation page `{other}` (expected `/plain` or `/ads`)"
            ))),
        }
    }
}

/// Canonical Collie ablation rows: all-controls-off Row 0, 6 single-control
/// toggles, and full `Default`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CollieRow {
    /// Row 0 baseline: all 6 controls off including `action.force = true` (Guard off, `#2440`).
    Row0,
    /// Single-control toggle: enable embedded Filter lists (`ads`, `trackers`, `annoyances`).
    FilterLists,
    /// Single-control toggle: enable Consent handling (`consent.handling = "answer"`).
    Consent,
    /// Single-control toggle: enable Live view cosmetic hiding (`live_view.hiding = "auto"`).
    LiveHiding,
    /// Single-control toggle: enable built-in Page check (`session.page_check = null`).
    PageCheck,
    /// Single-control toggle: enable raw CDP egress proxy (`security.raw_cdp_egress_proxy = true`).
    EgressProxy,
    /// Single-control toggle: enable Guard (`action.force = false`, `#2440`).
    Guard,
    /// Full Collie default configuration.
    Default,
}

impl CollieRow {
    /// All 8 Collie ablation rows in canonical order (`row0`, 6 toggles, `default`).
    #[must_use]
    pub const fn all() -> [Self; 8] {
        [
            Self::Row0,
            Self::FilterLists,
            Self::Consent,
            Self::LiveHiding,
            Self::PageCheck,
            Self::EgressProxy,
            Self::Guard,
            Self::Default,
        ]
    }

    /// All 6 single-control toggles.
    #[must_use]
    pub const fn single_toggles() -> [Self; 6] {
        [
            Self::FilterLists,
            Self::Consent,
            Self::LiveHiding,
            Self::PageCheck,
            Self::EgressProxy,
            Self::Guard,
        ]
    }

    /// Stable CLI/report identifier (`row0`, `+filter_lists`, `+guard`, `default`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Row0 => "row0",
            Self::FilterLists => "+filter_lists",
            Self::Consent => "+consent",
            Self::LiveHiding => "+live_hiding",
            Self::PageCheck => "+page_check",
            Self::EgressProxy => "+egress_proxy",
            Self::Guard => "+guard",
            Self::Default => "default",
        }
    }

    /// Parses a CLI `--feature <name>` selector for Collie ablation.
    ///
    /// # Errors
    ///
    /// Returns [`MicroError::UnknownTarget`] if `raw` does not match any Collie row.
    pub fn parse(raw: &str) -> Result<Self, MicroError> {
        let normalized = raw.trim().strip_prefix('+').unwrap_or(raw.trim());
        match normalized {
            "row0" | "core" => Ok(Self::Row0),
            "filter_lists" => Ok(Self::FilterLists),
            "consent" => Ok(Self::Consent),
            "live_hiding" => Ok(Self::LiveHiding),
            "page_check" => Ok(Self::PageCheck),
            "egress_proxy" => Ok(Self::EgressProxy),
            "guard" => Ok(Self::Guard),
            "default" => Ok(Self::Default),
            _ => Err(MicroError::UnknownTarget {
                target: format!("collie/{raw}"),
            }),
        }
    }

    /// Classifies this row as Row 0 core, single-control toggle, or default composite.
    #[must_use]
    pub const fn kind(self) -> AblationRowKind {
        match self {
            Self::Row0 => AblationRowKind::Core,
            Self::Default => AblationRowKind::DefaultComposite,
            _ => AblationRowKind::SingleFeatureToggle,
        }
    }

    /// Static readiness status on the `/plain` & `/ads` page-load workload.
    ///
    /// `CollieRow::Guard` flips `action.force` (`true -> false`), which is only
    /// read by locator actions (`goodfetch-page`), not `page.goto` / `page.formats`.
    /// Rather than timing a no-op toggle on `/plain` and `/ads`, `+guard` is
    /// explicitly marked `MeasuredSeparately` via `#2440`'s `collie` scenario.
    #[must_use]
    pub fn status(self) -> AblationRowStatus {
        match self {
            Self::Guard => AblationRowStatus::MeasuredSeparately {
                scenario: "compare --scenario collie".to_owned(),
                reason: "action.force is exercised on locator actions, not /plain or /ads page loads; Guard price is measured per action in #2440's `collie` scenario".to_owned(),
            },
            _ => AblationRowStatus::Active,
        }
    }

    /// Human-readable description of this Collie ablation row.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Row0 => {
                "All-controls-off Row 0 baseline (filter_lists, consent, live_view.hiding, page_check, egress_proxy off; action.force = true)"
            }
            Self::FilterLists => "Enable embedded Filter lists (ads, trackers, annoyances)",
            Self::Consent => "Enable Consent prompt handling (consent.handling = answer)",
            Self::LiveHiding => "Enable Live view cosmetic hiding (live_view.hiding = auto)",
            Self::PageCheck => "Enable built-in Page check (session.page_check = null)",
            Self::EgressProxy => {
                "Enable raw CDP egress proxy (security.raw_cdp_egress_proxy = true)"
            }
            Self::Guard => {
                "Enable Collie Guard (action.force = false; measured per action via #2440 `compare --scenario collie`)"
            }
            Self::Default => "Full Collie default configuration across all active controls",
        }
    }

    /// Canonical resolved settings map verified by `--dry-run`.
    ///
    /// Row 0 disables all 6 controls (including `action.force = true` for Guard off).
    /// Every single-control toggle differs from Row 0 in **strictly one** key.
    #[must_use]
    pub fn resolved_settings(self) -> BTreeMap<String, Value> {
        let mut map = row0_settings_map();
        match self {
            Self::Row0 => {}
            Self::FilterLists => {
                map.insert(
                    "filter_lists".to_owned(),
                    json!({ "ads": true, "trackers": true, "annoyances": true }),
                );
            }
            Self::Consent => {
                map.insert("consent.handling".to_owned(), json!("answer"));
            }
            Self::LiveHiding => {
                map.insert("live_view.hiding".to_owned(), json!("auto"));
            }
            Self::PageCheck => {
                map.insert("session.page_check".to_owned(), Value::Null);
            }
            Self::EgressProxy => {
                map.insert("security.raw_cdp_egress_proxy".to_owned(), json!(true));
            }
            Self::Guard => {
                map.insert("action.force".to_owned(), json!(false));
            }
            Self::Default => {
                map.insert(
                    "filter_lists".to_owned(),
                    json!({ "ads": true, "trackers": true, "annoyances": true }),
                );
                map.insert("consent.handling".to_owned(), json!("answer"));
                map.insert("live_view.hiding".to_owned(), json!("auto"));
                map.insert("session.page_check".to_owned(), Value::Null);
                map.insert("security.raw_cdp_egress_proxy".to_owned(), json!(true));
                map.insert("action.force".to_owned(), json!(false));
            }
        }
        map
    }

    /// Computes exact key-level differences between `self` and [`Self::Row0`].
    #[must_use]
    pub fn diff_from_row0(self) -> Vec<SettingDiff> {
        diff_settings(&Self::Row0.resolved_settings(), &self.resolved_settings())
    }

    /// Emits the real Collie `run.start` `settings` JSON passed to the engine
    /// when loading `page-load.test` (and its 6 ad hosts) resolved to `site_ip`.
    #[must_use]
    pub fn run_settings_json(self, site_ip: &str) -> Value {
        self.run_settings_for_hosts(
            std::iter::once((PAGE_LOAD_HOST, site_ip))
                .chain(AD_HOSTS.iter().map(|&host| (host, site_ip))),
        )
    }

    /// Emits the real Collie `run.start` `settings` JSON for a set of
    /// `(host, site_ip)` proving-ground overrides under hermetic offline egress
    /// and read-only browser cache settings.
    #[must_use]
    pub fn run_settings_for_hosts<'a, I>(self, host_ips: I) -> Value
    where
        I: IntoIterator<Item = (&'a str, &'a str)>,
    {
        let resolved = self.resolved_settings();
        let mut resolve = serde_json::Map::new();
        let mut private_ranges = Vec::new();
        for (host, site_ip) in host_ips {
            if resolve.insert(host.to_owned(), json!([site_ip])).is_none() {
                private_ranges.push(host);
            }
        }

        let mut settings = json!({
            "network": { "resolve": resolve },
            "egress": { "private_ranges": private_ranges, "offline": true },
            "browser_cache": { "read_only": true },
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
}

fn row0_settings_map() -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    map.insert(
        "filter_lists".to_owned(),
        json!({ "ads": false, "trackers": false, "annoyances": false }),
    );
    map.insert("consent.handling".to_owned(), json!("off"));
    map.insert("live_view.hiding".to_owned(), json!("off"));
    map.insert("session.page_check".to_owned(), json!({ "off": true }));
    map.insert("security.raw_cdp_egress_proxy".to_owned(), json!(false));
    map.insert("action.force".to_owned(), json!(true));
    map
}

/// Locates Collie's pinned Chrome for Testing installation from explicit paths
/// resolved in `main` (zero `std::env::var_os` in library code).
///
/// Checks `browsers_path` (`GOODFETCH_BROWSERS_PATH`), then
/// `CacheLocation::new(home, None).root()` (`<home>/browsers`) for both
/// `goodfetch_home` (`GOODFETCH_HOME`) and `default_goodfetch_home` (the OS
/// user data directory, e.g. `$XDG_DATA_HOME/goodfetch`,
/// `~/Library/Application Support/goodfetch`, or `%APPDATA%\goodfetch`).
///
/// # Errors
///
/// Returns a human-readable explanation if pinned Chrome for Testing is not installed.
#[expect(
    clippy::disallowed_methods,
    reason = "probes the pinned Chrome for Testing installation directory synchronously"
)]
pub fn locate_pinned_chrome_cache(
    browsers_path: Option<&Path>,
    goodfetch_home: Option<&Path>,
    default_goodfetch_home: Option<&Path>,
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

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(explicit) = browsers_path {
        candidates.push(explicit.to_path_buf());
    }
    if let Some(home) = goodfetch_home {
        candidates.push(CacheLocation::new(home, None).root().to_path_buf());
    }
    if let Some(default_home) = default_goodfetch_home {
        let mapped = CacheLocation::new(default_home, None).root().to_path_buf();
        candidates.push(mapped);
        candidates.push(default_home.to_path_buf());
    }

    for root in &candidates {
        for cft_dir in [
            root.join("browser").join("chrome-for-testing"),
            root.join("chrome-for-testing"),
        ] {
            if let Ok(entries) = std::fs::read_dir(&cft_dir) {
                for entry in entries.flatten() {
                    let exe = entry.path().join("files").join(rel_exe);
                    if exe.is_file() {
                        return Ok(root.clone());
                    }
                }
            }
        }
    }

    Err(format!(
        "pinned Chrome for Testing not found in {candidates:?}; run `collie browser install`"
    ))
}

/// Executes one real Collie ablation page load (`page-load.test/plain` or
/// `/ads`) against the local Proving ground at `pg_addr` using
/// `goodfetch_collie::composition()` and pinned Chrome for Testing.
///
/// # Errors
///
/// Returns [`MicroError`] if the Collie run, navigation, or Proving ground query fails.
#[inline(never)]
pub fn run_collie_worker(
    row: CollieRow,
    page: ColliePage,
    pg_addr: SocketAddr,
    browsers_root: &Path,
) -> Result<AblationWorkerOutput, MicroError> {
    let site_ip = pg_addr.ip().to_string();
    run_collie_worker_with_site_ip(row, page, pg_addr, &site_ip, browsers_root)
}

/// Runs one Collie ablation page load against `pg_addr`, resolving fixture hostnames
/// to `site_ip` (which may come from the shared Proving ground DNS fixture, `#4691`).
///
/// # Errors
///
/// Returns [`MicroError`] if creating the temporary home directory or running the
/// Collie page load fails.
#[expect(
    clippy::cast_precision_loss,
    reason = "wall and CPU durations in ablation worker telemetry fit cleanly in f64"
)]
#[inline(never)]
#[expect(
    clippy::disallowed_methods,
    reason = "creates an isolated temporary home directory for one Collie ablation page load"
)]
pub fn run_collie_worker_with_site_ip(
    row: CollieRow,
    page: ColliePage,
    pg_addr: SocketAddr,
    site_ip: &str,
    browsers_root: &Path,
) -> Result<AblationWorkerOutput, MicroError> {
    let label = format!("ablation/collie/{}{}", row.name(), page.path());
    let home = TempDir::new().map_err(|source| MicroError::Io {
        context: format!("creating temp home for {label}"),
        source,
    })?;
    let pg = ProvingGroundHandle::connect(pg_addr);
    let bytes_before = read_page_load_bytes(&pg).unwrap_or(0);

    let target_url = format!("http://{PAGE_LOAD_HOST}:{}{}", pg_addr.port(), page.path());
    let settings = row.run_settings_json(site_ip);
    let metrics = Metrics::default();
    let work = metrics.counted_work().clone();
    let vfs = CountingVfs::register();

    let pid = std::process::id();
    let rss_before = private_resident_bytes_of(pid)
        .or_else(|_| peak_resident_bytes())
        .unwrap_or(0);
    let (user_before, sys_before) = self_cpu_time_ns();
    let wall_start = Instant::now();

    run_collie_page_load(
        home.path(),
        browsers_root,
        &vfs,
        metrics,
        &target_url,
        &settings,
        &label,
    )?;

    let wall_elapsed = wall_start.elapsed();
    let (user_after, sys_after) = self_cpu_time_ns();
    let rss_after = private_resident_bytes_of(pid)
        .or_else(|_| peak_resident_bytes())
        .unwrap_or(rss_before);
    let peak_rss = peak_resident_bytes()
        .unwrap_or(rss_after)
        .max(rss_after)
        .max(rss_before);
    let bytes_after = read_page_load_bytes(&pg).unwrap_or(bytes_before);

    let wall_s = wall_elapsed.as_secs_f64();
    let cpu_user_s = user_after.saturating_sub(user_before) as f64 / 1_000_000_000.0;
    let cpu_sys_s = sys_after.saturating_sub(sys_before) as f64 / 1_000_000_000.0;
    let ram_gb_s = accumulate_ram_gb_seconds(rss_after.max(rss_before), wall_s);

    Ok(AblationWorkerOutput {
        row_name: format!("{}:{}", row.name(), page.path()),
        pages_requested: 1,
        verified_results: 1,
        wall_ms: wall_s * 1_000.0,
        cpu_user_s,
        cpu_sys_s,
        ram_gb_s,
        memory_peak_bytes: peak_rss,
        bytes_transferred: bytes_after.saturating_sub(bytes_before),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics {
            syncs: vfs.syncs(),
            opens: vfs.opens(),
        },
    })
}

fn read_page_load_bytes(pg: &ProvingGroundHandle) -> Result<u64, MicroError> {
    let obs: Value = pg.get_json(ROUTES.observations)?;
    let Some(hosts) = obs.get("hosts").and_then(Value::as_object) else {
        return Ok(0);
    };
    let mut total = 0u64;
    for host in std::iter::once(PAGE_LOAD_HOST).chain(AD_HOSTS) {
        if let Some(entry) = hosts.get(host) {
            let sent = entry.get("sent").and_then(Value::as_u64).unwrap_or(0);
            let received = entry.get("received").and_then(Value::as_u64).unwrap_or(0);
            total = total.saturating_add(sent).saturating_add(received);
        }
    }
    Ok(total)
}

pub(crate) struct ColliePageDelivery {
    pub(crate) url: String,
    pub(crate) status: u16,
    pub(crate) text: String,
    pub(crate) marker: Option<String>,
    pub(crate) viewport: Option<crate::types::ViewportSize>,
}

#[derive(Clone, Copy)]
pub(crate) enum ColliePageRead {
    Formats,
    BrowserDom,
}

impl ColliePageRead {
    fn request(self, page_id: &str) -> (&'static str, Value) {
        match self {
            Self::Formats => (
                "page.formats",
                json!({
                    "page_id": page_id, "formats": { "text": true },
                }),
            ),
            Self::BrowserDom => (
                "page.evaluate",
                json!({
                    "page_id": page_id,
                    "function": r"() => ({
                        url: document.URL,
                        text: document.querySelector('main')?.innerText,
                        marker: document.querySelector('main #load-proof')?.textContent,
                        viewport: { width: window.innerWidth, height: window.innerHeight }
                    })",
                }),
            ),
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "uses deterministic seeded Entropy for repeatable Collie ablation benchmark runs (ADR 0059)"
)]
pub(crate) fn run_collie_page_load(
    home_dir: &Path,
    browsers_root: &Path,
    vfs: &CountingVfs,
    metrics: Metrics,
    target_url: &str,
    settings: &Value,
    label: &str,
) -> Result<ColliePageDelivery, MicroError> {
    let work = metrics.counted_work().clone();
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_collie::composition();
    let engine = Engine::new(identity, &composition)
        .map(|engine| engine.with_metrics(metrics))
        .map_err(|err| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("Collie Engine::new failed: {err}"),
        })?;

    let mut env = BTreeMap::new();
    env.insert(
        OsString::from(BROWSERS_PATH_VARIABLE),
        browsers_root.as_os_str().to_os_string(),
    );
    let deps = Dependencies {
        environment: env,
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(home_dir.to_owned()).with_browsers_path(Some(browsers_root.to_path_buf())),
        clock: Clock::system(),
        entropy: Entropy::seeded(4171),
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

    run_in_memory_engine(
        engine,
        deps,
        label,
        "dialing linked Collie engine failed",
        |reader, writer| {
            drive_collie_jsonrpc(
                reader,
                writer,
                target_url,
                settings,
                label,
                ColliePageRead::Formats,
                async |delivery| delivery,
            )
        },
    )
}

pub(crate) fn run_in_memory_engine<T, F, Fut>(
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
    let runtime = build_runtime(label, 2, 2)?;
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
                detail: format!("{dial_context}: {err}"),
            })?
            .split();

        let res = drive(reader, writer).await;
        drop(dialer);
        let _ = server_set.join_next().await;
        res
    })
}

pub(crate) async fn drive_collie_jsonrpc<R, W, T>(
    reader: R,
    mut writer: W,
    target_url: &str,
    settings: &Value,
    label: &str,
    read: ColliePageRead,
    consume: impl AsyncFnOnce(ColliePageDelivery) -> T,
) -> Result<T, MicroError>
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
            "needs": "collie",
            "product_version": "0.0.0",
        }),
        label,
    )
    .await?;
    check_rpc_ok(&hello, "hello", label)?;

    let started = rpc_call(
        &mut lines,
        &mut writer,
        2,
        "run.start",
        &json!({
            "run_id": "collie-ablation",
            "settings": settings,
        }),
        label,
    )
    .await?;
    check_rpc_ok(&started, "run.start", label)?;

    let opened = rpc_call(
        &mut lines,
        &mut writer,
        3,
        "run.new_page",
        &json!({
            "run_id": "collie-ablation",
            "settings": {},
        }),
        label,
    )
    .await?;
    check_rpc_ok(&opened, "run.new_page", label)?;
    let page_id = opened["result"]["page_id"]
        .as_str()
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("run.new_page returned no page_id: {opened}"),
        })?
        .to_owned();

    let navigated = rpc_call(
        &mut lines,
        &mut writer,
        4,
        "page.goto",
        &json!({
            "page_id": page_id,
            "url": target_url,
            "wait_until": "load",
        }),
        label,
    )
    .await?;
    check_rpc_ok(&navigated, "page.goto", label)?;

    let (method, params) = read.request(&page_id);
    let response = rpc_call(&mut lines, &mut writer, 5, method, &params, label).await?;
    check_rpc_ok(&response, method, label)?;
    let document = match read {
        ColliePageRead::Formats => &response["result"],
        ColliePageRead::BrowserDom => &response["result"]["value"],
    };
    // The consumer may still need the live browser to identify its process.
    let delivery = consume(collie_delivery(&navigated, document, label)?).await;

    let finished = rpc_call(
        &mut lines,
        &mut writer,
        6,
        "run.finish",
        &json!({ "run_id": "collie-ablation" }),
        label,
    )
    .await?;
    check_rpc_ok(&finished, "run.finish", label)?;

    let _ = writer.shutdown().await;
    Ok(delivery)
}

fn collie_delivery(
    navigated: &Value,
    document: &Value,
    label: &str,
) -> Result<ColliePageDelivery, MicroError> {
    let (url, status) = collie_navigation(navigated, label)?;
    if let Some(document_url) = document["url"].as_str()
        && document_url != url
    {
        return Err(MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: format!("Collie read {document_url} after navigating to {url}"),
        });
    }
    let text = document["text"]
        .as_str()
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: "Collie did not return page text for the page load".to_owned(),
        })?;
    Ok(ColliePageDelivery {
        url,
        status,
        text: text.to_owned(),
        marker: document["marker"].as_str().map(str::to_owned),
        viewport: serde_json::from_value(document["viewport"].clone()).ok(),
    })
}

pub(crate) fn collie_navigation(
    navigated: &Value,
    label: &str,
) -> Result<(String, u16), MicroError> {
    let response = &navigated["result"]["response"];
    let missing = |field: &str| MicroError::WorkerFailed {
        brick: label.to_owned(),
        detail: format!("Collie did not return {field} for the page load"),
    };
    Ok((
        response["url"]
            .as_str()
            .filter(|url| !url.is_empty())
            .ok_or_else(|| missing("the final URL"))?
            .to_owned(),
        response["status"]
            .as_u64()
            .and_then(|code| u16::try_from(code).ok())
            .filter(|code| (100..=599).contains(code))
            .ok_or_else(|| missing("the navigation status"))?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use goodfetch_protocol::page::FormatsParams;

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test creates a temporary directory layout for pinned Chrome cache discovery"
    )]
    fn locate_pinned_chrome_cache_resolves_default_home_browsers_subdir() {
        let Some(build_platform) = Platform::current().build_platform() else {
            return;
        };
        let Some(rel_exe) = build_platform.chrome_for_testing_executable() else {
            return;
        };
        let tmp = TempDir::new().expect("tempdir");
        let default_home = tmp.path().join("goodfetch");
        let expected_root = CacheLocation::new(&default_home, None).root().to_path_buf();
        let exe_path = expected_root
            .join("chrome-for-testing")
            .join("131.0.6778.204")
            .join("files")
            .join(rel_exe);
        std::fs::create_dir_all(exe_path.parent().expect("exe parent")).expect("mkdirs");
        std::fs::write(&exe_path, b"stub").expect("write stub exe");

        let found = locate_pinned_chrome_cache(None, None, Some(&default_home))
            .expect("must locate Chrome inside <default_home>/browsers");
        assert_eq!(found, expected_root);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test creates a temporary directory layout for ADR 0098 pinned Chrome cache discovery"
    )]
    fn locate_pinned_chrome_cache_resolves_adr_0098_browser_subdir() {
        let Some(build_platform) = Platform::current().build_platform() else {
            return;
        };
        let Some(rel_exe) = build_platform.chrome_for_testing_executable() else {
            return;
        };
        let tmp = TempDir::new().expect("tempdir");
        let cache_root = tmp.path().join("browsers");
        let exe_path = cache_root
            .join("browser")
            .join("chrome-for-testing")
            .join("156.0.8078.4")
            .join("files")
            .join(rel_exe);
        std::fs::create_dir_all(exe_path.parent().expect("exe parent")).expect("mkdirs");
        std::fs::write(&exe_path, b"stub").expect("write stub exe");

        let found = locate_pinned_chrome_cache(Some(&cache_root), None, None)
            .expect("must locate Chrome inside <root>/browser/chrome-for-testing");
        assert_eq!(found, cache_root);
    }

    #[test]
    fn collie_finishes_only_after_browser_evidence_is_collected() {
        let results = [
            json!({"protocol_version": PROTOCOL_VERSION.to_string(), "product": "collie", "product_version": "0.0.0", "engine_instance": "observer"}),
            json!({"run_id":"collie-ablation","started_as":"new","lifecycle":"running","needs":"collie"}),
            json!({"page_id":"page-1"}),
            json!({"response":{"url":"http://page-load.test:8080/plain","status":200}}),
            json!({"value":{"url":"http://page-load.test:8080/plain","text":"loaded"}}),
            json!({"run_id":"collie-ablation","lifecycle":"finished"}),
        ];
        let mut replies = Vec::new();
        for (index, result) in results.into_iter().enumerate() {
            let reply = json!({"jsonrpc":"2.0", "id":index + 1, "result":result});
            serde_json::to_writer(&mut replies, &reply).expect("encode reply");
            replies.push(b'\n');
        }
        let (writer, requests) = tokio::io::duplex(16 * 1024);
        let mut requests = BufReader::new(requests).lines();
        let (release, wait) = tokio::sync::oneshot::channel();
        let settings = CollieRow::Row0.run_settings_json("127.0.0.1");
        let drive = drive_collie_jsonrpc(
            replies.as_slice(),
            writer,
            "http://page-load.test:8080/plain",
            &settings,
            "test/observation",
            ColliePageRead::BrowserDom,
            |delivery| async move {
                wait.await.unwrap();
                delivery
            },
        );
        goodfetch_test_support::runtime().block_on(async {
            tokio::pin!(drive);

            assert!(futures_util::poll!(&mut drive).is_pending());
            for expected in [
                "hello",
                "run.start",
                "run.new_page",
                "page.goto",
                "page.evaluate",
            ] {
                let request: Value =
                    serde_json::from_str(&requests.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(request["method"], expected);
            }
            assert!(futures_util::FutureExt::now_or_never(requests.next_line()).is_none());
            release.send(()).unwrap();
            assert_eq!(drive.await.unwrap().text, "loaded");
            let finish: Value =
                serde_json::from_str(&requests.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(finish["method"], "run.finish");
            assert_eq!(requests.next_line().await.unwrap(), None);
        });
    }

    #[test]
    fn drive_collie_jsonrpc_uses_valid_page_formats_contract() {
        let runtime = build_runtime("collie-rpc-test", 2, 1).expect("runtime");
        runtime.block_on(async {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (srv_r, mut srv_w) = tokio::io::split(server_io);
            let mut srv_set = JoinSet::new();
            srv_set.spawn(async move {
                let mut lines = BufReader::new(srv_r).lines();
                let mut methods = Vec::new();
                while let Ok(Some(line)) = lines.next_line().await {
                    let msg: Value = serde_json::from_str(&line).expect("valid JSON-RPC request");
                    let id = msg["id"].clone();
                    let method = msg["method"].as_str().expect("method").to_owned();
                    if method == "page.formats" {
                        let parsed: FormatsParams = serde_json::from_value(msg["params"].clone())
                            .expect("page.formats params must match goodfetch-protocol::page::FormatsParams");
                        assert_eq!(parsed.page_id.0, "page-1");
                        assert!(parsed.formats.text.is_some());
                    }
                    let result = match method.as_str() {
                        "run.new_page" => json!({ "page_id": "page-1" }),
                        "page.goto" => json!({
                            "response": { "url": "http://page-load.test:8080/other", "status": 404 }
                        }),
                        "page.formats" => json!({ "text": "hello" }),
                        "run.finish" => json!({ "lifecycle": "finished" }),
                        _ => json!({}),
                    };
                    methods.push(method);
                    let reply = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                    srv_w
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .expect("write reply");
                    srv_w.flush().await.expect("flush reply");
                }
                methods
            });

            let (cli_r, cli_w) = tokio::io::split(client_io);
            let delivery = drive_collie_jsonrpc(
                cli_r,
                cli_w,
                "http://page-load.test:8080/plain",
                &CollieRow::Row0.run_settings_json("127.0.0.1"),
                "test/collie-rpc",
                ColliePageRead::Formats,
                async |delivery| delivery,
            )
            .await
            .expect("drive_collie_jsonrpc succeeds");
            assert_eq!(delivery.status, 404);
            assert_eq!(delivery.url, "http://page-load.test:8080/other");
            assert_eq!(delivery.text, "hello");

            let seen = srv_set
                .join_next()
                .await
                .expect("server joined")
                .expect("server task ok");
            assert_eq!(
                seen,
                vec![
                    "hello",
                    "run.start",
                    "run.new_page",
                    "page.goto",
                    "page.formats",
                    "run.finish",
                ]
            );
        });
    }
}
