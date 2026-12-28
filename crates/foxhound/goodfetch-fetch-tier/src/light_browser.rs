//! The light-browser tier's out-of-process bridge (spec #579; ADRs 0020
//! and 0093): Lightpanda, which runs a page's scripts without layout, is
//! never bundled, so its AGPL licence stays outside the distribution. Its
//! build is a Pinned artifact of Foxhound's (`pins.json`: a single
//! executable per platform, by its release's URL and digest), downloaded on
//! first use into the Browser cache with the digest check and held there
//! while the engine runs it.
//!
//! Each Session on the tier starts one Lightpanda CDP server process,
//! `lightpanda serve`, driven through `goodfetch-cdp` and `goodfetch-page`'s
//! driver and interception (issue 1653). Every request it sends goes through
//! the Session's loopback [`bridge`], which connects only where the Run's
//! HTTP tier may (ADR 0017), binding the Session's local address and
//! applying per-host `tls::SharedTrust` (issue 1657). Its telemetry is off.
//!
//! A crawl request with a non-`GET` method, a body or extra headers
//! ([`unsent`]) goes to the browser under `auto`, and fails with
//! `browser_required` where `fetch.tier` forces the tier (issues 2471,
//! 3660).
//!
//! A platform with no pinned build (Windows, musl) cannot take the tier.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use crate::sync::Mutex;

use goodfetch_engine::CallError;
use goodfetch_engine::browser_cache::{
    BrowserCache, BuildPlatform, CacheLocation, CacheMode, HeldArtifact, PinnedArtifact, Platform,
    VerifyMode,
};
use goodfetch_engine::children::Children;
use goodfetch_engine::executables;
use goodfetch_engine::home::Home;
use goodfetch_engine::pinned_download::Fetching;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::tls::ExceptionUsed;
use goodfetch_protocol::browser_cache::{ArtifactId, ArtifactKind, PinnedBy, READ_ONLY, VERIFY};
use goodfetch_protocol::foxhound::crawl::CrawlRequest;
use goodfetch_protocol::page::{NAVIGATION_FAILED, NavigationFailedDetails, SessionId};
use goodfetch_protocol::run::RunId;
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::transports::{BridgeTlsFailure, BridgeUpstream};

pub(crate) mod bridge;

/// What Provenance and `browser_required` name, in place of a call, as
/// the cause of a crawl request the tier cannot send: its method, which
/// is no `GET` (issue 2471).
const METHOD_CALL: &str = "crawl_request.method";

/// What Provenance and `browser_required` name, in place of a call, as
/// the cause of a crawl request the tier cannot send: its body (issue
/// 2471).
const BODY_CALL: &str = "crawl_request.body";

/// What Provenance and `browser_required` name, in place of a call, as
/// the cause of a crawl request the tier cannot send: its headers (issue
/// 3660).
pub(crate) const HEADERS_CALL: &str = "crawl_request.headers";

/// What of `request` the tier cannot send, by the name Provenance and
/// `browser_required` give it: its method when it is no `GET`, else its
/// body, else its headers; none for a bodiless `GET` without headers, the
/// only request `lightpanda fetch` sends (issues 2471, 3660). An empty
/// body is no body, as the Frontier reads it.
#[must_use]
pub fn unsent(request: &CrawlRequest) -> Option<&'static str> {
    if !request.method.is_get() {
        Some(METHOD_CALL)
    } else if request
        .body
        .as_ref()
        .is_some_and(|body| !body.bytes().is_empty())
    {
        Some(BODY_CALL)
    } else if !request.headers.is_empty() {
        Some(HEADERS_CALL)
    } else {
        None
    }
}

/// The pinned builds, by platform.
const PINS: &str = include_str!("light_browser/pins.json");

/// The Browser cache's name for Lightpanda's builds.
pub const LIGHTPANDA: &str = "lightpanda";

/// Where Lightpanda's release assets download from, by build.
const RELEASES: &str = "https://github.com/lightpanda-io/browser/releases/download";

/// How long the engine waits for `lightpanda serve` to open its loopback
/// CDP port before failing the navigation.
const STARTUP_WAIT: Duration = Duration::from_secs(10);

/// How often the engine polls the loopback CDP port while `lightpanda serve`
/// is starting up.
const STARTUP_POLL: Duration = Duration::from_millis(10);

/// The Browser cache's name for a platform, as `pins.json` spells it.
fn platform_named(name: &str) -> Option<BuildPlatform> {
    Some(match name {
        "linux-x64" => BuildPlatform::LinuxX64,
        "linux-arm64" => BuildPlatform::LinuxArm64,
        "mac-arm64" => BuildPlatform::MacArm64,
        "mac-x64" => BuildPlatform::MacX64,
        _ => return None,
    })
}

/// Every Lightpanda build Foxhound's version pins, one per platform.
///
/// # Panics
///
/// When `pins.json` is not what it should be, which a test catches.
pub fn pins() -> Vec<PinnedArtifact> {
    let pins: Value = serde_json::from_str(PINS).expect("invariant: pins.json is JSON");
    let lightpanda = &pins["lightpanda"];
    let build = lightpanda["build"]
        .as_str()
        .expect("invariant: pins.json names its Lightpanda build");
    lightpanda["platforms"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(platform, pinned)| {
            let text = |key: &str| {
                pinned[key]
                    .as_str()
                    .unwrap_or_else(|| panic!("invariant: pins.json gives {platform} its {key}"))
            };
            let digest = |key: &str| {
                text(key)
                    .parse()
                    .expect("invariant: pins.json's digests read")
            };
            PinnedArtifact {
                id: ArtifactId {
                    kind: ArtifactKind::Browser,
                    name: LIGHTPANDA.to_owned(),
                    build: build.to_owned(),
                },
                platform: Some(
                    platform_named(platform)
                        .unwrap_or_else(|| panic!("invariant: pins.json names no `{platform}`")),
                ),
                url: format!("{RELEASES}/{build}/{}", text("asset")),
                archive_digest: Some(digest("archive_digest")),
                digest: digest("digest"),
                // Lightpanda is no Chromium the relay presents.
                application_settings: std::collections::BTreeMap::new(),
            }
        })
        .collect()
}

/// The Lightpanda build pinned for this platform, if it has one.
pub(crate) fn pinned_here() -> Option<PinnedArtifact> {
    let platform = Platform::current().build_platform()?;
    pins()
        .into_iter()
        .find(|pin| pin.platform == Some(platform))
}

/// A Lightpanda build in the Browser cache, held while it may run.
pub struct Prepared {
    /// Its executable.
    pub executable: PathBuf,
    /// Whether it was downloaded now.
    pub downloaded: bool,
    _held: HeldArtifact,
}

/// The build `pin` from the Browser cache `cache`, downloaded into it
/// first when it holds none, its digest checked either way.
///
/// # Errors
///
/// The Browser cache's Error codes: `browser_not_installed`,
/// `artifact_unavailable_offline`, `artifact_download_failed`.
///
/// # Cancel safety
///
/// Dropping the future leaves no partial build in place.
pub async fn prepare(
    cache: &BrowserCache,
    pin: &PinnedArtifact,
    pinned_by: &PinnedBy,
    fetching: &Fetching,
    now: jiff::Timestamp,
) -> Result<Prepared, CallError> {
    let prepared = cache
        .prepare(pin, pinned_by, fetching, now, &mut |progress| {
            tracing::debug!(received = progress.received_bytes, total = ?progress.total_bytes, "downloading Lightpanda");
        })
        .await
        .map_err(|error| error.to_call_error())?;
    let name = pin.url.rsplit('/').next().unwrap_or(LIGHTPANDA);
    Ok(Prepared {
        executable: prepared.artifact.files().join(name),
        downloaded: prepared.downloaded,
        _held: prepared.artifact,
    })
}

/// The engine's Lightpanda build, prepared once for every Run that takes
/// the tier, and one running `lightpanda serve` process per live Session
/// (issue 1653).
#[derive(Default)]
pub(crate) struct LightBrowser {
    prepared: tokio::sync::OnceCell<Arc<Prepared>>,
    sessions: Arc<Mutex<SessionMap>>,
}

#[derive(Default)]
struct SessionMap {
    /// One `lightpanda serve` process per `(RunId, SessionId)`, initialized
    /// once and reused across every page of that Session until the Session
    /// retires or its Run stops.
    by_session: BTreeMap<(RunId, SessionId), Arc<tokio::sync::OnceCell<Arc<LightSession>>>>,
    /// Runs that already have a cleanup task registered on their `TaskOwner`.
    watched_runs: BTreeSet<RunId>,
}

/// One Session's running `lightpanda serve` CDP server and its loopback
/// egress/TLS [`bridge::Bridge`] (issues 1653 and 1657).
pub(crate) struct LightSession {
    ws_url: String,
    bridge: bridge::Bridge,
    upstream: BridgeUpstream,
    /// Lightpanda 1.0.2 permits one open page target per browser context at a
    /// time; each open page holds this single permit until `close_light`
    /// finishes closing its target.
    page_slot: Arc<Semaphore>,
    /// Held for its `Drop`, which kills the `lightpanda serve` process group.
    _group: Children,
    _child: Mutex<tokio::process::Child>,
}

impl LightSession {
    /// The loopback WebSocket CDP URL `goodfetch-page` connects to.
    pub(crate) fn ws_url(&self) -> &str {
        &self.ws_url
    }

    /// Acquires the single open-page slot for this Session's Lightpanda
    /// context.
    pub(crate) async fn acquire_page(&self) -> OwnedSemaphorePermit {
        Arc::clone(&self.page_slot)
            .acquire_owned()
            .await
            .expect("invariant: LightSession page semaphore is never closed")
    }

    /// The first upstream TLS failure the bridge recorded since the last
    /// check, if any (issue 1657).
    pub(crate) fn tls_failure(&self) -> Option<BridgeTlsFailure> {
        self.bridge.tls_failure()
    }

    /// The invalid-certificate exception recorded for `host` on this
    /// Session's upstream TLS trust, if any (issue 1657).
    pub(crate) fn exception(&self, host: &str) -> Option<ExceptionUsed> {
        self.upstream.exception(host)
    }
}

impl LightBrowser {
    /// The build pinned for this platform, prepared for `run` in the
    /// Browser cache of `home` by the Product version `pinned_by`.
    ///
    /// # Errors
    ///
    /// [`prepare`]'s, and `browser_not_installed` on a platform with no
    /// pinned build.
    ///
    /// # Cancel safety
    ///
    /// As [`prepare`]'s: dropping the future of the call that prepares the
    /// build leaves none prepared, and the next call prepares it.
    ///
    /// # Panics
    ///
    /// When the clock reads a time outside jiff's range, years -9999 to
    /// 9999.
    pub(crate) async fn prepared(
        &self,
        run: &RunIdentity,
        home: &Home,
        pinned_by: &PinnedBy,
    ) -> Result<Arc<Prepared>, CallError> {
        let prepared = self
            .prepared
            .get_or_try_init(|| async {
                let pin = pinned_here().ok_or_else(|| {
                    CallError::new(
                        &NAVIGATION_FAILED,
                        "Lightpanda builds nothing for this platform.",
                        &serde_json::json!({}),
                    )
                })?;
                let settings = run.settings().map(RunSettings::resolved);
                let read_only = settings.is_some_and(|resolved| resolved.get(&READ_ONLY));
                let verify = settings.map_or(VerifyMode::Changed, |resolved| {
                    VerifyMode::of(resolved.get(&VERIFY))
                });
                let cache = BrowserCache::new(
                    &CacheLocation::new(
                        home.root(),
                        home.browsers_path().map(std::path::Path::to_path_buf),
                    ),
                    run.owner().blocking_threads(),
                )
                .in_mode(CacheMode::of(read_only))
                .with_verify(verify)
                .with_work(run.metrics().counted_work().clone());
                let fetching = match run.settings() {
                    Some(settings) => {
                        Fetching::of(settings.resolved(), run.clock(), run.owner(), None).await
                    }
                    None => Fetching::new(run.clock()),
                };
                let fetching = if run.is_strict_replay() {
                    fetching.force_offline()
                } else {
                    fetching
                };
                let now = run.clock().timestamp();
                prepare(&cache, &pin, pinned_by, &fetching, now)
                    .await
                    .map(Arc::new)
            })
            .await?;
        Ok(Arc::clone(prepared))
    }

    /// Returns the running `lightpanda serve` Session for `(run, session_id)`,
    /// spawning it once per Session and registering Run-end cleanup on `run`'s
    /// owner (issue 1653).
    ///
    /// # Errors
    ///
    /// `executable_blocked_by_smart_app_control` when OS policy blocks
    /// Lightpanda, or `navigation_failed` when the bridge or `lightpanda
    /// serve` fails to start.
    pub(crate) async fn session(
        &self,
        run: &RunIdentity,
        session_id: &SessionId,
        executable: &Path,
        upstream: BridgeUpstream,
    ) -> Result<Arc<LightSession>, CallError> {
        let (cell, register_cleanup) = {
            let mut map = self.sessions.lock();
            let run_id = run.id().clone();
            let register = map.watched_runs.insert(run_id.clone());
            let cell = Arc::clone(
                map.by_session
                    .entry((run_id, session_id.clone()))
                    .or_default(),
            );
            (cell, register)
        };
        if register_cleanup {
            let sessions = Arc::clone(&self.sessions);
            let run_id = run.id().clone();
            let stop = run.owner().child_token();
            run.spawn(async move {
                stop.cancelled().await;
                let removed: Vec<_> = {
                    let mut map = sessions.lock();
                    map.watched_runs.remove(&run_id);
                    let keys: Vec<_> = map
                        .by_session
                        .keys()
                        .filter(|(id, _)| id == &run_id)
                        .cloned()
                        .collect();
                    keys.into_iter()
                        .filter_map(|key| map.by_session.remove(&key))
                        .collect()
                };
                drop(removed);
            });
        }
        let session = cell
            .get_or_try_init(|| async {
                spawn_serve(run, executable, upstream).await.map(Arc::new)
            })
            .await?;
        Ok(Arc::clone(session))
    }

    /// Stops and removes the `lightpanda serve` process for `(run_id,
    /// session_id)`, if one was started.
    pub(crate) fn retire(&self, run_id: &RunId, session_id: &SessionId) {
        let removed = self
            .sessions
            .lock()
            .by_session
            .remove(&(run_id.clone(), session_id.clone()));
        drop(removed);
    }
}

/// The arguments of `lightpanda serve` listening on loopback `port` and
/// routing every outbound connection through `proxy`. Lightpanda disables its
/// own TLS host verification because every connection goes through the
/// loopback bridge, which terminates TLS and applies the Run's per-host
/// `tls::SharedTrust` upstream (issues 1653, 1657).
pub(crate) fn serve_arguments(port: u16, proxy: &str) -> Vec<String> {
    [
        "serve",
        "--host",
        "127.0.0.1",
        "--port",
        &port.to_string(),
        "--log-level",
        "fatal",
        "--disable-metrics",
        "--http-version",
        "1.1",
        "--insecure-disable-tls-host-verification",
        "--http-proxy",
        proxy,
    ]
    .map(str::to_owned)
    .to_vec()
}

/// Starts one `lightpanda serve` process behind its loopback bridge and waits
/// until its loopback CDP port accepts connections.
#[expect(
    clippy::disallowed_types,
    reason = "light_browser binds one loopback port to pick a free port for `lightpanda serve` and connects to loopback to wait until the CDP server listens (ADR 0060)"
)]
async fn spawn_serve(
    run: &RunIdentity,
    executable: &Path,
    upstream: BridgeUpstream,
) -> Result<LightSession, CallError> {
    let failed = |reason: String| {
        CallError::new(
            &NAVIGATION_FAILED,
            format!("Lightpanda CDP server did not start: {reason}."),
            &NavigationFailedDetails {
                url: None,
                error: Some("net::ERR_FAILED".to_owned()),
            },
        )
    };
    let bridge = bridge::Bridge::open(run, upstream.clone())
        .await
        .map_err(|error| failed(error.to_string()))?;
    let port = {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|error| failed(error.to_string()))?;
        listener
            .local_addr()
            .map_err(|error| failed(error.to_string()))?
            .port()
    };
    let mut command = tokio::process::Command::new(executable);
    command
        .args(serve_arguments(port, &bridge.proxy_url()))
        .env_clear()
        .env("LIGHTPANDA_DISABLE_TELEMETRY", "true")
        .current_dir(run.folder())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut group = Children::new().map_err(|error| failed(error.to_string()))?;
    let mut child = group.spawn(command).map_err(|error| {
        executables::blocked_by_smart_app_control(executable, &error)
            .unwrap_or_else(|| failed(format!("it does not start: {error}")))
    })?;
    let deadline = run.clock().now() + STARTUP_WAIT;
    loop {
        if let Ok(stream) = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
            drop(stream);
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                return Err(failed(format!("it exited before listening ({status})")));
            }
            Ok(None) => {}
            Err(error) => return Err(failed(error.to_string())),
        }
        if run.clock().now() >= deadline {
            return Err(failed(format!(
                "it did not open port {port} within {}s",
                STARTUP_WAIT.as_secs()
            )));
        }
        run.clock().sleep(STARTUP_POLL).await;
    }
    Ok(LightSession {
        ws_url: format!("ws://127.0.0.1:{port}/"),
        bridge,
        upstream,
        page_slot: Arc::new(Semaphore::new(1)),
        _group: group,
        _child: Mutex::new(child),
    })
}

#[cfg(test)]
mod test_helpers {
    use std::process::Stdio;
    use std::sync::Arc;

    use goodfetch_engine::children::Children;
    use goodfetch_engine::run_identity::RunIdentity;
    use tokio::sync::Semaphore;

    use super::{LightSession, bridge};
    use crate::sync::Mutex;
    use crate::transports::BridgeUpstream;

    impl LightSession {
        /// Opens a real [`LightSession`] over a loopback bridge with a
        /// short-lived no-op child (`current_exe --help`) so unit tests can
        /// register a live `light_browser` page through `register_light_page`
        /// without requiring a Lightpanda binary.
        pub(crate) async fn start_noop(run: &RunIdentity, upstream: BridgeUpstream) -> Arc<Self> {
            let bridge = bridge::Bridge::open(run, upstream.clone())
                .await
                .expect("loopback bridge opens");
            let exe = std::env::current_exe().expect("test binary path");
            let mut command = tokio::process::Command::new(exe);
            command
                .arg("--help")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let mut group = Children::new().expect("child group");
            let mut child = group.spawn(command).expect("spawn noop child");
            let _ = child.wait().await;
            group.kill_all();
            Arc::new(Self {
                ws_url: "ws://127.0.0.1:0/".to_owned(),
                bridge,
                upstream,
                page_slot: Arc::new(Semaphore::new(1)),
                _group: group,
                _child: Mutex::new(child),
            })
        }
    }
}

#[cfg(test)]
mod tests;
