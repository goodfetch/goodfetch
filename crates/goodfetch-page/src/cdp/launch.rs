//! A Run's browser, launched by the engine (ADRs 0017, 0024, 0098 and
//! 0115): its build prepared in the Browser cache from the call that
//! launches it, so a missing build raises its code there and nowhere
//! earlier, held under a shared lock until the process exits; the process
//! started over its debugging pipe, never a debugging port, on a Browser
//! data folder of its own in the Run's folder, a headful one on Linux
//! with no display server on a virtual display of its own (ADR 0035);
//! and its end: when the Run stops, or the
//! browser pool closes it, the browser is asked to close, then killed if it
//! does not, its data folder removed and its build released.
//!
//! Size: owns every step of one browser process lifecycle (executable resolution,
//! debugging pipe attachment, launch, supervision, and graceful shutdown).

mod arguments;
pub(crate) use arguments::{LaunchMode, is_host_window_user_agent, wpt_base_arguments};
mod gui_session;
#[cfg(target_os = "linux")]
mod headful;
#[cfg(windows)]
mod named_pipes;
#[cfg(unix)]
mod pipe;
mod preferences;

#[cfg(target_os = "linux")]
use headful::Display;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use super::Driving;
use crate::browser_run::BrowserRun;
use crate::egress_relay::authority::Authority;
use goodfetch_cdp::{CommandLog, Connection};
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::browser_cache::{
    BrowserCache, BrowserChoice, BrowserSource, BuildPlatform, CHROME_HEADLESS_SHELL,
    CacheLocation, CacheMode, HeldArtifact, Pins, Platform, PlatformNotice, VerifyMode,
    browser_source, installed_browser, installed_browser_candidates,
};
use goodfetch_engine::children::Children;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::dns::HostMapping;
use goodfetch_engine::egress::Policy;
use goodfetch_engine::executables;
use goodfetch_engine::home::Home;
use goodfetch_engine::metrics::Counted;
use goodfetch_engine::pinned_download::Fetching;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::sandbox_probe::{self, Probed};
use goodfetch_engine::secrets::DriverSlot;
use goodfetch_engine::settings::{Resolved, RunSettings, get_or_default};
use goodfetch_engine::transport;
use goodfetch_engine::{BrowserRoots, CallError};
use goodfetch_protocol::browser_cache::{
    ArtifactKind, BROWSER_EXECUTABLE_PATH, BROWSER_NOT_INSTALLED, BrowserNotInstalledDetails,
    MissingBrowser, READ_ONLY, VERIFY,
};
#[cfg(target_os = "linux")]
use goodfetch_protocol::page::BROWSER_HEADLESS;
use goodfetch_protocol::page::{
    BROWSER_HEADLESS_SHELL, BROWSER_LAUNCH_FAILED, BrowserExit, BrowserLaunchFailedDetails,
};
use goodfetch_protocol::security::{SECURITY_BROWSER_SANDBOX, SECURITY_RAW_CDP_EGRESS_PROXY};
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SettingsLayer, TIMEOUT_CLOSE,
};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// The folder of the Run's Browser data folders, in its folder: one per
/// browser, by its number in the Run's browser pool.
const DATA_FOLDERS: &str = "browser-data";

/// The folder of a Chromium profile's default user, in its data directory.
const DEFAULT_PROFILE: &str = "Default";

/// What Chromium adds below its temporary folder for its own socket, which
/// it stops on when that path is too long for the OS: the longest of the
/// browsers the engine starts (Chrome's folder is `.com.google.Chrome.*`).
const CHROMIUM_SOCKET: &str = "/.org.chromium.Chromium.XXXXXX/SingletonSocket";

/// How the engine starts a Run's browser, a value its composition chooses
/// (ADR 0059): the Browser cache's build, as a process over its debugging
/// pipe, or a loopback CDP WebSocket endpoint (`ws://127.0.0.1:<port>/…` or
/// `ws://[::1]:<port>/…`), such as a certified stand-in or debugged local
/// Chromium (spec `#4190`).
#[derive(Clone, Debug)]
pub enum Launcher {
    /// The Browser cache's build, or the installed browser (ADR 0017).
    Executable,
    /// A loopback CDP WebSocket endpoint: [`Launcher::cdp_endpoint`].
    CdpEndpoint(CdpEndpoint),
}

/// A loopback CDP WebSocket endpoint that pooled browser launches connect to
/// through `cdp::borrowed::open_local_ws` (validating `ip.is_loopback()`),
/// with an optional OS process ID for governor `/proc` tests (ADR 0140's C7).
#[derive(Clone, Debug)]
pub struct CdpEndpoint {
    url: String,
    process: Option<u32>,
}

impl CdpEndpoint {
    /// Targets the loopback `ws://` CDP endpoint at `url`, reading browser
    /// memory from `process` when given (none walks nothing).
    #[must_use]
    pub fn new(url: impl Into<String>, process: Option<u32>) -> Self {
        Self {
            url: url.into(),
            process,
        }
    }

    /// The loopback WebSocket URL this endpoint targets.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Optional OS process ID whose memory the browser pool reads.
    #[must_use]
    pub const fn process(&self) -> Option<u32> {
        self.process
    }
}

impl Launcher {
    /// A launcher connecting pooled browsers to the loopback `ws://` CDP
    /// endpoint at `url`, reading browser memory from `process` when given
    /// (ADR 0140's C7): none walks nothing.
    #[must_use]
    pub fn cdp_endpoint(url: impl Into<String>, process: Option<u32>) -> Self {
        Self::CdpEndpoint(CdpEndpoint::new(url, process))
    }
}

/// A launched browser: its connection, how its process ended once it did,
/// and its executable.
pub(crate) struct Launched {
    /// The CDP connection over its pipe.
    pub(crate) connection: Connection,
    /// `None` while it runs; how it ended once it exited.
    pub(crate) exit: watch::Receiver<Option<BrowserExit>>,
    /// Its executable.
    pub(crate) executable: PathBuf,
    /// Whether it runs headless (`browser.headless`), so its pages need the
    /// full build's window identity (#3224, #3297).
    pub(crate) headless: bool,
    /// Whether it runs `chrome-headless-shell` (`browser.headless_shell`),
    /// which rejects `chrome://version/` and defaults downloads to `deny`
    /// with events disabled (#3297, #3298).
    pub(crate) headless_shell: bool,
    /// Its process's ID, by which its memory is read.
    pub(crate) process: Option<u32>,
    /// Cancelled once its process exited and its data folder is gone, so
    /// another launch may take the folder.
    pub(crate) released: CancellationToken,
}

/// How a launched browser shows its pages, as `browser.headless` says: the
/// Run's for a Session that is not `stealth`, and a `stealth` Session's
/// own, which shows a window by default (ADR 0035). A browser of the pool
/// takes only Sessions of its window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Window {
    /// With no window.
    Headless,
    /// In a window: on Linux where the engine's environment names no
    /// display server, on a virtual display of its own.
    Headful,
}

impl Window {
    /// The window `browser.headless` set to `headless` asks for.
    pub(crate) const fn of(headless: bool) -> Self {
        if headless {
            Self::Headless
        } else {
            Self::Headful
        }
    }
}

/// The pool's configuration for a local browser, shared across launch attempts.
/// Each attempt starts its tasks on the browser's child owner (ADR 0146).
pub(crate) struct LocalBrowserConfig {
    pub(crate) run: Arc<BrowserRun>,
    pub(crate) launcher: Launcher,
    pub(crate) home: Home,
    pub(crate) pins: Arc<Pins>,
    pub(crate) number: u64,
    pub(crate) window: Window,
    pub(crate) mode: LaunchMode,
    /// The egress relay's certificate authority, which it trusts.
    pub(crate) authority: Option<Arc<Authority>>,
    /// Whether this dedicated browser enables Global Privacy Control
    /// (`GlobalPrivacyControlApi` + `Browser.setGlobalPrivacyControl`,
    /// ADR 0048, issue 758).
    pub(crate) gpc: bool,
    /// When this dedicated browser launches on a user's Profile directory in
    /// place (ADR 0056, ticket #737).
    pub(crate) profile: Option<crate::profile_directory::ProfileDirectory>,
    /// When this dedicated browser launches with a Session-specific
    /// `--user-agent` template (refreshed to the browser's version at launch)
    /// so shared and service workers match its `basic` identity (#4001).
    pub(crate) user_agent: Option<String>,
}

/// The executable of Chrome for Testing's build for `platform`, its
/// headless shell when `shell`, in the folder its archive unpacks to.
fn executable_in(files: &Path, platform: BuildPlatform, shell: bool) -> Option<PathBuf> {
    let executable = if shell {
        platform.chrome_headless_shell_executable()
    } else {
        platform.chrome_for_testing_executable()
    };
    executable.map(|executable| {
        executable
            .split('/')
            .fold(files.to_path_buf(), |path, part| path.join(part))
    })
}

/// `capability_unavailable` for `browser.headless_shell`, set in `layer`,
/// where the engine runs an installed Chromium, which has no headless
/// shell.
fn no_shell(layer: SettingsLayer) -> CallError {
    CallError::new(
        &CAPABILITY_UNAVAILABLE,
        format!(
            "Chrome for Testing builds no headless shell for this platform, where the engine runs the distribution's Chromium: set `{}: false`.",
            BROWSER_HEADLESS_SHELL.name
        ),
        &CapabilityUnavailableDetails {
            key: BROWSER_HEADLESS_SHELL.name.to_owned(),
            layer,
            kind: CHROME_HEADLESS_SHELL.to_owned(),
            fix: format!("`{}: false`", BROWSER_HEADLESS_SHELL.name),
        },
    )
}

/// What a download of a missing build may do under the Run's settings.
async fn fetching(on: &RunIdentity, secrets: &DriverSlot) -> Fetching {
    let fetching = match on.settings() {
        Some(settings) => {
            Fetching::of(settings.resolved(), on.clock(), on.owner(), Some(secrets)).await
        }
        None => Fetching::new(on.clock()),
    };
    if on.is_strict_replay() {
        fetching.force_offline()
    } else {
        fetching
    }
}

/// Computes the process-level `--accept-lang` value from `host_lang`:
/// `chrome-headless-shell` always needs it because it ignores `LANG`, and
/// full Chromium receives it whenever `LANG` selects a non-default locale so
/// distribution Chromium on hosts without that OS locale pack still matches
/// the HTTP tier's `Accept-Language` (ADR 0021; issue 2533).
fn launch_accept_language(headless_shell: bool, host_lang: Option<&str>) -> Option<String> {
    if headless_shell {
        return Some(
            crate::document_request::DocumentRequest::accept_language_list_for_host(host_lang),
        );
    }
    host_lang
        .map(|lang| {
            crate::document_request::DocumentRequest::accept_language_list_for_host(Some(lang))
        })
        .filter(|list| list != "en-US,en")
}

/// Whether a browser can be started for `on` without downloading a missing
/// build into the Browser cache (ADR 0048; issue 1638).
///
/// A loopback [`Launcher::CdpEndpoint`] is available whenever its URL passes
/// loopback validation. A Borrowed browser (`session.source.cdp_url`) needs no
/// cached build. For a local launch, checks whether the pinned build's
/// executable already exists in the cache (or an installed distribution
/// browser is present on platforms that use one) without starting a download
/// or hashing the whole tree.
pub(crate) async fn is_installed(
    on: &RunIdentity,
    launcher: &Launcher,
    home: &Home,
    pins: &Pins,
) -> bool {
    if on.is_strict_http() {
        return false;
    }
    match launcher {
        Launcher::CdpEndpoint(endpoint) => {
            super::borrowed::validate_loopback_ws(endpoint.url()).is_ok()
        }
        Launcher::Executable => {
            let settings = on.settings().map(RunSettings::resolved);
            if settings.is_some_and(|resolved| {
                resolved
                    .value(&goodfetch_protocol::settings::SESSION_SOURCE)
                    .get("cdp_url")
                    .and_then(serde_json::Value::as_str)
                    .is_some()
            }) {
                return true;
            }
            let shell = get_or_default::<bool>(settings, &BROWSER_HEADLESS_SHELL);
            let choice = BrowserChoice::Default;
            match browser_source(Platform::current(), &choice, &BTreeMap::new()) {
                BrowserSource::Pinned { name, platform, .. } => {
                    let name = if shell { CHROME_HEADLESS_SHELL } else { name };
                    let Some(pinned) = pins.browser(name, platform) else {
                        return false;
                    };
                    let location = CacheLocation::new(
                        home.root(),
                        home.browsers_path().map(Path::to_path_buf),
                    );
                    let files = location.artifact_files(&pinned.id);
                    let Some(executable) = executable_in(&files, platform, shell) else {
                        return false;
                    };
                    on.owner().blocking(move || executable.is_file()).await
                }
                BrowserSource::Installed { candidates, .. } => {
                    if shell {
                        return false;
                    }
                    let candidates =
                        installed_browser_candidates(&choice, candidates, home.browsers_path());
                    installed_browser(
                        &on.owner().blocking_threads(),
                        &choice,
                        &candidates,
                        pins.pinned_by.product,
                    )
                    .await
                    .is_ok()
                }
            }
        }
    }
}

/// The [`BrowserCache`] configured for `on` in `home`, honoring
/// `browser_cache.read_only` and `browser_cache.verify` and counting full
/// content digests on `on`'s `CountedWork` (`C7.cache_digests`).
fn browser_cache(on: &RunIdentity, home: &Home) -> BrowserCache {
    let settings = on.settings().map(RunSettings::resolved);
    let read_only = get_or_default(settings, &READ_ONLY);
    let verify: &str = get_or_default(settings, &VERIFY);
    BrowserCache::new(
        &CacheLocation::new(home.root(), home.browsers_path().map(Path::to_path_buf)),
        on.owner().blocking_threads(),
    )
    .in_mode(CacheMode::of(read_only))
    .with_verify(VerifyMode::of(verify))
    .with_work(on.metrics().counted_work().clone())
}

/// A resolved browser build. Only a pinned build holds a cache lock and
/// can supply a major version without running the executable.
struct Executable {
    path: PathBuf,
    held: Option<HeldArtifact>,
    kind: &'static str,
    pinned_major: Option<u32>,
}

impl Executable {
    fn installed(path: PathBuf, kind: &'static str) -> Self {
        Self {
            path,
            held: None,
            kind,
            pinned_major: None,
        }
    }
}

/// The browser's executable, the build it holds while it runs, and its
/// kind, as `goodfetch.browser.running`'s `browser` label names it: the
/// pinned release's headless shell under `browser.headless_shell`, which
/// `shell` gives with the layer that set it, or the installed browser
/// matching `profile.browser` when launching a `profile_directory` in place
/// (ADR 0056; ticket #737). Its blocking work runs on `on`'s owner, the
/// browser's.
async fn executable(
    config: &LocalBrowserConfig,
    on: &RunIdentity,
    shell: Option<SettingsLayer>,
) -> Result<Executable, CallError> {
    use goodfetch_protocol::settings::session_source::BrowserName;
    let LocalBrowserConfig {
        run,
        home,
        pins,
        profile,
        ..
    } = config;
    if let Some(profile) = profile
        && matches!(
            profile.browser,
            BrowserName::Chrome | BrowserName::Edge | BrowserName::Brave
        )
    {
        let browser = profile.browser;
        let roots = run.engine.browser_roots();
        let path = on
            .owner()
            .blocking(move || resolve_installed_executable(browser, &roots))
            .await?;
        return Ok(Executable::installed(path, browser.as_str()));
    }
    let choice = get_or_default::<Option<&str>>(
        on.settings().map(RunSettings::resolved),
        &BROWSER_EXECUTABLE_PATH,
    )
    .map_or(BrowserChoice::Default, |path| {
        BrowserChoice::Path(PathBuf::from(path))
    });
    match browser_source(Platform::current(), &choice, &BTreeMap::new()) {
        BrowserSource::Pinned {
            name,
            platform,
            notice,
        } => {
            notice_of(notice);
            let (name, kind) = if shell.is_some() {
                (CHROME_HEADLESS_SHELL, "chrome_headless_shell")
            } else {
                (name, "chrome_for_testing")
            };
            let cache = browser_cache(on, home);
            let pinned = pins.browser(name, platform).ok_or_else(|| {
                CallError::new(
                    &BROWSER_NOT_INSTALLED,
                    format!("this version pins no {name} build for this platform"),
                    &BrowserNotInstalledDetails {
                        missing: MissingBrowser::Path {
                            path: cache.root().display().to_string(),
                        },
                        fix: "Name an installed browser by its path".to_owned(),
                    },
                )
            })?;
            let major = parse_major_version(&pinned.id.build);
            let now = on.clock().timestamp();
            let fetching = fetching(on, run.engine.secret_driver()).await;
            let prepared = cache
                .prepare(pinned, &pins.pinned_by, &fetching, now, &mut |_progress| {})
                .await
                .map_err(|error| error.to_call_error())?;
            let files = prepared.artifact.files();
            let executable = executable_in(&files, platform, shell.is_some())
                .ok_or_else(|| launch_failed(&files, None, "no executable for this platform"))?;
            Ok(Executable {
                path: executable,
                held: Some(prepared.artifact),
                kind,
                pinned_major: major,
            })
        }
        BrowserSource::Installed { candidates, notice } => {
            if let Some(layer) = shell {
                return Err(no_shell(layer));
            }
            notice_of(notice);
            let candidates =
                installed_browser_candidates(&choice, candidates, home.browsers_path());
            let path = installed_browser(
                &on.owner().blocking_threads(),
                &choice,
                &candidates,
                pins.pinned_by.product,
            )
            .await
            .map_err(|error| error.to_call_error())?;
            Ok(Executable::installed(path, "chromium"))
        }
    }
}

/// Extracts the major version from a pinned build ID or `executable --version`
/// line (e.g. `156.0.8078.4-linux64` or `Google Chrome for Testing 156.0.8078.4`).
pub(super) fn parse_major_version(text: &str) -> Option<u32> {
    text.split_whitespace().find_map(|token| {
        let candidate = token.split('-').next()?;
        candidate
            .contains('.')
            .then(|| goodfetch_identity_profile::BrowserVersion::parse(candidate))
            .flatten()
            .map(|version| version.major())
            .filter(|&major| major > 0)
    })
}

/// Reads the Chromium major version from `executable --version` when launching
/// an unpinned installed browser that needs a version-matched `--user-agent`.
/// Delegates to [`crate::document_request::printed_version`] so the child runs
/// inside a [`Children`] process group / Job Object with bounded stdout, an
/// `ExitStatus::success` check, and `clock`-driven deadline cleanup.
pub(super) async fn probe_browser_major(executable: &Path, clock: &Clock) -> Option<u32> {
    let printed = crate::document_request::printed_version(executable, clock)
        .await
        .ok()??;
    parse_major_version(&printed)
}

/// Computes the process-level `--user-agent` argument for a Chromium launch so
/// shared and service workers read one `navigator.userAgent` with no
/// `HeadlessChrome` (#4001, #3297): a Session's custom identity user agent
/// (refreshed to the launched browser's major version) when one is requested,
/// else the host's reduced window user agent for the build on any headless launch
/// (full build or `chrome-headless-shell`).
async fn launch_user_agent(
    executable: &Executable,
    clock: &Clock,
    headless: bool,
    custom_user_agent: Option<&str>,
) -> Option<String> {
    let custom = custom_user_agent.filter(|text| !text.trim().is_empty());
    if !headless && custom.is_none() {
        return None;
    }
    let major = match executable.pinned_major {
        Some(major) => Some(major),
        None => probe_browser_major(&executable.path, clock).await,
    };
    match custom {
        Some(template) => Some(major.map_or_else(
            || template.to_owned(),
            |major| goodfetch_identity_profile::refresh_chromium_user_agent(template, major),
        )),
        None => major.map(|major| arguments::host_window_user_agent_for(executable.kind, major)),
    }
}

fn notice_of(notice: Option<PlatformNotice>) {
    if let Some(notice) = notice {
        tracing::info!(%notice, "the Run's browser is not the default build");
    }
}

/// The CDP command log of `run`'s browsers, as
/// [`command_log::command_log`](super::command_log::command_log) gives it,
/// for the browser at `executable`.
///
/// # Errors
///
/// `browser_launch_failed` when the Run trace's writer cannot start.
async fn command_log(run: &BrowserRun, executable: &Path) -> Result<Option<CommandLog>, CallError> {
    super::command_log::command_log(run).await.map_err(|error| {
        launch_failed(
            executable,
            None,
            &format!("the Run trace's CDP log cannot start: {error}"),
        )
    })
}

fn launch_failed(executable: &Path, exit: Option<BrowserExit>, reason: &str) -> CallError {
    CallError::new(
        &BROWSER_LAUNCH_FAILED,
        format!(
            "the browser at {} did not start: {reason}",
            executable.display()
        ),
        &BrowserLaunchFailedDetails {
            executable: executable.display().to_string(),
            exit,
        },
    )
}

/// How a process ended.
fn exit_of(status: std::process::ExitStatus) -> BrowserExit {
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal = None;
    BrowserExit {
        code: status.code(),
        signal,
    }
}

/// Launches a browser with the pool's cache, build, window and relay trust.
/// A local process uses its numbered data folder or the in-place profile.
/// Headful launches without a display server on Linux get a virtual display
/// of their own, stopped once the browser exits. A loopback endpoint instead
/// supplies the browser over WebSocket.
/// Supervision and blocking work run on `on`'s owner, the browser's
/// (ADR 0146). Cancelling `stopping` closes the browser.
///
/// # Errors
///
/// `browser_needs_gui_session` for the full build headless on macOS with
/// no GUI session (#3224); `capability_unavailable` for
/// `browser.headless_shell` where the engine runs an installed Chromium,
/// and for `browser.headless` where a window needs a virtual display that
/// does not start;
/// `browser_sandbox_unavailable` where Chromium's sandbox, on, cannot start
/// (ADR 0049); the Browser cache's codes for a missing build
/// (`browser_not_installed`, `artifact_unavailable_offline`,
/// `artifact_download_failed`),
/// `executable_blocked_by_smart_app_control` where Windows' Smart App Control
/// or another App Control policy refuses the browser (ADR 0039), and
/// `browser_launch_failed` for a command line over the host's limit (a
/// long domain policy or host mapping) and for a process that does not
/// start otherwise.
///
/// # Cancel safety
///
/// Dropping the future before the browser started leaves no process; after,
/// the stop of the browser's owner closes it.
pub(crate) async fn launch(
    config: &LocalBrowserConfig,
    on: &RunIdentity,
    stopping: CancellationToken,
) -> Result<Launched, CallError> {
    let run = &config.run;
    if on.is_strict_http() || run.identity.is_strict_http() {
        return Err(goodfetch_engine::run::strict_http_browser_required(
            "browser.launch",
        ));
    }
    if let Launcher::CdpEndpoint(endpoint) = &config.launcher {
        return launch_cdp_endpoint(config, on, endpoint, stopping).await;
    }
    let settings = run.identity.settings().map(RunSettings::resolved);
    let headless = config.window == Window::Headless;
    let shell = headless_shell_layer(settings);
    if let Some(refusal) =
        gui_session::refusal(shell.is_some(), headless, gui_session::graphic_access)
    {
        return Err(refusal);
    }
    let sandbox = get_or_default(settings, &SECURITY_BROWSER_SANDBOX);
    let probed = check_sandbox_probe(run, on, sandbox).await?;
    let executable = executable(config, on, shell).await?;
    let profile = config.profile.as_ref();
    let data_folder =
        prepare_data_folder(run, on, config.number, profile, &executable.path).await?;
    let remove_data_folder = profile.is_none().then(|| data_folder.clone());
    let command = browser_command(
        config,
        on,
        &executable,
        &data_folder,
        settings,
        sandbox,
        shell.is_some(),
    )
    .await;
    let StartedBrowser {
        connection,
        driver,
        process: mut child,
        display,
    } = start_browser(
        run,
        on,
        command,
        &executable.path,
        !headless && shell.is_none(),
    )
    .await?;
    let process = child.child.id();
    // Under AppArmor's restriction, the label the browser started under
    // says whether its sandbox can start: one the restriction holds is
    // closed before it fails on its own.
    if let Some(label) =
        confirm_apparmor_held_label(probed.as_ref(), process, &mut child.child, &on.clock()).await
    {
        let _ = child.child.start_kill();
        let _ = child.child.wait().await;
        drop((connection, driver, child, executable.held));
        stop_display(display, &on.clock()).await;
        return Err(sandbox_probe::apparmor_refusal(&executable.path, &label));
    }
    let supervisor = Supervised::new(on, stopping, connection, driver, executable.held);
    let launched = supervisor.launched(executable.path, config.window, shell.is_some(), process);
    on.spawn(supervise(
        supervisor,
        child,
        display,
        remove_data_folder,
        run.identity.metrics().browser_running(executable.kind),
    ));
    Ok(launched)
}

/// Resources to shut down together if the post-launch sandbox check fails.
struct StartedBrowser {
    connection: Connection,
    driver: Driving,
    process: Process,
    display: Option<Display>,
}

/// Starts the browser process, stopping `display` on startup failure.
async fn start_browser(
    run: &BrowserRun,
    on: &RunIdentity,
    mut command: Command,
    executable: &Path,
    need_display: bool,
) -> Result<StartedBrowser, CallError> {
    let log = command_log(run, executable).await?;
    let display = display_for(run, &on.clock(), need_display).await?;
    if let Some(display) = &display {
        command.env("DISPLAY", display.variable());
    }
    let owner = on.owner().state_owner();
    let hook: goodfetch_cdp::OwnerHook = std::sync::Arc::new(move || owner.interrupted());
    let started = start(
        command,
        run.identity.metrics().counted_work().clone(),
        log,
        hook,
    )
    .await;
    match started {
        Ok((connection, driver, process)) => Ok(StartedBrowser {
            connection,
            driver,
            process,
            display,
        }),
        Err(error) => {
            stop_display(display, &on.clock()).await;
            Err(
                executables::blocked_by_smart_app_control(executable, &error)
                    .unwrap_or_else(|| launch_failed(executable, None, &error.to_string())),
            )
        }
    }
}

/// The settings layer that enabled `browser.headless_shell`, or `None` when off.
fn headless_shell_layer(settings: Option<&Resolved>) -> Option<SettingsLayer> {
    get_or_default::<bool>(settings, &BROWSER_HEADLESS_SHELL).then(|| {
        settings
            .and_then(|settings| settings.effective(&BROWSER_HEADLESS_SHELL))
            .map_or(SettingsLayer::Default, |effective| effective.layer)
    })
}

/// Bounded backoff intervals for re-reading `/proc/<pid>/attr/apparmor/current`
/// when the first read immediately after `spawn()` sees a transient plain
/// `unconfined` label.
///
/// Linux `fs/exec.c` (`begin_new_exec`) closes `O_CLOEXEC` descriptors (waking
/// Rust's `Command::spawn` errpipe in the parent) before `commit_creds()`
/// publishes the child's AppArmor profile transition. Polling only when the
/// first read is plain `unconfined` keeps the happy path zero-overhead while
/// letting the kernel finish `commit_creds()` under CPU contention (25 ms
/// total, below Chromium's ~56 ms Crashpad dump floor so unprofiled browsers
/// are killed before emitting `.dmp` files under ADR 0074).
const APPARMOR_SETTLE_DELAYS: [Duration; 5] = [
    Duration::from_millis(1),
    Duration::from_millis(2),
    Duration::from_millis(4),
    Duration::from_millis(8),
    Duration::from_millis(10),
];

/// Returns the AppArmor label when the startup probe saw user-namespace
/// restriction and the launched browser stays under a restricting label after
/// `execve`'s `commit_creds` settles.
///
/// The fast path (host not [`Probed::Restricted`], unreadable label, or first
/// read already transitioned to a non-held profile) returns immediately with
/// zero extra reads or sleeps.
async fn confirm_apparmor_held_label(
    probed: Option<&Probed>,
    process: Option<u32>,
    child: &mut Child,
    clock: &Clock,
) -> Option<String> {
    let pid = process?;
    confirm_apparmor_held_label_with(
        probed,
        clock,
        || sandbox_probe::label_of(pid),
        || matches!(child.try_wait(), Ok(Some(_))),
    )
    .await
}

/// Whether a user-namespace-holding AppArmor `label` is plain `unconfined`
/// (not yet stacked with `unprivileged_userns`), which can appear transiently
/// between Linux `fs/exec.c`'s `do_close_on_exec()` and `commit_creds()` when
/// an unconfined parent spawns a browser whose own AppArmor profile has not
/// yet been committed.
///
/// Labels already carrying `unprivileged_userns` are irrevocable under
/// AppArmor (`audit deny change_profile`, `allow pix /** -> &unprivileged_userns`)
/// and must refuse immediately before Chromium crashes and writes a Crashpad
/// dump (ADR 0074).
fn label_is_transient_unconfined(label: &str) -> bool {
    let label = label.trim().trim_end_matches(char::from(0)).trim();
    let profiles = label
        .split_once(" (")
        .map_or(label, |(profiles, _)| profiles);
    profiles == "unconfined"
}

/// Polls `read_label` on `clock` across [`APPARMOR_SETTLE_DELAYS`] only when
/// `probed` is [`Probed::Restricted`] and the initial read reports a transient
/// `unconfined` label, stopping early if the label transitions out of
/// restriction, escalates to an irrevocable `unprivileged_userns` label, or
/// `has_exited` observes that the browser already exited. Subsequent unreadable
/// reads keep polling and fail closed with the last observed held label if no
/// later read confirms a non-held profile.
async fn confirm_apparmor_held_label_with(
    probed: Option<&Probed>,
    clock: &Clock,
    mut read_label: impl FnMut() -> Option<String>,
    mut has_exited: impl FnMut() -> bool,
) -> Option<String> {
    if !matches!(probed, Some(Probed::Restricted)) {
        return None;
    }
    let mut held =
        read_label().filter(|label| sandbox_probe::label_holds_user_namespaces(label))?;
    if !label_is_transient_unconfined(&held) {
        return Some(held);
    }
    for delay in APPARMOR_SETTLE_DELAYS {
        if has_exited() {
            return Some(held);
        }
        clock.sleep(delay).await;
        match read_label() {
            Some(label) if sandbox_probe::label_holds_user_namespaces(&label) => {
                if !label_is_transient_unconfined(&label) {
                    return Some(label);
                }
                held = label;
            }
            Some(_) => return None,
            None => {
                if has_exited() {
                    return Some(held);
                }
            }
        }
    }
    Some(held)
}

/// Chromium's sandbox stays on unless switched off; where the startup
/// probe refused it, no browser starts (ADR 0049).
async fn check_sandbox_probe(
    run: &BrowserRun,
    on: &RunIdentity,
    sandbox: bool,
) -> Result<Option<Probed>, CallError> {
    if !sandbox {
        return Ok(None);
    }
    let probe = run.engine.sandbox_probe().clone();
    let probed = on.owner().blocking(move || probe.probed().clone()).await;
    if let Some(refusal) = probed.refusal() {
        return Err(refusal);
    }
    Ok(Some(probed))
}

/// Connects a Run's pooled browser to a loopback CDP WebSocket endpoint via
/// `cdp::borrowed::open_local_ws` (validating `ip.is_loopback()`). When `pins`
/// carries a platform-independent browser fixture (as B2's pool cells do,
/// #2180), prepares and holds it through [`BrowserCache::prepare`] so
/// `browser_cache.verify` and `C7.cache_digests` are exercised on the pool
/// launch path. `stopping` asks it to close within the Run's `timeout.close`,
/// draining both the CDP driver and WebSocket bridge tasks on shutdown
/// (issue 2594).
///
/// # Errors
///
/// The Browser cache's codes when preparing a pinned fixture build fails, or
/// `browser_launch_failed` when `endpoint.url()` is not a loopback `ws://`
/// address, refuses the connection, or the Run trace's CDP log cannot start.
async fn launch_cdp_endpoint(
    config: &LocalBrowserConfig,
    on: &RunIdentity,
    endpoint: &CdpEndpoint,
    stopping: CancellationToken,
) -> Result<Launched, CallError> {
    let LocalBrowserConfig {
        run, home, pins, ..
    } = config;
    let held = if let Some(pinned) = pins
        .for_platform(None)
        .find(|artifact| artifact.id.kind == ArtifactKind::Browser)
    {
        let cache = browser_cache(on, home);
        let fetching = fetching(on, run.engine.secret_driver()).await;
        let prepared = cache
            .prepare(
                pinned,
                &pins.pinned_by,
                &fetching,
                on.clock().timestamp(),
                &mut |_progress| {},
            )
            .await
            .map_err(|error| error.to_call_error())?;
        Some(prepared.artifact)
    } else {
        None
    };
    let executable = Path::new(endpoint.url());
    let socket = super::borrowed::open_local_ws(endpoint.url()).await?;
    let log = command_log(run, executable).await?;
    let owner = on.owner().state_owner();
    let hook: goodfetch_cdp::OwnerHook = std::sync::Arc::new(move || owner.interrupted());
    let stop_transport = CancellationToken::new();
    let (connection, driver, bridge) = super::borrowed::bridge_local_ws(
        socket,
        run.identity.metrics().counted_work().clone(),
        log,
        hook,
        stop_transport.clone(),
    );
    let supervisor = Supervised::new(on, stopping, connection, driver, held);
    let launched = supervisor.launched(
        executable.to_path_buf(),
        config.window,
        false,
        endpoint.process(),
    );
    on.spawn(supervise_cdp_endpoint(supervisor, bridge, stop_transport));
    Ok(launched)
}

/// Runs a loopback CDP endpoint's connection and WebSocket bridge until either
/// ends or `stopping` asks it to close within the Run's `timeout.close`; then
/// stops and awaits both `driver` and `bridge` so the requests channel is
/// always closed and drained (issue 2594), reports how it ended, and releases
/// it.
async fn supervise_cdp_endpoint(
    supervisor: Supervised,
    bridge: Pin<Box<dyn Future<Output = ()> + Send>>,
    stop_transport: CancellationToken,
) {
    let Supervised {
        on,
        stopping,
        connection,
        driver,
        exits,
        held,
        released,
    } = supervisor;
    let close = Deadline::of_resolved(on.settings().map(RunSettings::resolved), &TIMEOUT_CLOSE);
    let closed = async {
        stopping.cancelled().await;
        let _ = connection
            .send_raw(
                "Browser.close",
                None,
                serde_json::json!({}),
                close.duration(),
            )
            .await;
    };
    tokio::pin!(driver);
    tokio::pin!(bridge);
    tokio::select! {
        _ = &mut driver => {
            stop_transport.cancel();
            (&mut bridge).await;
        }
        () = &mut bridge => {
            let _ = (&mut driver).await;
        }
        () = closed => {
            stop_transport.cancel();
            let _ = (&mut driver).await;
            (&mut bridge).await;
        }
    }
    drop((connection, held));
    exits.send_replace(Some(BrowserExit {
        code: stopping.is_cancelled().then_some(0),
        signal: None,
    }));
    released.cancel();
}

/// Writes the starting preferences of the default profile in
/// `data_folder`, keeping every other preference the profile already holds.
async fn write_preferences(on: &RunIdentity, data_folder: &Path) -> std::io::Result<()> {
    let created = data_folder.join(DEFAULT_PROFILE);
    on.owner()
        .blocking(
            #[expect(
                clippy::disallowed_methods,
                reason = "it runs on the tasks module's blocking policy"
            )]
            move || {
                let file = created.join("Preferences");
                std::fs::create_dir_all(&created)?;
                let existing = match std::fs::read_to_string(&file) {
                    Ok(text) => Some(text),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error),
                };
                std::fs::write(file, preferences::starting_preferences(existing.as_deref()))
            },
        )
        .await
}

/// Build the process command from the Run's settings and the resolved build.
/// Log degraded launch warnings and close the standard streams. Use `/tmp`
/// when the temporary folder is too deep for Chromium's socket.
async fn browser_command(
    config: &LocalBrowserConfig,
    on: &RunIdentity,
    executable: &Executable,
    data_folder: &Path,
    settings: Option<&Resolved>,
    sandbox: bool,
    headless_shell: bool,
) -> Command {
    let headless = config.window == Window::Headless;
    let user_agent = launch_user_agent(
        executable,
        &on.clock(),
        headless,
        config.user_agent.as_deref(),
    )
    .await;
    let accept_language = launch_accept_language(headless_shell, config.run.engine.host_lang());
    let profile = config.profile.as_ref();
    let strict_replay = on.is_strict_replay();
    let resolve = if strict_replay {
        HostMapping::default()
    } else {
        settings.map(HostMapping::of).unwrap_or_default()
    };
    // A policy that is no policy opens no page anyway (`setting_invalid`).
    // Behind the egress relay, which every Session's context takes as its
    // proxy, the relay holds what the script would.
    let relayed: bool = get_or_default(settings, &SECURITY_RAW_CDP_EGRESS_PROXY);
    let proxy_script = if strict_replay && (!relayed || profile.is_some()) {
        Some("function FindProxyForURL() { return \"PROXY egress-refused.invalid:9\"; }".to_owned())
    } else {
        settings
            .filter(|_| !relayed)
            .and_then(|settings| Policy::of(settings).ok())
            .and_then(|policy| policy.proxy_script())
    };
    let built = arguments::arguments(&arguments::Launch {
        data_folder,
        headless,
        headless_shell,
        user_agent: user_agent.as_deref(),
        accept_language: accept_language.as_deref(),
        resolve: &resolve,
        shared_memory: shared_memory(on).await,
        proxy_script: proxy_script.as_deref(),
        sandbox,
        relay_authority: config.authority.as_deref().map(Authority::spki_sha256),
        gpc: if config.gpc {
            arguments::GlobalPrivacyControl::On
        } else {
            arguments::GlobalPrivacyControl::Off
        },
        profile_mode: match profile {
            Some(profile) => arguments::ProfileMode::InPlace {
                chromium_profile: profile.chromium_profile.as_deref(),
            },
            None => arguments::ProfileMode::Fresh,
        },
        mode: config.mode,
        strict_replay: if strict_replay {
            arguments::StrictReplay::On
        } else {
            arguments::StrictReplay::Off
        },
    });
    for warning in &built.warnings {
        tracing::warn!(%warning, "the Run's browser launches degraded");
    }
    let mut command = Command::new(&executable.path);
    command
        .args(built.command_line)
        .envs(built.environment.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let temporary = std::env::temp_dir();
    let browsers = transport::temporary_folder_for_sockets(&temporary, CHROMIUM_SOCKET.len());
    if browsers != temporary {
        command.env("TMPDIR", browsers);
    }
    command
}

async fn prepare_data_folder(
    run: &BrowserRun,
    on: &RunIdentity,
    number: u64,
    profile: Option<&crate::profile_directory::ProfileDirectory>,
    executable: &Path,
) -> Result<PathBuf, CallError> {
    if let Some(profile) = profile {
        return Ok(profile.path.clone());
    }
    let data_folder = run
        .identity
        .folder()
        .join(DATA_FOLDERS)
        .join(number.to_string());
    write_preferences(on, &data_folder)
        .await
        .map_err(|error| launch_failed(executable, None, &error.to_string()))?;
    Ok(data_folder)
}

/// The size of `/dev/shm`, where Linux mounts one of its own.
#[cfg(target_os = "linux")]
async fn shared_memory(on: &RunIdentity) -> Option<u64> {
    on.owner()
        .blocking(|| {
            #[expect(
                clippy::disallowed_methods,
                reason = "it runs on the tasks module's blocking policy"
            )]
            std::fs::read_to_string("/proc/self/mounts")
        })
        .await
        .ok()
        .and_then(|mounts| arguments::shared_memory_of(&mounts))
}

/// No `/dev/shm` to measure outside Linux.
#[cfg(not(target_os = "linux"))]
#[expect(
    clippy::unused_async,
    reason = "it stands in for Linux's measure, which reads a file off the async workers"
)]
async fn shared_memory(_on: &RunIdentity) -> Option<u64> {
    None
}

/// The virtual display a browser that shows a window, as `window` says,
/// needs: Xvfb's, started on `clock`, where the engine's environment names
/// no display server.
///
/// # Errors
///
/// `capability_unavailable` naming `browser.headless`, set in the Run's
/// layer that set it, when no virtual display starts.
#[cfg(target_os = "linux")]
async fn display_for(
    run: &BrowserRun,
    clock: &Clock,
    window: bool,
) -> Result<Option<Display>, CallError> {
    if !window || run.engine.host_has_display() {
        return Ok(None);
    }
    Display::start(clock).await.map(Some).map_err(|failure| {
        let layer = run
            .identity
            .settings()
            .and_then(|settings| settings.resolved().effective(&BROWSER_HEADLESS))
            .map_or(SettingsLayer::Default, |effective| {
                // When a Run layer set `browser.headless: true` explicitly
                // and a headful Session still opened (via `stealth` or a
                // Session override), blame the Run/Session layer rather than
                // the layer that asked for headless.
                if effective.value == serde_json::Value::Bool(true)
                    && effective.layer != SettingsLayer::Default
                {
                    SettingsLayer::Run
                } else {
                    effective.layer
                }
            });
        failure.call_error(layer)
    })
}

/// No virtual display outside Linux, where a window needs none.
#[cfg(not(target_os = "linux"))]
#[expect(
    clippy::unused_async,
    reason = "it stands in for Linux's, which waits for Xvfb"
)]
async fn display_for(
    _run: &BrowserRun,
    _clock: &Clock,
    _window: bool,
) -> Result<Option<Display>, CallError> {
    Ok(None)
}

/// No virtual display outside Linux.
#[cfg(not(target_os = "linux"))]
enum Display {}

#[cfg(not(target_os = "linux"))]
impl Display {
    fn variable(&self) -> String {
        match *self {}
    }
}

/// Stops `display`, if any, on `clock`.
#[cfg_attr(
    not(target_os = "linux"),
    expect(
        clippy::unused_async,
        reason = "there is no display to wait for outside Linux"
    )
)]
async fn stop_display(display: Option<Display>, clock: &Clock) {
    #[cfg(target_os = "linux")]
    if let Some(display) = display {
        display.stop(clock).await;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (display, clock);
}

/// The browser's process, started through the engine's `children` module
/// in a process group of its own, which dies with the value (ADR 0024).
pub(crate) struct Process {
    child: Child,
    _group: Children,
}

/// Resolves the first existing installed browser executable for `browser`, or
/// returns `browser_not_installed` (ADR 0056). Runs on a blocking thread.
pub(super) fn resolve_installed_executable(
    browser: goodfetch_protocol::settings::session_source::BrowserName,
    roots: &BrowserRoots,
) -> Result<PathBuf, CallError> {
    let candidates = candidate_executables(browser, roots);
    candidates
        .iter()
        .find(|p| p.is_file())
        .cloned()
        .ok_or_else(|| missing_browser_error(browser, &candidates))
}

fn candidate_executables(
    browser: goodfetch_protocol::settings::session_source::BrowserName,
    roots: &BrowserRoots,
) -> Vec<PathBuf> {
    use goodfetch_protocol::settings::session_source::BrowserName;
    if cfg!(target_os = "macos") {
        let paths: &[&str] = match browser {
            BrowserName::Chrome => &[
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                "/Applications/Google Chrome Beta.app/Contents/MacOS/Google Chrome Beta",
            ],
            BrowserName::Edge => {
                &["/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"]
            }
            BrowserName::Brave => &["/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"],
            BrowserName::Chromium => &["/Applications/Chromium.app/Contents/MacOS/Chromium"],
            BrowserName::Firefox | BrowserName::Safari => &[],
        };
        paths.iter().map(PathBuf::from).collect()
    } else if cfg!(windows) {
        let rel = match browser {
            BrowserName::Chrome => "Google/Chrome/Application/chrome.exe",
            BrowserName::Edge => "Microsoft/Edge/Application/msedge.exe",
            BrowserName::Brave => "BraveSoftware/Brave-Browser/Application/brave.exe",
            BrowserName::Chromium => "Chromium/Application/chrome.exe",
            BrowserName::Firefox | BrowserName::Safari => return Vec::new(),
        };
        roots
            .windows_executable_bases()
            .map(|base| base.join(rel))
            .collect()
    } else {
        let paths: &[&str] = match browser {
            BrowserName::Chrome => &[
                "/opt/google/chrome/chrome",
                "/usr/bin/google-chrome",
                "/usr/bin/google-chrome-stable",
            ],
            BrowserName::Edge => &[
                "/opt/microsoft/msedge/msedge",
                "/usr/bin/microsoft-edge",
                "/usr/bin/microsoft-edge-stable",
            ],
            BrowserName::Brave => &[
                "/opt/brave.com/brave/brave",
                "/usr/bin/brave-browser",
                "/usr/bin/brave",
            ],
            BrowserName::Chromium => &[
                "/usr/bin/chromium",
                "/usr/bin/chromium-browser",
                "/usr/lib/chromium/chromium",
            ],
            BrowserName::Firefox | BrowserName::Safari => &[],
        };
        paths.iter().map(PathBuf::from).collect()
    }
}

pub(super) fn missing_browser_error(
    browser: goodfetch_protocol::settings::session_source::BrowserName,
    candidates: &[PathBuf],
) -> CallError {
    let label = browser.as_str();
    let looked = candidates
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    CallError::new(
        &BROWSER_NOT_INSTALLED,
        format!("No installed `{label}` browser found ({looked})."),
        &BrowserNotInstalledDetails {
            missing: MissingBrowser::Path {
                path: candidates
                    .first()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
            },
            fix: format!(
                "Install `{label}` or specify its executable path in `session.source.executable`."
            ),
        },
    )
}

/// Starts `command` over its debugging pipe for a short-lived browser reader
/// (such as an `installed_browser` Chromium import, ADR 0056).
pub(super) async fn start_pipe(
    command: Command,
    work: CountedWork,
) -> std::io::Result<(Connection, Driving, Process)> {
    start(command, work, None, std::sync::Arc::new(|| {})).await
}

impl Process {
    /// Asks the browser process to close cleanly via `Browser.close` and waits
    /// up to `timeout` before killing it; never removes its user data folder.
    pub(super) async fn close_gracefully(
        mut self,
        connection: &Connection,
        timeout: std::time::Duration,
    ) {
        let exited = tokio::time::timeout(timeout, async {
            let _ = connection
                .send_raw("Browser.close", None, serde_json::json!({}), timeout)
                .await;
            self.child.wait().await
        })
        .await;
        if exited.is_err() {
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
        }
    }
}

/// Starts `command` with its debugging pipe: the browser's connection,
/// which records each command's method in `log`, if any, its driver, and
/// its process.
#[cfg(unix)]
#[expect(
    clippy::unused_async,
    reason = "Windows' start awaits its pipe's connection, and both have one signature"
)]
async fn start(
    mut command: Command,
    work: CountedWork,
    log: Option<CommandLog>,
    on_interrupted: goodfetch_cdp::OwnerHook,
) -> std::io::Result<(Connection, Driving, Process)> {
    let (engine, browser) = pipe::attach(&mut command)?;
    fits_host_limit(&command)?;
    let mut group = Children::new()?;
    let child = group.spawn(command)?;
    // The parent's copies of the browser's ends close now, so its end of the
    // pipe closes when it exits.
    drop(browser);
    let (connection, driver) =
        Connection::new_owned(engine.reader, engine.writer, work, log, on_interrupted);
    Ok((
        connection,
        Box::pin(driver.run()),
        Process {
            child,
            _group: group,
        },
    ))
}

/// Starts `command` with its debugging pipe, as on Unix: the browser
/// inherits its ends of two named pipes, which `--remote-debugging-io-pipes`
/// names, and the parent's copies close once it started.
#[cfg(windows)]
async fn start(
    mut command: Command,
    work: CountedWork,
    log: Option<CommandLog>,
    on_interrupted: goodfetch_cdp::OwnerHook,
) -> std::io::Result<(Connection, Driving, Process)> {
    let pipe = named_pipes::debugging_pipe().await?;
    command.arg(pipe.browser.switch()?);
    fits_host_limit(&command)?;
    let mut group = Children::new()?;
    let child = group.spawn_inheriting(command, pipe.browser.into_handles().into())?;
    let (connection, driver) =
        Connection::new_owned(pipe.reader, pipe.writer, work, log, on_interrupted);
    Ok((
        connection,
        Box::pin(driver.run()),
        Process {
            child,
            _group: group,
        },
    ))
}

/// Refuses `command` before it spawns when the command line it spawns,
/// its debugging pipe's switch included, is over the host's limit; the
/// error names the limit and the switches that weigh most, which the
/// launch reports as `browser_launch_failed`.
fn fits_host_limit(command: &Command) -> std::io::Result<()> {
    arguments::HOST_COMMAND_LINE_LIMIT.map_or(Ok(()), |limit| {
        arguments::command_fits(command.as_std(), limit).map_err(std::io::Error::other)
    })
}

/// What the supervisor of one launched browser holds until it exits.
struct Supervised {
    /// The browser's Run's identity, starting on the browser's owner, which
    /// its blocking work runs on.
    on: RunIdentity,
    /// Cancelled when the browser's owner is: its Run stops or the pool
    /// closes the browser.
    stopping: CancellationToken,
    /// Its connection, through which it is asked to close.
    connection: Connection,
    /// The connection's driver, which the supervisor runs.
    driver: Driving,
    /// Told how the process ended, once it did.
    exits: watch::Sender<Option<BrowserExit>>,
    /// The build it runs, held until it exits.
    held: Option<HeldArtifact>,
    /// Cancelled once the browser and any ephemeral data folder are gone.
    released: CancellationToken,
}

impl Supervised {
    fn new(
        on: &RunIdentity,
        stopping: CancellationToken,
        connection: Connection,
        driver: Driving,
        held: Option<HeldArtifact>,
    ) -> Self {
        Self {
            on: on.clone(),
            stopping,
            connection,
            driver,
            exits: watch::Sender::new(None),
            held,
            released: CancellationToken::new(),
        }
    }

    /// Subscribe before spawning either supervisor so a fast exit is observed.
    fn launched(
        &self,
        executable: PathBuf,
        window: Window,
        headless_shell: bool,
        process: Option<u32>,
    ) -> Launched {
        Launched {
            connection: self.connection.clone(),
            exit: self.exits.subscribe(),
            executable,
            headless: window == Window::Headless,
            headless_shell,
            process,
            released: self.released.clone(),
        }
    }
}

/// Runs the browser's connection, waits for its process to exit or for
/// `stopping`, closes it then, within the Run's `timeout.close`, after
/// which it is killed, and releases its build and data folder.
async fn supervise(
    supervised: Supervised,
    process: Process,
    display: Option<Display>,
    remove_data_folder: Option<PathBuf>,
    running: Counted,
) {
    let Supervised {
        on,
        stopping,
        connection,
        driver,
        exits,
        held,
        released,
    } = supervised;
    let Process {
        mut child,
        _group: group,
    } = process;
    let close = Deadline::of_resolved(on.settings().map(RunSettings::resolved), &TIMEOUT_CLOSE);
    let clock = on.clock();
    let (_, status) = tokio::join!(driver, async {
        let status = tokio::select! {
            status = child.wait() => status,
            () = stopping.cancelled() => {
                // Asked to close, then waited for, all within the deadline,
                // whatever its connection does: a browser that no longer
                // reads its pipe is killed at the deadline all the same.
                let closing = clock.now();
                let exited = tokio::select! {
                    status = async {
                        let _ = connection
                            .send_raw("Browser.close", None, serde_json::json!({}), close.duration())
                            .await;
                        child.wait().await
                    } => Some(status),
                    () = clock.sleep_until(closing + close.duration()) => None,
                };
                if let Some(status) = exited {
                    status
                } else {
                    let _ = child.start_kill();
                    child.wait().await
                }
            }
        };
        drop(connection);
        drop(running);
        status
    });
    let exit = status.ok().map(exit_of);
    tracing::info!(?exit, "a browser of the Run exited");
    exits.send_replace(Some(exit.unwrap_or(BrowserExit {
        code: None,
        signal: None,
    })));
    // The group goes with its last process, then its display, and the
    // build is released.
    drop(group);
    stop_display(display, &clock).await;
    drop(held);
    if let Some(data_folder) = remove_data_folder {
        on.owner()
            .blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "it runs on the tasks module's blocking policy"
                )]
                let _ = std::fs::remove_dir_all(data_folder);
            })
            .await;
    }
    released.cancel();
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use goodfetch_cdp::Failure;
    use goodfetch_counted_work::CountedWork;
    use goodfetch_test_support::{CdpPipeAction, CertifiedFakeCdp, CertifiedFakeCdpWs, TestEnv};
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use goodfetch_engine::browser_cache::INSTALLED_BROWSER_LINK;

    use super::{
        BrowserChoice, CdpEndpoint, Executable, Launcher, Probed, Supervised, arguments,
        confirm_apparmor_held_label_with, installed_browser, installed_browser_candidates,
        is_installed, launch_accept_language, launch_user_agent, parse_major_version,
        supervise_cdp_endpoint,
    };
    use crate::cdp::borrowed;
    use crate::live_run::LiveRun;

    /// Issue 2594: when `stopping` triggers `Browser.close` and the loopback
    /// CDP endpoint answers `Browser.close` without closing the WebSocket,
    /// `supervise_cdp_endpoint` stops and awaits both `driver` and `bridge` so
    /// its requests channel closes and drains instead of dropping mid-flight.
    #[test]
    fn supervise_cdp_endpoint_stops_and_drains_driver_on_close() {
        let env = TestEnv::new();
        let stopping = CancellationToken::new();
        let stopping_in_hook = stopping.clone();
        let fake = CertifiedFakeCdpWs::start_with_hook(
            CertifiedFakeCdp::new(),
            Box::new(move |cmd, _cdp| match cmd.method.as_str() {
                "Page.enable" => {
                    stopping_in_hook.cancel();
                    CdpPipeAction::Withhold
                }
                "Browser.close" => CdpPipeAction::Respond {
                    messages: vec![json!({ "id": cmd.id, "result": {} })],
                    close_transport: false,
                },
                _ => CdpPipeAction::Forward,
            }),
        )
        .expect("CertifiedFakeCdp WebSocket starts");
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .expect("invariant: runtime starts");
        let outcome = rt.block_on(async {
            let (live, served) = LiveRun::start(&env).await;
            let socket = borrowed::open_local_ws(fake.url())
                .await
                .expect("connects to loopback CertifiedFakeCdp");
            let stop_transport = CancellationToken::new();
            let (connection, driver, bridge) = borrowed::bridge_local_ws(
                socket,
                CountedWork::default(),
                None,
                std::sync::Arc::new(|| {}),
                stop_transport.clone(),
            );
            let supervisor = Supervised::new(
                &live.run.identity,
                stopping,
                connection.clone(),
                driver,
                None,
            );
            let released = supervisor.released.clone();

            let ((), (), result) = tokio::join!(
                served,
                supervise_cdp_endpoint(supervisor, bridge, stop_transport),
                async move {
                    let res = connection
                        .send_raw("Page.enable", None, json!({}), Duration::from_secs(10))
                        .await;
                    released.cancelled().await;
                    drop((connection, live));
                    res
                }
            );
            result
        });
        fake.shutdown();

        assert!(
            matches!(outcome, Err(Failure::Disconnected)),
            "expected Disconnected once supervise_cdp_endpoint stopped driver, got {outcome:?}"
        );
    }

    #[test]
    fn cdp_endpoint_rejects_non_loopback_address() {
        let env = TestEnv::new();
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .expect("invariant: runtime starts");
        rt.block_on(async {
            let (live, served) = LiveRun::start(&env).await;
            let remote = Launcher::CdpEndpoint(CdpEndpoint::new(
                "ws://192.0.2.1:9222/devtools/browser/fake",
                None,
            ));
            let ((), (installed, connect_err)) = tokio::join!(served, async move {
                let home = goodfetch_engine::home::Home::new(env.home().to_owned());
                let pins = goodfetch_engine::browser_cache::Pins {
                    pinned_by: goodfetch_protocol::browser_cache::PinnedBy {
                        product: goodfetch_protocol::catalog::Product::Collie,
                        product_version: goodfetch_protocol::connection::ProductVersion::parse(
                            "0.0.0",
                        )
                        .expect("invariant: literal version"),
                    },
                    artifacts: Vec::new(),
                };
                let installed = is_installed(&live.run.identity, &remote, &home, &pins).await;
                let connect_err =
                    borrowed::open_local_ws("ws://192.0.2.1:9222/devtools/browser/fake")
                        .await
                        .expect_err("non-loopback CdpEndpoint must be rejected");
                drop(live);
                (installed, connect_err)
            });
            assert!(
                !installed,
                "non-loopback CdpEndpoint must not report installed"
            );
            assert_eq!(connect_err.code(), "browser_launch_failed");
        });
    }

    #[test]
    fn parse_major_version_reads_pinned_and_cli_version_strings() {
        assert_eq!(parse_major_version("156.0.8078.4"), Some(156));
        assert_eq!(parse_major_version("156.0.8078.4-linux64"), Some(156));
        assert_eq!(
            parse_major_version("Google Chrome for Testing 156.0.8078.4 \n"),
            Some(156)
        );
        assert_eq!(
            parse_major_version("Chromium 131.0.6778.85 Arch Linux"),
            Some(131)
        );
        assert_eq!(parse_major_version("0.1.0"), None);
        assert_eq!(parse_major_version("0.0.0.0"), None);
        assert_eq!(parse_major_version("0.1.0 156.0.8078.4"), Some(156));
        assert_eq!(parse_major_version("64-bit no version here"), None);
    }

    #[test]
    fn launch_user_agent_matches_headless_full_build_edge_and_custom_identity() {
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .expect("invariant: runtime starts");
        let build = |kind| Executable {
            path: "/nonexistent/chrome".into(),
            held: None,
            kind,
            pinned_major: Some(156),
        };
        let clock = goodfetch_engine::clock::Clock::system();
        rt.block_on(async {
            let headless = launch_user_agent(
                &build("chrome_for_testing"),
                &clock,
                true,
                None,
            )
            .await;
            assert_eq!(headless, Some(arguments::host_window_user_agent(156)));
            let headless_edge = launch_user_agent(
                &build("edge"),
                &clock,
                true,
                None,
            )
            .await;
            assert_eq!(
                headless_edge,
                Some(format!(
                    "{} Edg/156.0.0.0",
                    arguments::host_window_user_agent(156)
                ))
            );
            assert_eq!(
                launch_user_agent(
                    &build("chrome_headless_shell"),
                    &clock,
                    true,
                    None,
                )
                .await,
                Some(arguments::host_window_user_agent(156))
            );
            assert_eq!(
                launch_user_agent(
                    &build("chrome_for_testing"),
                    &clock,
                    false,
                    None,
                )
                .await,
                None
            );
            assert_eq!(
                launch_user_agent(
                    &build("chrome_for_testing"),
                    &clock,
                    false,
                    Some("   "),
                )
                .await,
                None
            );
            assert_eq!(
                launch_user_agent(
                    &build("chrome_for_testing"),
                    &clock,
                    true,
                    Some(""),
                )
                .await,
                Some(arguments::host_window_user_agent(156))
            );
            let custom = launch_user_agent(
                &build("chrome_for_testing"),
                &clock,
                false,
                Some(
                    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0",
                ),
            )
            .await;
            assert_eq!(
                custom.as_deref(),
                Some(
                    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/156.0.0.0 Safari/537.36 Edg/156.0.0.0"
                )
            );
        });
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous unit test fixture setup in a temp dir"
    )]
    fn installed_candidates_isolates_explicit_browsers_path_and_preserves_unset_probe() {
        let dir = tempfile::tempdir().expect("tempdir");
        let system_chromium = dir.path().join("usr-bin-chromium");
        std::fs::write(&system_chromium, "#!/bin/sh\n").expect("write stub chromium");
        let system_candidates = vec![system_chromium.clone()];

        let empty_cache = dir.path().join("empty-cache");
        std::fs::create_dir_all(&empty_cache).expect("create empty cache");

        let opt_in_cache = dir.path().join("opt-in-cache");
        std::fs::create_dir_all(&opt_in_cache).expect("create opt-in cache");
        let opt_in_link = opt_in_cache.join(INSTALLED_BROWSER_LINK);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&system_chromium, &opt_in_link).expect("symlink chromium");
        #[cfg(not(unix))]
        std::fs::copy(&system_chromium, &opt_in_link).expect("copy chromium");

        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .expect("invariant: runtime starts");
        let owner = goodfetch_engine::tasks::TaskOwner::root(
            goodfetch_engine::tasks::BlockingPolicy::Inline,
        );
        rt.block_on(async {
            // Empty explicit GOODFETCH_BROWSERS_PATH reports uninstalled even
            // though system Chromium exists.
            let isolated = installed_browser_candidates(
                &BrowserChoice::Default,
                system_candidates.clone(),
                Some(&empty_cache),
            );
            assert_eq!(isolated, vec![empty_cache.join(INSTALLED_BROWSER_LINK)]);
            assert!(
                installed_browser(
                    &owner.blocking_threads(),
                    &BrowserChoice::Default,
                    &isolated,
                    goodfetch_protocol::catalog::Product::Collie,
                )
                .await
                .is_err(),
                "empty explicit GOODFETCH_BROWSERS_PATH must report uninstalled"
            );

            // Opt-in symlink inside explicit GOODFETCH_BROWSERS_PATH resolves.
            let opted_in = installed_browser_candidates(
                &BrowserChoice::Default,
                system_candidates.clone(),
                Some(&opt_in_cache),
            );
            assert_eq!(
                installed_browser(
                    &owner.blocking_threads(),
                    &BrowserChoice::Default,
                    &opted_in,
                    goodfetch_protocol::catalog::Product::Collie,
                )
                .await
                .expect("opt-in link resolves"),
                opt_in_link
            );

            // Unset GOODFETCH_BROWSERS_PATH keeps probing system candidates.
            let unset = installed_browser_candidates(
                &BrowserChoice::Default,
                system_candidates.clone(),
                None,
            );
            assert_eq!(
                installed_browser(
                    &owner.blocking_threads(),
                    &BrowserChoice::Default,
                    &unset,
                    goodfetch_protocol::catalog::Product::Collie,
                )
                .await
                .expect("unset env probes system candidates"),
                system_chromium
            );

            // Explicit browser.executable_path is never narrowed by GOODFETCH_BROWSERS_PATH.
            let explicit_choice = BrowserChoice::Path(system_chromium.clone());
            let explicit = installed_browser_candidates(
                &explicit_choice,
                vec![system_chromium.clone()],
                Some(&empty_cache),
            );
            assert_eq!(explicit, vec![system_chromium]);
        });
    }

    #[test]
    fn launch_accept_language_passes_non_default_host_lang_and_keeps_default_silent() {
        assert_eq!(
            launch_accept_language(false, Some("fr_FR.UTF-8")),
            Some("fr-FR,fr,en-US,en".to_owned())
        );
        assert_eq!(launch_accept_language(false, Some("en_US.UTF-8")), None);
        assert_eq!(launch_accept_language(false, Some("C.UTF-8")), None);
        assert_eq!(launch_accept_language(false, None), None);
        assert_eq!(
            launch_accept_language(true, None),
            Some("en-US,en".to_owned())
        );
        assert_eq!(
            launch_accept_language(true, Some("fr_FR.UTF-8")),
            Some("fr-FR,fr,en-US,en".to_owned())
        );
    }

    #[rstest::rstest]
    #[case::chrome_for_testing_profile(Some("goodfetch-chrome-for-testing (unconfined)\n"))]
    #[case::enforced_profile(Some("chrome (enforce)\n"))]
    #[case::unreadable_label(None)]
    fn apparmor_check_returns_immediately_without_sleeping_when_first_label_is_not_held(
        #[case] first_label: Option<&str>,
    ) {
        let rt = goodfetch_test_support::runtime();
        let (result, polls, exit_checks, elapsed) = rt.block_on(async {
            let clock = goodfetch_engine::clock::Clock::system();
            let started = clock.now();
            let mut polls = 0usize;
            let mut exit_checks = 0usize;
            let result = confirm_apparmor_held_label_with(
                Some(&Probed::Restricted),
                &clock,
                || {
                    polls += 1;
                    first_label.map(str::to_owned)
                },
                || {
                    exit_checks += 1;
                    false
                },
            )
            .await;
            (
                result,
                polls,
                exit_checks,
                clock.now().duration_since(started),
            )
        });

        assert_eq!(
            (result, polls, exit_checks, elapsed),
            (None, 1, 0, Duration::ZERO)
        );
    }

    #[rstest::rstest]
    #[case::sandbox_off(None)]
    #[case::host_allows_user_namespaces(Some(Probed::Starts))]
    fn apparmor_check_skips_reading_when_host_is_not_restricted(#[case] probed: Option<Probed>) {
        let rt = goodfetch_test_support::runtime();
        let (result, elapsed) = rt.block_on(async {
            let clock = goodfetch_engine::clock::Clock::system();
            let started = clock.now();
            let result = confirm_apparmor_held_label_with(
                probed.as_ref(),
                &clock,
                || panic!("label reader must not run when host is not Probed::Restricted"),
                || panic!("exit check must not run when host is not Probed::Restricted"),
            )
            .await;
            (result, clock.now().duration_since(started))
        });

        assert_eq!((result, elapsed), (None, Duration::ZERO));
    }

    #[test]
    fn apparmor_check_resolves_transient_unconfined_race_once_profile_commits() {
        let rt = goodfetch_test_support::runtime();
        let (result, polls, elapsed) = rt.block_on(async {
            let clock = goodfetch_engine::clock::Clock::system();
            let started = clock.now();
            let sequence = [
                "unconfined\n",
                "unconfined\n",
                "goodfetch-chrome-for-testing (unconfined)\n",
            ];
            let mut polls = 0usize;
            let result = confirm_apparmor_held_label_with(
                Some(&Probed::Restricted),
                &clock,
                || {
                    let label = sequence[polls.min(sequence.len() - 1)];
                    polls += 1;
                    Some(label.to_owned())
                },
                || false,
            )
            .await;
            (result, polls, clock.now().duration_since(started))
        });

        assert_eq!(
            (result, polls, elapsed),
            (None, 3, Duration::from_millis(3))
        );
    }

    #[test]
    fn apparmor_check_refuses_persistent_unconfined_after_settle_window() {
        let rt = goodfetch_test_support::runtime();
        let (result, poll_times, elapsed) = rt.block_on(async {
            let clock = goodfetch_engine::clock::Clock::system();
            let started = clock.now();
            let mut poll_times = Vec::new();
            let result = confirm_apparmor_held_label_with(
                Some(&Probed::Restricted),
                &clock,
                || {
                    poll_times.push(clock.now().duration_since(started));
                    Some("unconfined\n".to_owned())
                },
                || false,
            )
            .await;
            (result, poll_times, clock.now().duration_since(started))
        });

        assert_eq!(
            (result.as_deref(), poll_times, elapsed),
            (
                Some("unconfined\n"),
                vec![
                    Duration::from_millis(0),
                    Duration::from_millis(1),
                    Duration::from_millis(3),
                    Duration::from_millis(7),
                    Duration::from_millis(15),
                    Duration::from_millis(25),
                ],
                Duration::from_millis(25),
            )
        );
    }

    #[rstest::rstest]
    #[case::sole_unprivileged_userns("unprivileged_userns (enforce)\n")]
    #[case::unconfined_stacked_with_unprivileged_userns(
        "unconfined//&unprivileged_userns (enforce)\n"
    )]
    #[case::chrome_profile_stacked_with_unprivileged_userns(
        "goodfetch-chrome-for-testing//&unprivileged_userns (enforce)\n"
    )]
    fn apparmor_check_refuses_irrevocable_unprivileged_userns_immediately(#[case] label: &str) {
        let rt = goodfetch_test_support::runtime();
        let (result, polls, exit_checks, elapsed) = rt.block_on(async {
            let clock = goodfetch_engine::clock::Clock::system();
            let started = clock.now();
            let mut polls = 0usize;
            let mut exit_checks = 0usize;
            let result = confirm_apparmor_held_label_with(
                Some(&Probed::Restricted),
                &clock,
                || {
                    polls += 1;
                    Some(label.to_owned())
                },
                || {
                    exit_checks += 1;
                    false
                },
            )
            .await;
            (
                result,
                polls,
                exit_checks,
                clock.now().duration_since(started),
            )
        });

        assert_eq!(
            (result.as_deref(), polls, exit_checks, elapsed),
            (Some(label), 1, 0, Duration::ZERO)
        );
    }

    #[test]
    fn apparmor_check_refuses_immediately_when_unconfined_escalates_to_stacked_restriction() {
        let rt = goodfetch_test_support::runtime();
        let (result, polls, elapsed) = rt.block_on(async {
            let clock = goodfetch_engine::clock::Clock::system();
            let started = clock.now();
            let sequence = [
                "unconfined\n",
                "unconfined//&unprivileged_userns (enforce)\n",
            ];
            let mut polls = 0usize;
            let result = confirm_apparmor_held_label_with(
                Some(&Probed::Restricted),
                &clock,
                || {
                    let label = sequence[polls.min(sequence.len() - 1)];
                    polls += 1;
                    Some(label.to_owned())
                },
                || false,
            )
            .await;
            (result, polls, clock.now().duration_since(started))
        });

        assert_eq!(
            (result.as_deref(), polls, elapsed),
            (
                Some("unconfined//&unprivileged_userns (enforce)\n"),
                2,
                Duration::from_millis(1)
            )
        );
    }

    #[test]
    fn apparmor_check_stops_early_and_refuses_when_held_browser_exits() {
        let rt = goodfetch_test_support::runtime();
        let (result, polls, elapsed) = rt.block_on(async {
            let clock = goodfetch_engine::clock::Clock::system();
            let started = clock.now();
            let mut polls = 0usize;
            let mut exit_checks = 0usize;
            let result = confirm_apparmor_held_label_with(
                Some(&Probed::Restricted),
                &clock,
                || {
                    polls += 1;
                    Some("unconfined\n".to_owned())
                },
                || {
                    exit_checks += 1;
                    exit_checks >= 2
                },
            )
            .await;
            (result, polls, clock.now().duration_since(started))
        });

        assert_eq!(
            (result.as_deref(), polls, elapsed),
            (Some("unconfined\n"), 2, Duration::from_millis(1))
        );
    }

    #[test]
    fn apparmor_check_preserves_refusal_when_held_browser_exits_and_proc_entry_disappears() {
        let rt = goodfetch_test_support::runtime();
        let (result, polls, elapsed) = rt.block_on(async {
            let clock = goodfetch_engine::clock::Clock::system();
            let started = clock.now();
            let mut polls = 0usize;
            let mut exit_checks = 0usize;
            let result = confirm_apparmor_held_label_with(
                Some(&Probed::Restricted),
                &clock,
                || {
                    polls += 1;
                    (polls == 1).then(|| "unconfined\n".to_owned())
                },
                || {
                    exit_checks += 1;
                    exit_checks >= 2
                },
            )
            .await;
            (result, polls, clock.now().duration_since(started))
        });

        assert_eq!(
            (result.as_deref(), polls, elapsed),
            (Some("unconfined\n"), 2, Duration::from_millis(1))
        );
    }

    #[test]
    fn apparmor_check_fails_closed_when_subsequent_label_stays_unreadable() {
        let rt = goodfetch_test_support::runtime();
        let (result, polls, elapsed) = rt.block_on(async {
            let clock = goodfetch_engine::clock::Clock::system();
            let started = clock.now();
            let mut polls = 0usize;
            let result = confirm_apparmor_held_label_with(
                Some(&Probed::Restricted),
                &clock,
                || {
                    polls += 1;
                    (polls == 1).then(|| "unconfined\n".to_owned())
                },
                || false,
            )
            .await;
            (result, polls, clock.now().duration_since(started))
        });

        assert_eq!(
            (result.as_deref(), polls, elapsed),
            (Some("unconfined\n"), 6, Duration::from_millis(25))
        );
    }

    #[test]
    fn apparmor_check_recovers_when_transient_unreadable_label_is_followed_by_committed_profile() {
        let rt = goodfetch_test_support::runtime();
        let (result, polls, elapsed) = rt.block_on(async {
            let clock = goodfetch_engine::clock::Clock::system();
            let started = clock.now();
            let sequence = [
                Some("unconfined\n"),
                None,
                Some("goodfetch-chrome-for-testing (unconfined)\n"),
            ];
            let mut polls = 0usize;
            let result = confirm_apparmor_held_label_with(
                Some(&Probed::Restricted),
                &clock,
                || {
                    let label = sequence[polls.min(sequence.len() - 1)];
                    polls += 1;
                    label.map(str::to_owned)
                },
                || false,
            )
            .await;
            (result, polls, clock.now().duration_since(started))
        });

        assert_eq!(
            (result, polls, elapsed),
            (None, 3, Duration::from_millis(3))
        );
    }
}
