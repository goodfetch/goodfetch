//! A Browser cache that holds the Chrome for Testing build Collie pins,
//! for a test that launches a browser (ADRs 0024, 0059 and 0098): laid out
//! as a prepared `GOODFETCH_BROWSERS_PATH` copy holds it, in the test's own
//! folder, its files taken from the same build Playwright installs for the
//! repository's own browser tests (`pnpm exec playwright install`), so no
//! test downloads a browser. Its files are hard links, so a launch's digest
//! check reads the pinned bytes, a clean-up that deletes the build never
//! touches Playwright's, and a test's folder, kept when the test fails,
//! holds no bytes of the build of its own: links to Playwright's files where
//! the system allows them, else to one copy of the build laid out beside the
//! tests' folders, which every test's cache then links (#2664: where
//! Playwright's files belong to another user, as root's `/ms-playwright` on
//! the gate host, Linux's `protected_hardlinks` refuses the link, and each
//! test's folder held a 400 MB copy). A file is copied only where neither
//! link can be made.
//!
//! Size: one concern — laying out prepared test Browser cache entries (Chrome
//! for Testing, headless shell, Lightpanda, Proving ground, versioned
//! `executable_copy` entries, and distribution Chromium fallback),
//! hard-linking their files, and launching test browsers.
#![expect(
    clippy::disallowed_methods,
    reason = "test support lays out the cache in the test's thread, never on an async worker"
)]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::env::{START_TIME, TestEnv};
use crate::facts::{CHROME_FOR_TESTING_BUILD, LIGHTPANDA_BUILD};
use crate::process::Process;
use crate::variables::{
    CHROME_FOR_TESTING_DOWNLOADS_VARIABLE, LIGHTPANDA_DOWNLOADS_VARIABLE,
    PLAYWRIGHT_BROWSERS_VARIABLE, Variables,
};

/// Playwright's revision of the Chrome for Testing build Collie pins, which
/// Playwright's pinned release (1.65.2, `browsers.json`) also runs: the name
/// of its folder.
const PLAYWRIGHT_REVISION: &str = "1255";

/// The variable that points an engine at a Browser cache (ADR 0059).
pub const BROWSERS_PATH_VARIABLE: &str = "GOODFETCH_BROWSERS_PATH";

/// Why the cache could not be laid out.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BrowserCacheError {
    /// Playwright has not installed the build: run
    /// `pnpm exec playwright install chromium`.
    #[error(
        "Playwright's Chrome for Testing {CHROME_FOR_TESTING_BUILD} is not at {0}: run `pnpm exec playwright install chromium`"
    )]
    NotInstalled(PathBuf),
    /// This platform has no Chrome for Testing build.
    #[error("Chrome for Testing has no build for this platform")]
    NoBuild,
    /// The tests' copy of Foxhound's pinned Lightpanda build is missing:
    /// run `ci/lightpanda-fetch.sh` (part of `just fetch`).
    #[error(
        "Lightpanda {LIGHTPANDA_BUILD} is not at {0}: run `ci/lightpanda-fetch.sh` (part of `just fetch`)"
    )]
    LightpandaNotFetched(PathBuf),
    /// The tests' copy of the pinned Chrome for Testing build's archive is
    /// missing: run `ci/chrome-for-testing-fetch.sh` (part of `just fetch`).
    #[error(
        "Chrome for Testing {CHROME_FOR_TESTING_BUILD}'s archive is not at {0}: run `ci/chrome-for-testing-fetch.sh` (part of `just fetch`)"
    )]
    ChromeForTestingNotFetched(PathBuf),
    /// The cache's files could not be written.
    #[error("the Browser cache cannot be laid out: {0}")]
    Io(#[from] io::Error),
}

/// The name the full build is pinned under, and its entry's folder.
const CHROME_FOR_TESTING: &str = "chrome-for-testing";

/// The name the headless shell of the same release is pinned under, and
/// its entry's folder (#3224).
const CHROME_HEADLESS_SHELL: &str = "chrome-headless-shell";

/// Opt-in distribution Chromium link laid out inside a test's
/// `GOODFETCH_BROWSERS_PATH` directory on platforms without Chrome for
/// Testing (`aarch64` / `musl`), so tests calling [`browser_cache`] opt in to
/// distribution Chromium while empty explicit `GOODFETCH_BROWSERS_PATH`
/// directories remain isolated. Mirrors
/// `goodfetch_engine::browser_cache::INSTALLED_BROWSER_LINK` (ADR 0062:
/// `goodfetch-test-support` depends on no engine crate).
pub(crate) const INSTALLED_BROWSER_LINK: &str = "chromium";

/// The folder the headless shell's archive unpacks to on this platform.
fn shell_platform_folder() -> Option<String> {
    let platform = platform_folder()?.strip_prefix("chrome-")?;
    Some(format!("{CHROME_HEADLESS_SHELL}-{platform}"))
}

/// Distribution Chromium candidate paths checked on Linux platforms where
/// Chrome for Testing has no build (`aarch64` and `musl`; matches
/// `goodfetch-engine/src/browser_cache/platform.rs`).
#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_env = "musl")))]
const DISTRIBUTION_CHROMIUM_CANDIDATES: &[&str] = &[
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
    "/usr/lib/chromium/chromium",
];

#[cfg(any(
    all(target_os = "linux", any(target_arch = "aarch64", target_env = "musl")),
    test
))]
fn distribution_chromium_executable_in(candidates: &[&Path]) -> Option<PathBuf> {
    candidates
        .iter()
        .find(|path| path.is_file())
        .map(|path| (*path).to_owned())
}

/// First installed distribution Chromium executable on Linux platforms where
/// the engine launches distribution Chromium instead of Chrome for Testing
/// (`aarch64` and true musl hosts). Returns `None` on platforms with a pinned
/// Chrome for Testing build (including static musl builds running on a glibc
/// x86-64 host, matching `goodfetch-engine/src/browser_cache/platform.rs`).
fn distribution_chromium_executable() -> Option<PathBuf> {
    if platform_folder().is_some() {
        return None;
    }
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_env = "musl")))]
    {
        let paths: Vec<&Path> = DISTRIBUTION_CHROMIUM_CANDIDATES
            .iter()
            .map(Path::new)
            .collect();
        distribution_chromium_executable_in(&paths)
    }
    #[cfg(not(all(target_os = "linux", any(target_arch = "aarch64", target_env = "musl"))))]
    {
        None
    }
}

/// Where a Linux host keeps `ldd`, which names its C library (mirrors
/// `goodfetch-engine/src/browser_cache/platform.rs`).
#[cfg(all(target_os = "linux", target_env = "musl"))]
const LDD: &str = "/usr/bin/ldd";

/// Maximum bytes of `/usr/bin/ldd` read to detect glibc vs musl.
#[cfg(all(target_os = "linux", target_env = "musl"))]
const LDD_READ_LIMIT: u64 = 64 * 1024;

/// Whether `/usr/bin/ldd`'s contents identify a glibc Linux host rather than
/// a musl host (mirrors `goodfetch-engine/src/browser_cache/platform.rs`'s
/// `linux_os`).
#[cfg(any(all(target_os = "linux", target_env = "musl"), test))]
fn linux_host_is_glibc_from_ldd(ldd: Option<&[u8]>) -> bool {
    let names =
        |word: &[u8]| ldd.is_some_and(|text| text.windows(word.len()).any(|window| window == word));
    names(b"GNU C Library") && !names(b"musl")
}

#[cfg(all(target_os = "linux", target_env = "musl"))]
fn host_ldd() -> Option<Vec<u8>> {
    use std::io::Read as _;

    let mut text = Vec::new();
    fs::File::open(LDD)
        .ok()?
        .take(LDD_READ_LIMIT)
        .read_to_end(&mut text)
        .ok()?;
    Some(text)
}

#[cfg(all(target_os = "linux", target_env = "musl"))]
static MUSL_HOST_IS_GLIBC: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| linux_host_is_glibc_from_ldd(host_ldd().as_deref()));

#[cfg(target_os = "linux")]
fn linux_host_is_glibc() -> bool {
    #[cfg(target_env = "musl")]
    {
        *MUSL_HOST_IS_GLIBC
    }
    #[cfg(target_env = "gnu")]
    {
        true
    }
    #[cfg(not(any(target_env = "gnu", target_env = "musl")))]
    {
        false
    }
}

#[cfg(not(target_os = "linux"))]
const fn linux_host_is_glibc() -> bool {
    false
}

/// Chrome for Testing platform folder on `x86_64` Linux given the host's C
/// library: static musl builds on glibc hosts use Chrome for Testing, while
/// true musl hosts (such as Alpine) have no Chrome for Testing build.
#[cfg(any(all(target_os = "linux", target_arch = "x86_64"), test))]
const fn linux_x64_platform_folder(host_is_glibc: bool) -> Option<&'static str> {
    if host_is_glibc {
        Some("chrome-linux64")
    } else {
        None
    }
}

/// The folder Chrome for Testing's archive unpacks to on this platform.
fn platform_folder() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("chrome-mac-arm64")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("chrome-mac-x64")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("chrome-win64")
    } else {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            linux_x64_platform_folder(linux_host_is_glibc())
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            None
        }
    }
}

/// Playwright's folder of browsers: `PLAYWRIGHT_BROWSERS_PATH`, else its
/// default under the user's folders.
fn playwright_browsers(variables: &Variables) -> Option<PathBuf> {
    if let Some(path) = variables.get(PLAYWRIGHT_BROWSERS_VARIABLE) {
        return Some(PathBuf::from(path));
    }
    if cfg!(target_os = "windows") {
        return variables
            .get("LOCALAPPDATA")
            .map(|folder| Path::new(folder).join("ms-playwright"));
    }
    let home = Path::new(variables.get("HOME")?);
    Some(if cfg!(target_os = "macos") {
        home.join("Library/Caches/ms-playwright")
    } else {
        home.join(".cache/ms-playwright")
    })
}

/// A Browser cache in `env`'s folder holding the pinned Chrome for Testing
/// build, writable by the engine; its root, which the test passes as
/// `GOODFETCH_BROWSERS_PATH`. Called again in the same folder, as a test
/// that starts several Runs does, it lays out only the build's files that
/// are missing and leaves the others in place, since a browser started
/// from them may still run them (fix-queue 106).
///
/// # Errors
///
/// When Playwright has not installed the build, the platform has none, or
/// the folder cannot be written.
pub fn browser_cache(env: &TestEnv) -> Result<PathBuf, BrowserCacheError> {
    chrome_for_testing_at(env.folder().join("browsers"), tests_folder(env))
}

/// The folder `env`'s folder is in, where the tests' folders go, and the
/// build's copy their caches link.
fn tests_folder(env: &TestEnv) -> &Path {
    env.folder().parent().unwrap_or(env.folder())
}

/// The Browser cache's folder in a Goodfetch home, where an engine started
/// without `GOODFETCH_BROWSERS_PATH` keeps its Browser cache (ADR 0098).
const HOME_BROWSERS: &str = "browsers";

/// [`browser_cache`]'s build laid out in `env`'s Goodfetch home, in the
/// Browser cache an engine started without `GOODFETCH_BROWSERS_PATH` uses,
/// so the test passes no variable: for a test that searches every file of
/// the home, such as the reset gate (ADR 0001), whose search must take in
/// the cache as a person's home holds it. Its root.
///
/// # Errors
///
/// As [`browser_cache`].
pub fn browser_cache_in_home(env: &TestEnv) -> Result<PathBuf, BrowserCacheError> {
    chrome_for_testing_at(env.home().join(HOME_BROWSERS), tests_folder(env))
}

/// The folder of the Browser cache at `cache` where [`browser_cache`] lays
/// out the pinned Chrome for Testing build's files, Playwright's own: a
/// test that searches its folder for what the engine wrote may leave them
/// out, since no engine writes there, and the cache's own records beside
/// them stay searched.
pub fn chrome_for_testing_files(cache: &Path) -> PathBuf {
    chrome_for_testing_entry(cache).join("files")
}

/// The executable of the pinned build in the Browser cache at `cache`, for a
/// test that starts a browser of its own.
pub fn chrome_for_testing(cache: &Path) -> PathBuf {
    let linked = cache.join(INSTALLED_BROWSER_LINK);
    if linked.is_file() {
        return linked;
    }
    if platform_folder().is_none()
        && let Some(distro) = distribution_chromium_executable()
    {
        return distro;
    }
    let files = chrome_for_testing_files(cache);
    if cfg!(target_os = "linux") {
        return files.join("chrome-linux64").join("chrome");
    }
    if cfg!(target_os = "windows") {
        return files.join("chrome-win64").join("chrome.exe");
    }
    let platform = if cfg!(target_arch = "aarch64") {
        "chrome-mac-arm64"
    } else {
        "chrome-mac-x64"
    };
    files
        .join(platform)
        .join("Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing")
}

/// Resolves the headless Chromium executable from `cache`, falling back to
/// the opt-in distribution Chromium link or system distribution Chromium on
/// platforms without a pinned Chrome for Testing build.
fn resolve_headless_executable(cache: &Path) -> Option<PathBuf> {
    let linked = cache.join(INSTALLED_BROWSER_LINK);
    if linked.is_file() {
        return Some(linked);
    }
    if platform_folder().is_some() {
        return Some(chrome_headless(cache));
    }
    distribution_chromium_executable()
}

/// Starts the pinned build of the Browser cache at `cache` headless, as
/// [`chrome_headless`] picks it, to load `url` once, print the page's DOM
/// once loaded, its scripts run (`--dump-dom`), and exit: a stock launch
/// but for `switches`, for a test of what a site sees of the pinned
/// browser. `host` resolves to `address`, and no certificate is checked,
/// which changes nothing the ClientHello sends, so a site of the Proving
/// ground is reached over TLS. Each call takes a profile of its own in
/// `env`'s folder, so several may run at once.
///
/// # Errors
///
/// When the browser cannot start.
pub fn chrome_for_testing_dumping_dom(
    env: &TestEnv,
    cache: &Path,
    (host, address): (&str, IpAddr),
    switches: &[&str],
    url: &str,
) -> io::Result<Process> {
    let executable = resolve_headless_executable(cache).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            BrowserCacheError::NoBuild.to_string(),
        )
    })?;
    let profile = env.folder().join(env.unique_name("chrome-profile"));
    seed_quiet_profile_preferences(&profile)?;
    let mut command = env.process_command(executable);
    command.args(dumping_dom_switches(
        std::env::consts::OS,
        (host, address),
        switches,
    ));
    command.arg(format!("--user-data-dir={}", profile.display()));
    command.args(["--dump-dom", url]);
    env.spawn(&mut command)
}

/// A browser of the pinned build that a test drives over CDP itself.
pub struct DebuggedBrowser {
    /// Its process.
    pub process: Process,
    /// The loopback port it listens for CDP on.
    pub port: u16,
    /// Its browser target's WebSocket URL on that port.
    pub url: String,
}

/// Starts the pinned build of the Browser cache at `cache` headless, as
/// [`chrome_headless`] picks it, on the profile at `profile`, with
/// `switches` beside a stock headless launch's, listening for CDP on a
/// loopback port it picks and reports; it opens `about:blank` and writes
/// nothing to the test's output.
///
/// # Errors
///
/// When the browser cannot start.
///
/// # Panics
///
/// When it reports no port within its deadline.
pub fn chrome_for_testing_debugged(
    env: &TestEnv,
    cache: &Path,
    profile: &Path,
    switches: impl IntoIterator<Item: AsRef<OsStr>>,
) -> io::Result<DebuggedBrowser> {
    let executable = resolve_headless_executable(cache).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            BrowserCacheError::NoBuild.to_string(),
        )
    })?;
    seed_quiet_profile_preferences(profile)?;
    let mut command = env.process_command(executable);
    command
        .args(debugged_switches(std::env::consts::OS, switches))
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("about:blank")
        .stderr(Stdio::null());
    let process = env.spawn(&mut command)?;
    let port = reported_debugging_port(profile);
    let reported = fs::read_to_string(profile.join("DevToolsActivePort"))?;
    let path = reported.lines().nth(1).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the browser reported no path on its port's second line",
        )
    })?;
    Ok(DebuggedBrowser {
        process,
        port,
        url: format!("ws://127.0.0.1:{port}{path}"),
    })
}

/// Chromium flags silencing background vendor traffic (ADR 0043) shared by
/// test-launched browsers. Keeps `--disable-field-trial-config` separate so
/// [`chrome_for_testing_dumping_dom`] preserves Chrome's stock field-trial TLS
/// extension (`0x12e0`) asserted by fingerprint tests.
const BACKGROUND_TRAFFIC_FLAGS: &[&str] = &[
    "--disable-background-networking",
    "--disable-component-update",
    "--disable-breakpad",
    "--disable-sync",
    "--disable-client-side-phishing-detection",
    "--metrics-recording-only",
    "--disable-component-extensions-with-background-pages",
    "--disable-default-apps",
    "--no-service-autorun",
    "--gaia-url=https://gaia.invalid",
    "--component-updater=url-source=https://components.invalid",
];

/// Chromium features disabled to silence startup and form-autofill vendor
/// traffic on test-launched browsers.
const BACKGROUND_TRAFFIC_DISABLED_FEATURES: &[&str] = &[
    "OptimizationHints",
    "NetworkTimeServiceQuerying",
    "Translate",
    "MediaRouter",
    "AimEnabled",
    "PreconnectToSearch",
    "AutofillServerCommunication",
];

/// Windows-only Chromium features disabled for [`chrome_for_testing_dumping_dom`].
///
/// `dumping_dom` omits `--disable-field-trial-config` so stock TLS field trials
/// (extension `0x12e0`) stay intact; on Chrome 159 Windows, field-trial config
/// enables `NetworkServiceSandbox` (disabled by default in
/// `sandbox/policy/features.cc`), which crashes `network_service_instance_impl.cc`
/// under elevated `runneradmin` + non-ASCII temp profiles and leaves `--dump-dom`
/// with `net::ERR_ABORTED` and empty DOM.
const WINDOWS_DUMPING_DOM_DISABLED_FEATURES: &[&str] = &[
    "NetworkServiceSandbox",
    "BrokerFileOperationsOnDiskCacheInNetworkService",
    "AutoDeElevate",
    "TcpPortRandomizationWin",
];

/// Windows-only Chromium features disabled for [`chrome_for_testing_debugged`].
const WINDOWS_DEBUGGED_DISABLED_FEATURES: &[&str] = &[
    "NetworkServiceSandbox",
    "AutoDeElevate",
    "TcpPortRandomizationWin",
];

/// Field-trial switch applied to non-fingerprint test browsers
/// ([`chrome_for_testing_debugged`] and [`chromium_background_traffic_switches`]).
const DISABLE_FIELD_TRIAL_CONFIG: &str = "--disable-field-trial-config";

/// Host resolver rule that fails `.invalid` vendor sinkholes without DNS.
const INVALID_HOST_RESOLVER_RULE: &str = "MAP *.invalid ~NOTFOUND";

/// Switches silencing Chromium background traffic for direct test-launched
/// browsers (includes `--disable-field-trial-config`, a single merged
/// `--disable-features=...`, and `--host-resolver-rules=MAP *.invalid ~NOTFOUND`).
#[must_use]
pub fn chromium_background_traffic_switches() -> Vec<String> {
    let mut args: Vec<String> = BACKGROUND_TRAFFIC_FLAGS
        .iter()
        .map(|flag| (*flag).to_owned())
        .collect();
    args.push(DISABLE_FIELD_TRIAL_CONFIG.to_owned());
    args.push(format!(
        "--disable-features={}",
        BACKGROUND_TRAFFIC_DISABLED_FEATURES.join(",")
    ));
    args.push(format!(
        "--host-resolver-rules={INVALID_HOST_RESOLVER_RULE}"
    ));
    args
}

fn push_unique_string(values: &mut Vec<String>, candidate: &str) {
    if !values.iter().any(|existing| existing == candidate) {
        values.push(candidate.to_owned());
    }
}

fn push_unique_os(values: &mut Vec<OsString>, candidate: &OsStr) {
    if !values.iter().any(|existing| existing == candidate) {
        values.push(candidate.to_owned());
    }
}

fn host_resolver_mapping(host: &str, address: IpAddr) -> String {
    match address {
        IpAddr::V4(address) => format!("MAP {host} {address}"),
        IpAddr::V6(address) => format!("MAP {host} [{address}]"),
    }
}

/// Merges `{"alternate_error_pages":{"enabled":false}}` into `profile`'s
/// `Default/Preferences` file so Chromium's `CaptivePortalService` does not
/// probe `http://connectivitycheck.gstatic.com/generate_204` on TLS errors
/// (ADR 0043). Preserves any existing preferences when the file is a valid
/// JSON object, and resets invalid JSON as Chromium itself would.
fn seed_quiet_profile_preferences(profile: &Path) -> io::Result<()> {
    let default_dir = profile.join("Default");
    fs::create_dir_all(&default_dir)?;
    let path = default_dir.join("Preferences");
    let existing = match fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    let mut preferences = existing
        .as_deref()
        .and_then(|text| {
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(text).ok()
        })
        .unwrap_or_default();
    let entry = preferences
        .entry("alternate_error_pages")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    if !entry.is_object() {
        *entry = serde_json::Value::Object(serde_json::Map::new());
    }
    if let Some(section) = entry.as_object_mut() {
        section.insert("enabled".to_owned(), serde_json::Value::Bool(false));
    }
    fs::write(path, serde_json::Value::Object(preferences).to_string())
}

/// Builds a Chromium switch vector with background traffic off, merging every
/// `--disable-features=` and `--host-resolver-rules=` occurrence into a single
/// argument each (Chromium honors only the last occurrence of each switch).
fn build_chromium_switches(
    base_flags: &[&str],
    platform_flags: &[&str],
    platform_disabled_features: &[&str],
    disable_field_trials: bool,
    initial_host_rules: &[String],
    caller_switches: impl IntoIterator<Item: AsRef<OsStr>>,
) -> Vec<OsString> {
    let mut args = Vec::new();
    let mut disabled_features: Vec<String> = BACKGROUND_TRAFFIC_DISABLED_FEATURES
        .iter()
        .map(|feature| (*feature).to_owned())
        .collect();
    for feature in platform_disabled_features {
        push_unique_string(&mut disabled_features, feature);
    }
    let mut host_resolver_rules: Vec<String> = initial_host_rules.to_vec();

    for flag in base_flags
        .iter()
        .chain(platform_flags)
        .chain(BACKGROUND_TRAFFIC_FLAGS)
    {
        push_unique_os(&mut args, OsStr::new(flag));
    }
    if disable_field_trials {
        push_unique_os(&mut args, OsStr::new(DISABLE_FIELD_TRIAL_CONFIG));
    }

    for switch in caller_switches {
        let os = switch.as_ref();
        if let Some(text) = os.to_str() {
            if let Some(features) = text.strip_prefix("--disable-features=") {
                for feature in features.split(',').map(str::trim).filter(|f| !f.is_empty()) {
                    push_unique_string(&mut disabled_features, feature);
                }
                continue;
            }
            if let Some(rules) = text.strip_prefix("--host-resolver-rules=") {
                for rule in rules.split(',').map(str::trim).filter(|r| !r.is_empty()) {
                    push_unique_string(&mut host_resolver_rules, rule);
                }
                continue;
            }
        }
        push_unique_os(&mut args, os);
    }

    push_unique_string(&mut host_resolver_rules, INVALID_HOST_RESOLVER_RULE);
    args.push(OsString::from(format!(
        "--disable-features={}",
        disabled_features.join(",")
    )));
    args.push(OsString::from(format!(
        "--host-resolver-rules={}",
        host_resolver_rules.join(", ")
    )));
    args
}

fn dumping_dom_switches(
    target_os: &str,
    (host, address): (&str, IpAddr),
    caller_switches: &[&str],
) -> Vec<OsString> {
    build_chromium_switches(
        &[
            "--headless",
            "--no-first-run",
            "--no-default-browser-check",
            "--password-store=basic",
            "--use-mock-keychain",
            "--ignore-certificate-errors",
        ],
        dumping_dom_platform_switches(target_os),
        dumping_dom_platform_disabled_features(target_os),
        false,
        &[host_resolver_mapping(host, address)],
        caller_switches,
    )
}

fn debugged_switches(
    target_os: &str,
    caller_switches: impl IntoIterator<Item: AsRef<OsStr>>,
) -> Vec<OsString> {
    build_chromium_switches(
        &[
            "--headless",
            "--no-first-run",
            "--use-mock-keychain",
            "--password-store=basic",
            "--remote-debugging-port=0",
        ],
        debugged_platform_switches(target_os),
        debugged_platform_disabled_features(target_os),
        true,
        &[],
        caller_switches,
    )
}

/// Platform-specific Chromium switches added to [`chrome_for_testing_dumping_dom`].
///
/// - On macOS: `--test-type` skips the Chrome 159 `shutdown_watchdog_mac.cc`
///   teardown crash (`crbug.com/510716234`), and `--disable-gpu` avoids
///   Dawn/Metal `[Device] is lost` GPU-process crashes (exit status `8704`).
/// - On Windows: `--disable-gpu` avoids `GPUPersistentCache\DawnGraphiteCache`
///   sharing-violation (`0x20`) failures during headless DOM dumps that only
///   test TLS/DOM/fonts.
fn dumping_dom_platform_switches(target_os: &str) -> &'static [&'static str] {
    match target_os {
        "macos" => &["--test-type", "--disable-gpu"],
        "windows" => &["--disable-gpu"],
        _ => &[],
    }
}

/// Platform-specific Chromium disabled features added to
/// [`chrome_for_testing_dumping_dom`].
fn dumping_dom_platform_disabled_features(target_os: &str) -> &'static [&'static str] {
    if target_os == "windows" {
        WINDOWS_DUMPING_DOM_DISABLED_FEATURES
    } else {
        &[]
    }
}

/// Platform-specific Chromium switches added to [`chrome_for_testing_debugged`].
///
/// On macOS, `--test-type` skips the Chrome 159 `shutdown_watchdog_mac.cc`
/// teardown crash (`crbug.com/510716234`) while leaving GPU/WebGL/WebGPU
/// enabled for CDP probe tests (`chromium_probe_pages`).
fn debugged_platform_switches(target_os: &str) -> &'static [&'static str] {
    if target_os == "macos" {
        &["--test-type"]
    } else {
        &[]
    }
}

/// Platform-specific Chromium disabled features added to
/// [`chrome_for_testing_debugged`].
fn debugged_platform_disabled_features(target_os: &str) -> &'static [&'static str] {
    if target_os == "windows" {
        WINDOWS_DEBUGGED_DISABLED_FEATURES
    } else {
        &[]
    }
}

/// How long a test's own browser has to report its debugging port.
const PORT_DEADLINE: Duration = Duration::from_secs(30);

/// The port a browser launched with `--remote-debugging-port=0` on
/// `profile` reports in its `DevToolsActivePort` file.
///
/// # Panics
///
/// When it reports none within its deadline.
pub fn reported_debugging_port(profile: &Path) -> u16 {
    let file = profile.join("DevToolsActivePort");
    let started = Instant::now();
    loop {
        if let Some(port) = std::fs::read_to_string(&file)
            .ok()
            .and_then(|text| text.lines().next()?.parse().ok())
        {
            return port;
        }
        assert!(
            started.elapsed() < PORT_DEADLINE,
            "{} reported no port",
            file.display()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The executable of the headless shell in the Browser cache at `cache`,
/// which [`browser_cache_with_headless_shell`] lays out.
pub fn chrome_headless_shell(cache: &Path) -> PathBuf {
    let files = entry(cache, CHROME_HEADLESS_SHELL).join("files");
    if cfg!(target_os = "windows") {
        return files
            .join("chrome-headless-shell-win64")
            .join("chrome-headless-shell.exe");
    }
    let platform = shell_platform_folder().unwrap_or_default();
    files.join(platform).join(CHROME_HEADLESS_SHELL)
}

/// The executable a test starts headless itself from the Browser cache at
/// `cache`: the pinned build's, or, where the tests run with no GUI
/// session ([`Variables::no_gui_session`]), where the full build cannot
/// start headless, the headless shell of the same release, which
/// [`browser_cache`] then lays out too (#3224).
pub fn chrome_headless(cache: &Path) -> PathBuf {
    let linked = cache.join(INSTALLED_BROWSER_LINK);
    if linked.is_file() {
        return linked;
    }
    if Variables::from_process().no_gui_session() {
        chrome_headless_shell(cache)
    } else {
        chrome_for_testing(cache)
    }
}

/// Whether a test that needs the full build with a window, or a `stealth`
/// Session, which launches its own build, skips here: where the tests run
/// with no GUI session, as the Release suite's macOS cells do (#3224),
/// saying so with `reason` on stderr. Asked before the test's [`TestEnv`],
/// so a skipped test leaves no exercise record.
pub fn skipped_without_gui_session(reason: &str) -> bool {
    if !Variables::from_process().no_gui_session() {
        return false;
    }
    #[expect(
        clippy::print_stderr,
        reason = "a skipped test says why in its own output, which the test harness keeps"
    )]
    {
        eprintln!("skipped with no GUI session: {reason}");
    }
    true
}

/// [`browser_cache`], holding also the headless shell of the pinned
/// release, laid out as a prepared copy holds it from Playwright's own
/// (`pnpm exec playwright install chromium` installs both), for a test of
/// `browser.headless_shell` (#3224).
///
/// # Errors
///
/// [`browser_cache`]'s, and [`BrowserCacheError::NotInstalled`] when
/// Playwright has not installed the shell.
pub fn browser_cache_with_headless_shell(env: &TestEnv) -> Result<PathBuf, BrowserCacheError> {
    let root = browser_cache(env)?;
    headless_shell_at(&root, tests_folder(env))?;
    Ok(root)
}

/// The pinned Chrome for Testing build's entry in the Browser cache at
/// `cache`.
fn chrome_for_testing_entry(cache: &Path) -> PathBuf {
    entry(cache, CHROME_FOR_TESTING)
}

/// The entry of the pinned release's build `name` in the Browser cache at
/// `cache`.
fn entry(cache: &Path, name: &str) -> PathBuf {
    cache
        .join("browser")
        .join(name)
        .join(CHROME_FOR_TESTING_BUILD)
}

/// A Browser cache at `root` holding the pinned Chrome for Testing build,
/// as [`browser_cache`] describes it, its files linked from Playwright's or
/// from the build's copy in `tests_folder`, and its headless shell too
/// where the tests run with no GUI session; `root`. On Linux `arm64` and
/// `musl` hosts where Chrome for Testing has no build (or Playwright's build
/// is absent) and the distribution's Chromium is installed, creates `root`
/// and links `<root>/chromium` to distribution Chromium so engine callers
/// opt in to it while empty explicit `GOODFETCH_BROWSERS_PATH` directories
/// remain isolated (`goodfetch-engine/src/browser_cache/platform.rs`).
fn chrome_for_testing_at(root: PathBuf, tests_folder: &Path) -> Result<PathBuf, BrowserCacheError> {
    let variables = Variables::from_process();
    chrome_for_testing_at_with(
        root,
        tests_folder,
        &variables,
        platform_folder(),
        distribution_chromium_executable().as_deref(),
    )
}

fn link_installed_browser(root: &Path, distro: &Path) -> io::Result<()> {
    fs::create_dir_all(root)?;
    let link = root.join(INSTALLED_BROWSER_LINK);
    if fs::symlink_metadata(&link).is_err() {
        symlink(distro, &link)?;
    }
    Ok(())
}

fn chrome_for_testing_at_with(
    root: PathBuf,
    tests_folder: &Path,
    variables: &Variables,
    platform: Option<&str>,
    distribution_chromium: Option<&Path>,
) -> Result<PathBuf, BrowserCacheError> {
    let Some(platform) = platform else {
        if let Some(distro) = distribution_chromium {
            link_installed_browser(&root, distro)?;
            return Ok(root);
        }
        return Err(BrowserCacheError::NoBuild);
    };
    let source = playwright_browsers(variables)
        .unwrap_or_default()
        .join(format!("chromium-{PLAYWRIGHT_REVISION}"))
        .join(platform);
    if !source.is_dir()
        && let Some(distro) = distribution_chromium
    {
        link_installed_browser(&root, distro)?;
        return Ok(root);
    }
    lay_out_entry(&root, tests_folder, CHROME_FOR_TESTING, &source, platform)?;
    if variables.no_gui_session() {
        headless_shell_at(&root, tests_folder)?;
    }
    Ok(root)
}

/// The headless shell of the pinned release in the Browser cache at
/// `root`, linked as [`chrome_for_testing_at`] links the full build.
fn headless_shell_at(root: &Path, tests_folder: &Path) -> Result<(), BrowserCacheError> {
    let platform = shell_platform_folder().ok_or(BrowserCacheError::NoBuild)?;
    let source = playwright_browsers(&Variables::from_process())
        .unwrap_or_default()
        .join(format!("chromium_headless_shell-{PLAYWRIGHT_REVISION}"))
        .join(&platform);
    lay_out_entry(
        root,
        tests_folder,
        CHROME_HEADLESS_SHELL,
        &source,
        &platform,
    )
}

/// The entry of the pinned release's build `name` in the Browser cache at
/// `root`, its files at `files/<platform>` linked from Playwright's at
/// `source` or from their copy in `tests_folder`, with its lock and its
/// `entry.json`.
fn lay_out_entry(
    root: &Path,
    tests_folder: &Path,
    name: &str,
    source: &Path,
    platform: &str,
) -> Result<(), BrowserCacheError> {
    if !source.is_dir() {
        return Err(BrowserCacheError::NotInstalled(source.to_owned()));
    }
    let entry = entry(root, name);
    let build = linkable_build(source, tests_folder, platform)?;
    link_tree(&build, &entry.join("files").join(platform))?;
    fs::write(entry.join("lock"), "")?;
    let installed = serde_json::json!({
        "format_version": "0.1",
        "artifact": {
            "kind": "browser",
            "name": name,
            "build": CHROME_FOR_TESTING_BUILD,
        },
        "digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        "installed_at": START_TIME,
        "used_at": START_TIME,
    });
    fs::write(entry.join("entry.json"), installed.to_string())?;
    Ok(())
}

/// Lightpanda release executable for a given target OS, architecture, and
/// whether a Linux host provides glibc (covering static musl binaries running
/// on glibc hosts as well as native gnu builds).
fn lightpanda_asset_for(os: &str, arch: &str, linux_glibc: bool) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("lightpanda-aarch64-macos"),
        ("macos", "x86_64") => Some("lightpanda-x86_64-macos"),
        ("linux", "x86_64") if linux_glibc => Some("lightpanda-x86_64-linux"),
        ("linux", "aarch64") if linux_glibc => Some("lightpanda-aarch64-linux"),
        _ => None,
    }
}

/// The name of Lightpanda's release executable for this platform.
fn lightpanda_asset() -> Option<&'static str> {
    lightpanda_asset_for(
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg!(target_env = "gnu") || linux_host_is_glibc(),
    )
}

/// The tests' copy of the Lightpanda build Foxhound pins for this
/// platform, which `ci/lightpanda-fetch.sh` downloads: its release
/// executable, named as the release names it.
///
/// # Errors
///
/// [`BrowserCacheError::NoBuild`] on a platform Lightpanda builds nothing
/// for, [`BrowserCacheError::LightpandaNotFetched`] when the copy is
/// missing.
pub fn lightpanda_copy() -> Result<PathBuf, BrowserCacheError> {
    let asset = lightpanda_asset().ok_or(BrowserCacheError::NoBuild)?;
    let source = downloads(LIGHTPANDA_DOWNLOADS_VARIABLE, "lightpanda")
        .join(LIGHTPANDA_BUILD)
        .join(asset);
    if source.is_file() {
        Ok(source)
    } else {
        Err(BrowserCacheError::LightpandaNotFetched(source))
    }
}

/// The folder a `ci/*-fetch.sh` script downloads the tests' copy of a
/// pinned build into: the one `variable` names, else
/// `~/.cache/goodfetch/<name>`.
pub(crate) fn downloads(variable: &str, name: &str) -> PathBuf {
    let variables = Variables::from_process();
    variables
        .get(variable)
        .map(PathBuf::from)
        .or_else(|| {
            variables
                .get("HOME")
                .map(|home| Path::new(home).join(".cache/goodfetch").join(name))
        })
        .unwrap_or_default()
}

/// The path of the pinned Chrome for Testing build's archive for this
/// platform below Chrome for Testing's storage, or a mirror of it:
/// `<build>/<platform>/chrome-<platform>.zip`.
fn chrome_for_testing_archive() -> Option<String> {
    let folder = platform_folder()?;
    let platform = folder.strip_prefix("chrome-")?;
    Some(format!(
        "{CHROME_FOR_TESTING_BUILD}/{platform}/{folder}.zip"
    ))
}

/// The folder in `env`'s folder that the Proving ground's
/// `browser-builds.test` serves for an engine's first use (#3100): the
/// pinned Chrome for Testing build's archive at its path below Chrome for
/// Testing's storage, a link to the tests' copy that
/// `ci/chrome-for-testing-fetch.sh` downloads, so a test that downloads
/// the build reaches no one's storage but the Proving ground's. Its root,
/// which the test hands `ProvingGround::start_serving_builds`.
///
/// # Errors
///
/// [`BrowserCacheError::NoBuild`] on a platform Chrome for Testing builds
/// nothing for, [`BrowserCacheError::ChromeForTestingNotFetched`] when
/// the tests' copy is missing, and [`BrowserCacheError::Io`] when the
/// folder cannot be written.
pub fn browser_builds(env: &TestEnv) -> Result<PathBuf, BrowserCacheError> {
    let archive = chrome_for_testing_archive().ok_or(BrowserCacheError::NoBuild)?;
    let source =
        downloads(CHROME_FOR_TESTING_DOWNLOADS_VARIABLE, CHROME_FOR_TESTING).join(&archive);
    if !source.is_file() {
        return Err(BrowserCacheError::ChromeForTestingNotFetched(source));
    }
    let root = env.folder().join("browser-builds");
    let target = root.join(&archive);
    if let Some(folder) = target.parent() {
        fs::create_dir_all(folder)?;
    }
    if fs::symlink_metadata(&target).is_err() {
        symlink(&source, &target)?;
    }
    Ok(root)
}

/// How a served browser download setup (`Browser::Downloaded` or
/// `--browser-download=served`) supplies a browser to an engine.
#[derive(Debug, PartialEq, Eq)]
pub enum ServedBrowserSetup {
    /// `browser-builds.test` serves `builds`, and `GOODFETCH_BROWSERS_PATH`
    /// points at the empty Browser cache at `cache`.
    ServeBuilds {
        /// The folder `ProvingGround::start_serving_builds` serves.
        builds: PathBuf,
        /// The empty Browser cache `GOODFETCH_BROWSERS_PATH` points at.
        cache: PathBuf,
    },
    /// Chrome for Testing has no build for this platform (Linux `aarch64` or
    /// musl); `cache` holds the opt-in distribution Chromium link and
    /// `GOODFETCH_BROWSERS_PATH` points at it.
    DistributionChromium {
        /// The Browser cache holding the distribution Chromium link.
        cache: PathBuf,
    },
}

/// Prepares `env` for a test whose engine starts with a served browser
/// download (`Browser::Downloaded` or `--browser-download=served`).
///
/// When [`browser_builds`] lays out the pinned Chrome for Testing archive, sets
/// up an empty Browser cache (`GOODFETCH_BROWSERS_PATH`) and returns
/// [`ServedBrowserSetup::ServeBuilds`]. When [`browser_builds`] reports
/// [`BrowserCacheError::NoBuild`] and distribution Chromium is installed on
/// this platform, lays out the opt-in distribution Chromium link in
/// [`browser_cache`] and points `GOODFETCH_BROWSERS_PATH` at it, returning
/// [`ServedBrowserSetup::DistributionChromium`]. Any other error—including
/// [`BrowserCacheError::ChromeForTestingNotFetched`]—propagates unchanged.
///
/// # Errors
///
/// [`BrowserCacheError::ChromeForTestingNotFetched`] when the platform has a
/// Chrome for Testing build whose archive has not been fetched,
/// [`BrowserCacheError::NoBuild`] when neither Chrome for Testing nor
/// distribution Chromium is available, or [`BrowserCacheError::Io`] on
/// filesystem failures.
pub fn prepare_served_browser_download(
    env: TestEnv,
) -> Result<(TestEnv, ServedBrowserSetup), BrowserCacheError> {
    let builds = browser_builds(&env);
    let distro = matches!(builds, Err(BrowserCacheError::NoBuild))
        .then(distribution_chromium_executable)
        .flatten();
    prepare_served_browser_download_with(env, builds, distro.as_deref())
}

fn prepare_served_browser_download_with(
    env: TestEnv,
    builds: Result<PathBuf, BrowserCacheError>,
    distribution_chromium: Option<&Path>,
) -> Result<(TestEnv, ServedBrowserSetup), BrowserCacheError> {
    match builds {
        Ok(builds) => {
            let (env, cache) = empty_browser_cache(env)?;
            Ok((env, ServedBrowserSetup::ServeBuilds { builds, cache }))
        }
        Err(BrowserCacheError::NoBuild) => {
            let Some(distro) = distribution_chromium else {
                return Err(BrowserCacheError::NoBuild);
            };
            let cache = chrome_for_testing_at_with(
                env.folder().join("browsers"),
                tests_folder(&env),
                &Variables::default(),
                None,
                Some(distro),
            )?;
            let env = env.with_variable(BROWSERS_PATH_VARIABLE, &cache.to_string_lossy());
            Ok((env, ServedBrowserSetup::DistributionChromium { cache }))
        }
        Err(error) => Err(error),
    }
}
/// read-only image's is (#3100): its folder's mode is `0o555` until the
/// value is dropped, when it is writable again, so a test's folder holds
/// no folder its removal cannot remove into.
#[cfg(unix)]
pub struct ReadOnlyBrowserCache {
    root: PathBuf,
}

#[cfg(unix)]
impl ReadOnlyBrowserCache {
    /// Makes the cache at `root` read-only.
    ///
    /// # Errors
    ///
    /// When its mode cannot be changed.
    pub fn new(root: &Path) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(root, fs::Permissions::from_mode(0o555))?;
        Ok(Self {
            root: root.to_owned(),
        })
    }
}

#[cfg(unix)]
impl Drop for ReadOnlyBrowserCache {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        // A mode left read-only only fails the folder's removal, which
        // names it.
        let _ = fs::set_permissions(&self.root, fs::Permissions::from_mode(0o755));
    }
}

/// An empty Browser cache in `env`'s folder, which the engines `env`
/// starts are pointed at with `GOODFETCH_BROWSERS_PATH`: where an
/// engine's first use downloads the pinned build (#3100). The test's
/// environment, and the cache's root.
///
/// # Errors
///
/// When the folder cannot be made.
pub fn empty_browser_cache(env: TestEnv) -> Result<(TestEnv, PathBuf), BrowserCacheError> {
    let cache = env.folder().join("browsers");
    fs::create_dir_all(&cache)?;
    let env = env.with_variable(BROWSERS_PATH_VARIABLE, &cache.to_string_lossy());
    Ok((env, cache))
}

/// [`browser_cache`], holding also the Lightpanda build Foxhound pins for
/// the light-browser tier (ADR 0020), laid out as a prepared copy holds
/// it from the tests' own copy, which `ci/lightpanda-fetch.sh` downloads,
/// so no test downloads it either. Called again in the same folder, it
/// leaves an executable already laid out in place, as [`browser_cache`]
/// does.
///
/// # Errors
///
/// [`browser_cache`]'s, and [`BrowserCacheError::LightpandaNotFetched`]
/// when the tests' copy is missing.
pub fn browser_cache_with_lightpanda(env: &TestEnv) -> Result<PathBuf, BrowserCacheError> {
    let source = lightpanda_copy()?;
    let asset = lightpanda_asset().ok_or(BrowserCacheError::NoBuild)?;
    let root = browser_cache(env)?;
    let entry = root
        .join("browser")
        .join("lightpanda")
        .join(LIGHTPANDA_BUILD);
    let files = entry.join("files");
    fs::create_dir_all(&files)?;
    link_file(&source, &files.join(asset))?;
    fs::write(entry.join("lock"), "")?;
    let installed = serde_json::json!({
        "format_version": "0.1",
        "artifact": {
            "kind": "browser",
            "name": "lightpanda",
            "build": LIGHTPANDA_BUILD,
        },
        "digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        "installed_at": START_TIME,
        "used_at": START_TIME,
    });
    fs::write(entry.join("entry.json"), installed.to_string())?;
    Ok(root)
}

/// The tree of the build at `source` that a cache in `tests_folder` can
/// hard-link: `source` itself when the system allows a link to its files
/// there, else the build's copy in `tests_folder`, as [`build_copy`] lays
/// it out.
fn linkable_build(source: &Path, tests_folder: &Path, platform: &str) -> io::Result<PathBuf> {
    if links_allowed(source, tests_folder)? {
        return Ok(source.to_owned());
    }
    build_copy(source, tests_folder, platform)
}

/// The copy of the build at `source` in `tests_folder`,
/// `goodfetch-chrome-for-testing-<build>-<platform>`: laid out by the first
/// test that needs it and kept for the others and for later runs. One test
/// at a time lays it out, under a lock beside it, so tests that start
/// together hold one copy, not one each; it is laid out in a folder of its
/// own and renamed in place once whole, so a test never links a part of one,
/// and a part left by a test killed while laying it out goes with the next
/// layout.
fn build_copy(source: &Path, tests_folder: &Path, platform: &str) -> io::Result<PathBuf> {
    let name = format!("goodfetch-chrome-for-testing-{CHROME_FOR_TESTING_BUILD}-{platform}");
    let copy = tests_folder.join(&name);
    if copy.is_dir() {
        return Ok(copy);
    }
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(tests_folder.join(format!("{name}.lock")))?;
    lock.lock()?;
    if copy.is_dir() {
        return Ok(copy);
    }
    let part = format!(".{name}-");
    for entry in fs::read_dir(tests_folder)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(&part) {
            match fs::remove_dir_all(entry.path()) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    let laying_out = create_tempdir_in(tests_folder, &part)?;
    let whole = laying_out.path().join(platform);
    link_tree(source, &whole)?;
    fs::rename(&whole, &copy)?;
    Ok(copy)
}

/// Transient Windows access/sharing errors (`ERROR_ACCESS_DENIED` = 5,
/// `ERROR_SHARING_VIOLATION` = 32) raised under parallel test pressure or
/// antivirus scanning in a shared temp directory.
#[cfg(windows)]
fn is_windows_transient_dir_error(error: &io::Error) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    error.kind() == io::ErrorKind::PermissionDenied
        || matches!(
            error.raw_os_error(),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
        )
}

/// Creates a temporary directory in `parent` with `prefix`, retrying transient
/// Windows `PermissionDenied` / sharing errors with bounded backoff.
#[cfg(windows)]
fn create_tempdir_in(parent: &Path, prefix: &str) -> io::Result<tempfile::TempDir> {
    const MAX_ATTEMPTS: usize = 20;

    let mut attempt = 0_usize;
    loop {
        match tempfile::Builder::new()
            .prefix(prefix)
            .rand_bytes(10)
            .tempdir_in(parent)
        {
            Ok(dir) => return Ok(dir),
            Err(error) if is_windows_transient_dir_error(&error) && attempt + 1 < MAX_ATTEMPTS => {
                attempt += 1;
                let delay_ms = 5_u64
                    .saturating_add(u64::try_from(attempt).unwrap_or(0) * 5)
                    .min(25);
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(not(windows))]
fn create_tempdir_in(parent: &Path, prefix: &str) -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new().prefix(prefix).tempdir_in(parent)
}

/// Whether `file` can be hard-linked into `tests_folder`: tried in a folder
/// of its own that goes with the answer.
fn file_link_allowed(file: &Path, tests_folder: &Path) -> io::Result<bool> {
    let prefix = format!(".goodfetch-link-probe-{}-", std::process::id());
    let probe = match create_tempdir_in(tests_folder, &prefix) {
        Ok(probe) => probe,
        #[cfg(windows)]
        Err(error) if is_windows_transient_dir_error(&error) => return Ok(false),
        Err(error) => return Err(error),
    };
    Ok(fs::hard_link(file, probe.path().join("file")).is_ok())
}

/// Whether a file of the tree at `source` can be hard-linked into
/// `tests_folder`: tried on its first file, in a folder of its own that
/// goes with the answer. A tree with no file has nothing to link.
fn links_allowed(source: &Path, tests_folder: &Path) -> io::Result<bool> {
    let Some(first) = first_file(source)? else {
        return Ok(true);
    };
    file_link_allowed(&first, tests_folder)
}

/// The first regular file of the tree at `folder`, in its folders' order.
fn first_file(folder: &Path) -> io::Result<Option<PathBuf>> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_file() {
            return Ok(Some(entry.path()));
        }
        if kind.is_dir()
            && let Some(file) = first_file(&entry.path())?
        {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

/// `source`'s tree at `target`: each file as [`link_file`] lays it out,
/// and each symbolic link the same link unless one is already there.
fn link_tree(source: &Path, target: &Path) -> io::Result<()> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = target.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            link_tree(&from, &to)?;
        } else if kind.is_symlink() {
            if fs::symlink_metadata(&to).is_err() {
                symlink(&fs::read_link(&from)?, &to)?;
            }
        } else {
            link_file(&from, &to)?;
        }
    }
    Ok(())
}

/// `source` at `target`: a hard link, or a copy across file systems. A
/// file already at `target`, laid out by an earlier call in the same
/// folder, stays as it is: a browser started from it may still run it,
/// and Linux refuses to open a running executable for writing
/// (`ETXTBSY`), while over a hard link a copy would empty the source.
fn link_file(source: &Path, target: &Path) -> io::Result<()> {
    if fs::symlink_metadata(target).is_ok() {
        return Ok(());
    }
    if fs::hard_link(source, target).is_err() {
        fs::copy(source, target)?;
    }
    Ok(())
}

#[cfg(unix)]
fn symlink(original: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(original, link)
}

#[cfg(windows)]
fn symlink(original: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(original, link)
}

/// Lays out a stand-in entry of the build `build` in the Browser cache at
/// `root`, installed and last used at `used_at`, as `browser clean` reads
/// one: its files (a placeholder `chrome`), its lock and its `entry.json`.
/// Answers its folder.
///
/// # Panics
///
/// When the folder cannot be written.
pub fn lay_out_browser_entry(root: &Path, build: &str, used_at: &str) -> PathBuf {
    let folder = root.join("browser").join(CHROME_FOR_TESTING).join(build);
    let written = (|| -> io::Result<()> {
        fs::create_dir_all(folder.join("files"))?;
        fs::write(folder.join("files").join("chrome"), "#!chrome\n")?;
        fs::write(folder.join("lock"), "")?;
        let entry = serde_json::json!({
            "format_version": "0.1",
            "artifact": { "kind": "browser", "name": CHROME_FOR_TESTING, "build": build },
            "digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "installed_at": used_at,
            "used_at": used_at,
        });
        fs::write(folder.join("entry.json"), entry.to_string())
    })();
    written.unwrap_or_else(|error| panic!("the entry of `{build}` cannot be laid out: {error}"));
    folder
}

/// Lays out prepared Browser cache entries for the commit's Proving ground
/// executable (`proving_ground/proving-ground/<version>-<platform>`) and
/// pinned seed (`proving_ground/proving-ground-seed/<version>`) under `root`,
/// with genuine SHA-256 tree digests so `plugin test` uses them via
/// `GOODFETCH_BROWSERS_PATH` with zero downloads (ADR 0043, issue 212).
///
/// # Panics
///
/// When `pg_binary` cannot be read or cache files cannot be written.
pub fn lay_out_proving_ground_entry(root: &Path, pg_binary: &Path, version: &str, seed: u64) {
    let platform = if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "macos-arm64"
        } else {
            "macos-x64"
        }
    } else if cfg!(target_os = "windows") {
        "windows-x64"
    } else if cfg!(target_arch = "aarch64") {
        "linux-arm64"
    } else {
        "linux-x64"
    };
    let bin_name = if cfg!(windows) {
        "goodfetch-proving-ground.exe"
    } else {
        "goodfetch-proving-ground"
    };

    let single_file_tree_digest = |name: &str, file_path: &Path| -> String {
        let file_digest = sha256_file(file_path).expect("hash file for digest");
        single_file_tree_digest_from_hash(name, file_digest)
    };

    let write_meta = |entry_dir: &Path, name: &str, build: &str, digest: &str| {
        let entry = serde_json::json!({
            "format_version": "0.1",
            "artifact": { "kind": "proving_ground", "name": name, "build": build },
            "digest": digest,
            "installed_at": "2026-11-28T00:00:00Z",
            "used_at": "2026-11-28T00:00:00Z",
        });
        fs::write(
            entry_dir.join("entry.json"),
            serde_json::to_vec_pretty(&entry).expect("entry serializes"),
        )
        .expect("write entry.json");
        fs::write(entry_dir.join("lock"), b"").expect("write lock");
    };

    let bin_build = format!("{version}-{platform}");
    let bin_dir = root
        .join("proving_ground")
        .join("proving-ground")
        .join(&bin_build);
    let bin_files = bin_dir.join("files");
    fs::create_dir_all(&bin_files).expect("create proving-ground files dir");
    let dest = bin_files.join(bin_name);
    if !dest.exists() && fs::hard_link(pg_binary, &dest).is_err() {
        fs::copy(pg_binary, &dest).expect("copy proving-ground binary");
    }
    let bin_digest = single_file_tree_digest(bin_name, &dest);
    write_meta(&bin_dir, "proving-ground", &bin_build, &bin_digest);

    let seed_dir = root
        .join("proving_ground")
        .join("proving-ground-seed")
        .join(version);
    let seed_files = seed_dir.join("files");
    fs::create_dir_all(&seed_files).expect("create proving-ground seed dir");
    let seed_file = seed_files.join("seed.txt");
    fs::write(&seed_file, format!("{seed}\n")).expect("write seed.txt");
    let seed_digest = single_file_tree_digest("seed.txt", &seed_file);
    write_meta(&seed_dir, "proving-ground-seed", version, &seed_digest);
}

/// How many lowercase hex characters of an executable's SHA-256 digest go
/// into its `executable_copy` build ID (mirrors `goodfetch-engine`'s
/// `browser_cache::copy::DIGEST_DIGITS`; ADR 0062 keeps this crate free of
/// engine dependencies).
const EXECUTABLE_COPY_DIGEST_DIGITS: usize = 16;

/// Buffer size for streaming SHA-256 and single-pass copy-and-hash of
/// multi-hundred-MiB debug executables.
const STREAM_BUFFER_BYTES: usize = 256 * 1024;

/// Cached metadata of a staged executable in `tests_folder`, shared across
/// parallel test processes running the same build of a Product executable.
#[derive(serde::Serialize, serde::Deserialize)]
struct StagedExecutableMeta {
    build: String,
    digest: String,
}

/// Streams `file_path` and returns its raw 32-byte SHA-256 digest.
fn sha256_file(file_path: &Path) -> io::Result<[u8; 32]> {
    use sha2::{Digest as _, Sha256};

    let mut file = fs::File::open(file_path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; STREAM_BUFFER_BYTES];
    loop {
        let read = io::Read::read(&mut file, &mut buffer)?;
        if read == 0 {
            return Ok(hasher.finalize().into());
        }
        hasher.update(&buffer[..read]);
    }
}

/// Copies `source` to `dest` while streaming its SHA-256 in a single pass
/// and restores `metadata`'s permissions once the file is closed.
fn copy_file_and_sha256(
    source: &Path,
    dest: &Path,
    metadata: &fs::Metadata,
) -> io::Result<[u8; 32]> {
    use sha2::{Digest as _, Sha256};
    use std::io::{Read as _, Write as _};

    let mut reader = fs::File::open(source)?;
    let mut writer = fs::File::create(dest)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; STREAM_BUFFER_BYTES];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        writer.write_all(&buffer[..read])?;
        hasher.update(&buffer[..read]);
    }
    writer.flush()?;
    drop(writer);
    fs::set_permissions(dest, metadata.permissions())?;
    Ok(hasher.finalize().into())
}

/// Computes the Browser cache tree digest (`sha256:<hex>`) of a single file
/// named `file_name` whose content digest is `file_digest`.
fn single_file_tree_digest_from_hash(file_name: &str, file_digest: [u8; 32]) -> String {
    use sha2::{Digest as _, Sha256};

    let mut tree = Sha256::new();
    tree.update(file_name.as_bytes());
    tree.update([0, b'f', 0]);
    tree.update(file_digest);
    tree.update(b"\n");
    let digest: [u8; 32] = tree.finalize().into();
    format!("sha256:{}", data_encoding::HEXLOWER.encode(&digest))
}

/// Fingerprint of `executable`'s identity and modification state (excluding
/// `ctime`, which concurrent hard links bump), used to key the shared
/// staging folder in `tests_folder` without colliding across worktrees or
/// rebuilds.
fn executable_source_key(executable: &Path, file_name: &str, metadata: &fs::Metadata) -> String {
    use sha2::{Digest as _, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(file_name.as_bytes());
    hasher.update([0]);
    hasher.update(metadata.len().to_le_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        let _ = executable;
        hasher.update(metadata.dev().to_le_bytes());
        hasher.update(metadata.ino().to_le_bytes());
        hasher.update(metadata.mtime().to_le_bytes());
        hasher.update(metadata.mtime_nsec().to_le_bytes());
    }
    #[cfg(not(unix))]
    {
        hasher.update(executable.to_string_lossy().as_bytes());
        hasher.update([0]);
        if let Ok(modified) = metadata.modified()
            && let Ok(since_epoch) = modified.duration_since(std::time::UNIX_EPOCH)
        {
            hasher.update(since_epoch.as_secs().to_le_bytes());
            hasher.update(since_epoch.subsec_nanos().to_le_bytes());
        }
    }
    let digest: [u8; 32] = hasher.finalize().into();
    data_encoding::HEXLOWER.encode(&digest[..8])
}

fn read_staged_meta(path: &Path) -> Option<StagedExecutableMeta> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Ensures the shared staged copy/metadata for `executable` exists in
/// `tests_folder` under lock, returning `(link_source, meta)`.
///
/// When hard links from `executable` into `tests_folder` are allowed (same
/// filesystem and owner) and `force_copy` is false, `link_source` is
/// `executable` itself and only `meta.json` is written to `tests_folder`.
/// Otherwise (cross-filesystem worktree targets or `protected_hardlinks`),
/// one shared copy is written atomically under lock beside the tests'
/// folders so every parallel test hard-links that single inode (#2664).
fn ensure_staged_executable(
    executable: &Path,
    tests_folder: &Path,
    product_name: &str,
    version: &str,
    force_copy: bool,
) -> io::Result<(PathBuf, StagedExecutableMeta)> {
    let file_name = executable
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "an executable is a file"))?;
    let file_name_str = file_name
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "a file name is not UTF-8"))?;
    let metadata = fs::metadata(executable)?;
    let source_key = executable_source_key(executable, file_name_str, &metadata);
    let shared_name = format!("goodfetch-executable-copy-{product_name}-{version}-{source_key}");
    let shared_dir = tests_folder.join(&shared_name);
    let meta_path = shared_dir.join("meta.json");
    let shared_bin = shared_dir.join("files").join(file_name);

    let ready = |meta: StagedExecutableMeta| -> Option<(PathBuf, StagedExecutableMeta)> {
        if shared_bin.is_file() {
            Some((shared_bin.clone(), meta))
        } else if !force_copy {
            Some((executable.to_owned(), meta))
        } else {
            None
        }
    };

    if let Some(found) = read_staged_meta(&meta_path).and_then(ready) {
        return Ok(found);
    }

    fs::create_dir_all(tests_folder)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(tests_folder.join(format!("{shared_name}.lock")))?;
    lock.lock()?;

    if let Some(found) = read_staged_meta(&meta_path).and_then(ready) {
        return Ok(found);
    }

    let part_prefix = format!(".{shared_name}-");
    for entry in fs::read_dir(tests_folder)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(&part_prefix)
        {
            match fs::remove_dir_all(entry.path()) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    if shared_dir.exists() {
        fs::remove_dir_all(&shared_dir)?;
    }

    let laying_out = create_tempdir_in(tests_folder, &part_prefix)?;
    let whole = laying_out.path().join("staged");
    fs::create_dir_all(&whole)?;

    let can_direct_link = !force_copy && file_link_allowed(executable, tests_folder)?;
    let file_digest = if can_direct_link {
        sha256_file(executable)?
    } else {
        let staged_files = whole.join("files");
        fs::create_dir_all(&staged_files)?;
        copy_file_and_sha256(executable, &staged_files.join(file_name), &metadata)?
    };

    let hex = data_encoding::HEXLOWER.encode(&file_digest);
    let build = format!(
        "{version}-{}",
        &hex[..EXECUTABLE_COPY_DIGEST_DIGITS.min(hex.len())]
    );
    let digest = single_file_tree_digest_from_hash(file_name_str, file_digest);
    let meta = StagedExecutableMeta { build, digest };
    let meta_bytes = serde_json::to_vec(&meta).map_err(io::Error::other)?;
    fs::write(whole.join("meta.json"), meta_bytes)?;
    fs::rename(&whole, &shared_dir)?;

    let link_source = if can_direct_link {
        executable.to_owned()
    } else {
        shared_bin
    };
    Ok((link_source, meta))
}

/// Stages a prepared `executable_copy` entry for `executable` into
/// `cache_root`, hard-linking from one shared copy in `tests_folder` when
/// needed.
fn stage_executable_copy_at(
    cache_root: &Path,
    tests_folder: &Path,
    executable: &Path,
    product_name: &str,
    version: &str,
    force_copy: bool,
) -> io::Result<PathBuf> {
    let file_name = executable
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "an executable is a file"))?;
    let (link_source, meta) =
        ensure_staged_executable(executable, tests_folder, product_name, version, force_copy)?;

    let entry_dir = cache_root
        .join("executable_copy")
        .join(product_name)
        .join(&meta.build);
    let files_dir = entry_dir.join("files");
    fs::create_dir_all(&files_dir)?;
    link_file(&link_source, &files_dir.join(file_name))?;
    let lock_path = entry_dir.join("lock");
    if !lock_path.exists() {
        fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)?;
    }
    let entry_path = entry_dir.join("entry.json");
    if !entry_path.exists() {
        let entry = serde_json::json!({
            "format_version": "0.1",
            "artifact": {
                "kind": "executable_copy",
                "name": product_name,
                "build": meta.build,
            },
            "digest": meta.digest,
            "installed_at": START_TIME,
            "used_at": START_TIME,
        });
        fs::write(entry_path, entry.to_string())?;
    }
    Ok(entry_dir)
}

/// Stages a prepared `executable_copy` entry for `executable` (`product_name`,
/// e.g. `"goodfetch-collie"`, at `version`) in `env`'s Browser cache
/// (`GOODFETCH_BROWSERS_PATH`, defaulting to `<home>/browsers`), hard-linking
/// the binary from `executable` or from one shared copy in `tests_folder(env)`
/// (#2664).
///
/// Leaves `installed-executables.json` untouched and omits
/// `digest-record.json` so concurrent `hard_link` `ctime` bumps do not force
/// invalidation and `place_executable_copy` verifies the staged entry via
/// page-cache content hashing with zero large disk writes. Returns the staged
/// entry folder.
///
/// # Errors
///
/// When `executable` cannot be read or the cache entry cannot be laid out.
pub fn stage_executable_copy_in_home(
    env: &TestEnv,
    executable: &Path,
    product_name: &str,
    version: &str,
) -> io::Result<PathBuf> {
    let cache_root = env
        .env()
        .get(BROWSERS_PATH_VARIABLE)
        .map_or_else(|| env.home().join(HOME_BROWSERS), PathBuf::from);
    stage_executable_copy_at(
        &cache_root,
        tests_folder(env),
        executable,
        product_name,
        version,
        false,
    )
}

#[cfg(test)]
mod tests;
