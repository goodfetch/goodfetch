//! The identity a headless Chromium's pages and service workers show (spec
//! #577, ticket #696; ADRs 0021 and 0092): the one the same build shows
//! with a window, so a site sees one real browser whether a person watched
//! or not. A headless
//! build differs from its window only in its user agent's product token,
//! `HeadlessChrome/` for `Chrome/`; its client hints are the window's. Each
//! page then gets that user agent with the client hints read from the
//! browser itself, since a user agent set without them clears the
//! high-entropy hints, which no real browser does.
//!
//! The hints are read once per browser, on a page of the browser's own
//! default context, which no Session and no site shares: the build's
//! `chrome://version`, a secure context where `navigator.userAgentData`
//! answers. `Runtime.evaluate` runs there without enabling `Runtime`
//! (ADR 0019).

use goodfetch_cdp::SessionId as TargetSession;
use goodfetch_cdp::generated::{emulation, network, page, runtime, target};
use goodfetch_engine::CallError;
use goodfetch_identity_profile::{BrandVersion, ClientHints};
use goodfetch_protocol::page::{BROWSER_LAUNCH_FAILED, BrowserLaunchFailedDetails};

use super::{Browser, PageDriver};
use crate::cdp::ChildKind;

/// The values a page shows in place of its machine's; each one left out
/// stays the machine's.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Emulated {
    /// The user agent its requests send and `navigator` reads.
    pub(crate) user_agent: Option<UserAgentOverride>,
    /// The screen size `screen` reads; the page's viewport and pixel ratio
    /// stay its window's.
    pub(crate) screen: Option<ScreenSize>,
    /// An IANA time zone, such as `Europe/Paris`.
    pub(crate) time_zone: Option<String>,
    /// A BCP 47 locale, such as `fr-FR`.
    pub(crate) locale: Option<String>,
    /// The full `navigator.languages` list, such as `["fr-FR", "fr"]`.
    pub(crate) languages: Vec<String>,
    /// Where the page's geolocation says it is.
    pub(crate) geolocation: Option<Geolocation>,
    /// The core count `navigator.hardwareConcurrency` reads.
    pub(crate) core_count: Option<u32>,
}

impl Emulated {
    /// What an out-of-process frame of a page showing these values shows:
    /// all of them but the screen, which only the top-level target takes.
    pub(crate) fn in_frame(&self) -> Self {
        Self {
            screen: None,
            ..self.clone()
        }
    }

    /// The `Network.setUserAgentOverride` command a worker showing these values
    /// takes, if a user agent override is set.
    pub(super) fn worker_user_agent_command(&self) -> Option<network::SetUserAgentOverrideParams> {
        self.user_agent
            .as_ref()
            .map(|agent| network::SetUserAgentOverrideParams {
                user_agent: agent.user_agent.clone(),
                accept_language: agent.accept_language.as_deref().map(languages),
                platform: Some(agent.platform.clone()),
                user_agent_metadata: agent.client_hints.as_ref().map(metadata),
            })
    }
}

/// A user agent a page shows, with what goes with it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UserAgentOverride {
    /// The `User-Agent` header and `navigator.userAgent`.
    pub(crate) user_agent: String,
    /// The `Accept-Language` header, such as `fr-FR,fr;q=0.9`.
    pub(crate) accept_language: Option<String>,
    /// `navigator.platform`, such as `Win32`.
    pub(crate) platform: String,
    /// The client hints, which a browser without them leaves out.
    pub(crate) client_hints: Option<ClientHints>,
}

/// The size of the screen a page reports, in CSS pixels, and the part of
/// it a window may take. `basic` shows the whole screen as available:
/// `Emulation.setDeviceMetricsOverride` takes no available size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScreenSize {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) avail_width: u32,
    pub(crate) avail_height: u32,
}

/// A position a page's geolocation answers with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Geolocation {
    pub(crate) latitude: f64,
    pub(crate) longitude: f64,
    /// In metres.
    pub(crate) accuracy: f64,
}

/// The languages of the `Accept-Language` header `header`, in its order and
/// without their weights, as a user agent override takes them: the browser
/// weighs each one itself.
pub(crate) fn languages(header: &str) -> String {
    header
        .split(',')
        .filter_map(|part| part.split(';').next().map(str::trim))
        .filter(|language| !language.is_empty())
        .collect::<Vec<_>>()
        .join(",")
}

/// The client hints `navigator.userAgentData` and the `Sec-CH-UA` headers
/// show, as `Emulation.setUserAgentOverride` takes them.
pub(crate) fn metadata(hints: &ClientHints) -> emulation::UserAgentMetadata {
    let brands = |list: &[BrandVersion]| {
        list.iter()
            .map(|brand| emulation::UserAgentBrandVersion {
                brand: brand.brand.clone(),
                version: brand.version.clone(),
            })
            .collect()
    };
    emulation::UserAgentMetadata {
        brands: Some(brands(&hints.brands)),
        full_version_list: Some(brands(&hints.full_version_list)),
        full_version: Some(hints.ua_full_version.clone()),
        platform: hints.platform.clone(),
        platform_version: hints.platform_version.clone(),
        architecture: hints.architecture.clone(),
        model: hints.model.clone(),
        mobile: hints.mobile,
        bitness: Some(hints.bitness.clone()),
        wow64: Some(hints.wow64),
        form_factors: (!hints.form_factors.is_empty()).then(|| hints.form_factors.clone()),
    }
}

/// The product token of a headless build's user agent.
const HEADLESS_PRODUCT: &str = "HeadlessChrome/";

/// The product token the same build shows with a window.
const WINDOW_PRODUCT: &str = "Chrome/";

/// A page of the build's own, in a secure context.
const SECURE_PAGE: &str = "chrome://version/";

/// What the page reads: every client hint `navigator.userAgentData` gives,
/// in the shape of CDP's `UserAgentMetadata`, plus the OS version text
/// `chrome://version/` displays so macOS and Windows `platformVersion` can be
/// restored when `--user-agent` blanks high-entropy hints (#4001).
const READ_HINTS: &str = r#"(async () => {
  const data = navigator.userAgentData;
  const high = await data.getHighEntropyValues([
    "architecture", "bitness", "formFactors", "fullVersionList", "model",
    "platformVersion", "wow64",
  ]);
  const osVersion = typeof document === "undefined"
    ? ""
    : (document.getElementById("os_version")?.textContent?.trim()
      || document.getElementById("os_type")?.textContent?.trim()
      || "");
  return {
    brands: data.brands,
    fullVersionList: high.fullVersionList,
    platform: data.platform,
    platformVersion: high.platformVersion,
    architecture: high.architecture,
    model: high.model,
    mobile: data.mobile,
    bitness: high.bitness,
    wow64: high.wow64,
    formFactors: high.formFactors,
    osVersion,
  };
})()"#;

/// What [`READ_HINTS`] returns on `chrome://version/`: the browser's client
/// hints plus its OS version text (absent in scripted browsers).
#[derive(serde::Deserialize)]
struct ReadHints {
    #[serde(flatten)]
    hints: emulation::UserAgentMetadata,
    #[serde(default, rename = "osVersion")]
    os_version: String,
}

/// The identity a headless browser's pages show: its window's.
#[derive(Clone, Debug)]
pub(super) struct Identity {
    user_agent: String,
    hints: emulation::UserAgentMetadata,
}

impl Identity {
    /// The user agent this identity shows.
    pub(super) fn user_agent(&self) -> &str {
        &self.user_agent
    }

    /// The client hints this identity shows.
    pub(super) fn hints(&self) -> &emulation::UserAgentMetadata {
        &self.hints
    }

    /// The command that gives a page this identity, optionally setting
    /// `Accept-Language` / `navigator.language` from `browser.locale`.
    pub(super) fn command(&self, locale: Option<&str>) -> emulation::SetUserAgentOverrideParams {
        emulation::SetUserAgentOverrideParams {
            user_agent: self.user_agent.clone(),
            accept_language: locale.map(str::to_owned),
            platform: None,
            user_agent_metadata: Some(self.hints.clone()),
        }
    }

    /// The command that gives a worker this identity, through its `Network`
    /// override: it sets what the worker's requests send, its
    /// `navigator.userAgentData`, and a dedicated worker's
    /// `navigator.userAgent`; shared and service workers read their
    /// `navigator.userAgent` from the browser's launch `--user-agent` (#4001).
    pub(super) fn worker_command(&self) -> network::SetUserAgentOverrideParams {
        network::SetUserAgentOverrideParams {
            user_agent: self.user_agent.clone(),
            accept_language: None,
            platform: None,
            user_agent_metadata: Some(self.hints.clone()),
        }
    }
}

impl PageDriver {
    /// Has the page's out-of-process frame or dedicated worker this driver
    /// drives show its headless browser's identity, as the page does,
    /// within a deadline of opening a page: a frame of another site's
    /// process takes none of its page's overrides. Nothing with a window.
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses.
    pub(crate) async fn show_identity_opening(&self, kind: ChildKind) -> Result<(), CallError> {
        let Some(identity) = &self.browser.identity else {
            return Ok(());
        };
        match kind {
            ChildKind::Frame => self
                .opening_command(&identity.command(None))
                .await
                .map(drop),
            ChildKind::Worker => self
                .opening_command(&identity.worker_command())
                .await
                .map(drop),
        }
    }
}

/// The user agent `headless`, a headless build's, shows with a window.
fn window_user_agent(headless: &str) -> String {
    headless.replace(HEADLESS_PRODUCT, WINDOW_PRODUCT)
}

/// The host platform token Chromium reports in `Sec-CH-UA-Platform`.
const fn host_hint_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "Linux"
    }
}

/// The host architecture token Chromium reports in `Sec-CH-UA-Arch`.
const fn host_hint_architecture() -> &'static str {
    if cfg!(any(target_arch = "arm", target_arch = "aarch64")) {
        "arm"
    } else {
        "x86"
    }
}

/// The host bitness token Chromium reports in `Sec-CH-UA-Bitness`.
const fn host_hint_bitness() -> &'static str {
    if usize::BITS == 64 { "64" } else { "32" }
}

/// Parses a `major.minor[.patch]` macOS version from `chrome://version/`'s OS
/// version text (e.g. `Version 14.6.1 (Build 23G93)` -> `14.6.1`,
/// `Version 15.2 (Build 24C101)` -> `15.2.0`), matching Chromium's
/// `Sec-CH-UA-Platform-Version` formatting.
fn parse_macos_platform_version(os_version: &str) -> Option<String> {
    let before_build = os_version.split('(').next().unwrap_or(os_version);
    for token in before_build.split_whitespace() {
        let mut parts = token.split('.');
        let Some(major_str) = parts.next() else {
            continue;
        };
        let Some(minor_str) = parts.next() else {
            continue;
        };
        let patch_str = parts.next().unwrap_or("0");
        if parts.next().is_some() {
            continue;
        }
        let Ok(major) = major_str.parse::<u32>() else {
            continue;
        };
        if major > 0 && minor_str.parse::<u32>().is_ok() && patch_str.parse::<u32>().is_ok() {
            return Some(format!("{major}.{minor_str}.{patch_str}"));
        }
    }
    None
}

/// Extracts the Windows OS build number from `chrome://version/`'s OS version
/// text (e.g. `11 Version 23H2 (Build 22631.4602)` -> `22631`).
fn parse_windows_build(os_version: &str) -> Option<u32> {
    let leading_digits = |text: &str| {
        let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u32>().ok()
    };
    if let Some((_, rest)) = os_version.split_once("Build ")
        && let Some(build) = leading_digits(rest.trim_start())
    {
        return Some(build);
    }
    if let Some((_, inside)) = os_version.split_once('(') {
        let inside = inside.split(')').next().unwrap_or(inside);
        for token in inside.split_whitespace() {
            if let Some(build) = leading_digits(token)
                && build >= 10240
            {
                return Some(build);
            }
        }
    }
    None
}

/// Maps a Windows build number to Chromium's `UniversalApiContract`
/// `Sec-CH-UA-Platform-Version` value.
const fn windows_platform_version(build: u32) -> &'static str {
    match build {
        26100.. => "19.0.0",
        22621.. => "15.0.0",
        22000.. => "14.0.0",
        19041.. => "10.0.0",
        18362.. => "8.0.0",
        17763.. => "7.0.0",
        17134.. => "6.0.0",
        16299.. => "5.0.0",
        15063.. => "4.0.0",
        14393.. => "3.0.0",
        10586.. => "2.0.0",
        10240.. => "1.0.0",
        _ => "0.3.0",
    }
}

/// Restores Chromium's real-window `platformVersion` for `platform` when
/// `--user-agent` cleared high-entropy hints: Linux stays `""` (matching
/// Chromium's real window behavior), while macOS and Windows derive their
/// version from `chrome://version/`'s OS text with platform defaults.
fn platform_version_for(platform: &str, os_version: &str) -> Option<String> {
    match platform {
        "macOS" => {
            Some(parse_macos_platform_version(os_version).unwrap_or_else(|| "15.0.0".to_owned()))
        }
        "Windows" => {
            let version = if let Some(build) = parse_windows_build(os_version) {
                windows_platform_version(build)
            } else if os_version.starts_with("11 ") || os_version.contains("Windows 11") {
                "15.0.0"
            } else {
                "10.0.0"
            };
            Some(version.to_owned())
        }
        _ => None,
    }
}

/// Restores the high-entropy client hints that Chromium clears when launched
/// with `--user-agent` (`fullVersionList`, `fullVersion`, `platformVersion`
/// on macOS and Windows, `architecture`, `bitness`, `formFactors`), leaving
/// already-populated hints and empty-brand scripted browsers untouched (#4001).
fn complete_high_entropy_hints(
    mut hints: emulation::UserAgentMetadata,
    product: &str,
    os_version: &str,
) -> emulation::UserAgentMetadata {
    let Some(brands) = hints.brands.as_deref().filter(|brands| !brands.is_empty()) else {
        return hints;
    };
    if let Some(full) = product
        .split_once('/')
        .map(|(_, version)| version)
        .filter(|version| !version.is_empty())
    {
        let major = full.split('.').next().unwrap_or(full);
        if hints
            .full_version_list
            .as_deref()
            .is_none_or(<[_]>::is_empty)
        {
            hints.full_version_list = Some(
                brands
                    .iter()
                    .map(|entry| emulation::UserAgentBrandVersion {
                        brand: entry.brand.clone(),
                        version: if entry.version == major {
                            full.to_owned()
                        } else {
                            format!("{}.0.0.0", entry.version)
                        },
                    })
                    .collect(),
            );
        }
        if hints.full_version.as_deref().is_none_or(str::is_empty) {
            hints.full_version = Some(full.to_owned());
        }
    }
    if hints.platform_version.is_empty()
        && let Some(platform_version) = platform_version_for(&hints.platform, os_version)
    {
        hints.platform_version = platform_version;
    }
    if hints.architecture.is_empty() {
        host_hint_architecture().clone_into(&mut hints.architecture);
    }
    if hints.bitness.as_deref().is_none_or(str::is_empty) {
        hints.bitness = Some(host_hint_bitness().to_owned());
    }
    if !hints.mobile && hints.form_factors.as_deref().is_none_or(<[_]>::is_empty) {
        hints.form_factors = Some(vec!["Desktop".to_owned()]);
    }
    hints
}

/// Builds the full-Chromium window identity for `chrome-headless-shell`
/// without opening `chrome://version/`, which the shell rejects
/// (`net::ERR_INVALID_URL`, #3297).
pub(super) fn for_headless_shell(user_agent: &str, product: &str) -> Identity {
    let major = product
        .split_once('/')
        .and_then(|(_, version)| version.split('.').next())
        .and_then(|major| major.parse::<usize>().ok());
    let platform = host_hint_platform();
    let brands = major.map(|major| {
        crate::document_request::brand_versions(major)
            .into_iter()
            .map(|(brand, version)| emulation::UserAgentBrandVersion { brand, version })
            .collect()
    });
    let hints = complete_high_entropy_hints(
        emulation::UserAgentMetadata {
            brands,
            full_version_list: None,
            full_version: None,
            platform: platform.to_owned(),
            platform_version: platform_version_for(platform, "").unwrap_or_default(),
            architecture: host_hint_architecture().to_owned(),
            model: String::new(),
            mobile: false,
            bitness: Some(host_hint_bitness().to_owned()),
            wow64: Some(false),
            form_factors: None,
        },
        product,
        "",
    );
    Identity {
        user_agent: window_user_agent(user_agent),
        hints,
    }
}

/// Reads the identity of `browser`, a headless build whose own user agent
/// is `user_agent` and whose product string is `product`.
///
/// # Errors
///
/// `browser_launch_failed` when the browser does not open, load or read its
/// secure page; a lost browser raises what [`Browser::send`] raises.
pub(super) async fn read(
    browser: &Browser,
    user_agent: &str,
    product: &str,
) -> Result<Identity, CallError> {
    let opening = browser.launching();
    let created = browser
        .send(
            None,
            &target::CreateTargetParams {
                url: "about:blank".to_owned(),
                browser_context_id: None,
                left: None,
                top: None,
                width: None,
                height: None,
                window_state: None,
                enable_begin_frame_control: None,
                new_window: None,
                background: Some(true),
                for_tab: None,
                hidden: None,
                focus: None,
            },
            &opening,
        )
        .await?;
    let session = browser.attach_own(&created.target_id, &opening).await?;
    let hints = hints_of(browser, &session).await;
    // The page is the engine's own; a failure to close it leaves a blank
    // tab no Session sees, so the identity stands.
    let _ = browser
        .send(
            None,
            &target::CloseTargetParams {
                target_id: created.target_id,
            },
            &opening,
        )
        .await;
    let read = hints?;
    Ok(Identity {
        user_agent: window_user_agent(user_agent),
        hints: complete_high_entropy_hints(read.hints, product, &read.os_version),
    })
}

/// Loads the secure page on `session` and reads its client hints.
async fn hints_of(browser: &Browser, session: &TargetSession) -> Result<ReadHints, CallError> {
    let opening = browser.launching();
    let mut events = browser.connection.subscribe(Some(session));
    browser
        .send(Some(session), &page::EnableParams::default(), &opening)
        .await?;
    browser
        .send(
            Some(session),
            &page::SetLifecycleEventsEnabledParams { enabled: true },
            &opening,
        )
        .await?;
    let navigated = browser
        .send(
            Some(session),
            &page::NavigateParams {
                url: SECURE_PAGE.to_owned(),
                referrer: None,
                transition_type: None,
                frame_id: None,
                referrer_policy: None,
            },
            &opening,
        )
        .await?;
    if let Some(error) = navigated.error_text {
        return Err(unread(
            browser,
            &format!("{SECURE_PAGE} did not load: {error}"),
        ));
    }
    if let Some(loader) = navigated.loader_id {
        // The secure page loads within the launch's deadline.
        let loaded = tokio::time::timeout(browser.deadlines.of_call(&opening).duration(), async {
            while let Some(event) = events.next().await {
                if let Some(lifecycle) = event.read::<page::LifecycleEventEvent>()
                    && lifecycle.loader_id == loader
                    && lifecycle.name == "load"
                {
                    return true;
                }
            }
            false
        })
        .await;
        if loaded != Ok(true) {
            return Err(unread(browser, &format!("{SECURE_PAGE} did not load")));
        }
    }
    // No later command waits on a subscription nobody reads.
    drop(events);
    let evaluated = browser
        .send(
            Some(session),
            &runtime::EvaluateParams {
                expression: READ_HINTS.to_owned(),
                object_group: None,
                include_command_line_api: None,
                silent: Some(true),
                context_id: None,
                return_by_value: Some(true),
                generate_preview: None,
                user_gesture: None,
                await_promise: Some(true),
                throw_on_side_effect: None,
                timeout: None,
                disable_breaks: None,
                repl_mode: None,
                allow_unsafe_eval_blocked_by_csp: None,
                unique_context_id: None,
                serialization_options: None,
            },
            &opening,
        )
        .await?;
    if let Some(exception) = evaluated.exception_details {
        return Err(unread(browser, &exception.text));
    }
    serde_json::from_value(evaluated.result.value.unwrap_or_default())
        .map_err(|error| unread(browser, &error.to_string()))
}

/// `browser_launch_failed` for client hints the browser did not give.
fn unread(browser: &Browser, reason: &str) -> CallError {
    CallError::new(
        &BROWSER_LAUNCH_FAILED,
        format!("the headless browser did not give its client hints: {reason}"),
        &BrowserLaunchFailedDetails {
            executable: browser.executable.clone(),
            exit: None,
        },
    )
}

#[cfg(test)]
mod tests {
    use goodfetch_identity_profile::{
        Constraints, EngineFamily, ExitFacts, IdentitySeed, generate,
    };

    use super::{complete_high_entropy_hints, emulation, for_headless_shell, metadata};

    #[test]
    fn client_hints_map_to_cdp_user_agent_metadata() {
        let constraints = Constraints::narrowed(
            EngineFamily::Chromium,
            &["windows".to_owned()],
            &["desktop".to_owned()],
            &["chrome".to_owned()],
        )
        .expect("Windows desktop Chrome profile exists");
        let profile = generate(IdentitySeed(7), &constraints, ExitFacts::default());
        let hints = profile.client_hints.expect("Chromium profile has hints");
        let mapped = metadata(&hints);
        assert_eq!(
            mapped.brands.as_ref().map(Vec::len),
            Some(hints.brands.len())
        );
        assert_eq!(
            mapped.full_version_list.as_ref().map(Vec::len),
            Some(hints.full_version_list.len())
        );
        assert_eq!(
            mapped.full_version.as_deref(),
            Some(hints.ua_full_version.as_str())
        );
        assert_eq!(mapped.platform, hints.platform);
        assert_eq!(mapped.bitness.as_deref(), Some(hints.bitness.as_str()));
        assert_eq!(mapped.wow64, Some(hints.wow64));
        assert_eq!(mapped.form_factors, Some(vec!["Desktop".to_owned()]));
    }

    #[test]
    fn client_hints_forward_mobile_form_factors_and_wow64_to_page_and_worker_metadata() {
        let mobile_constraints = Constraints::narrowed(
            EngineFamily::Chromium,
            &["android".to_owned()],
            &["mobile".to_owned()],
            &[],
        )
        .expect("Android mobile Chromium profile exists");
        let mobile_profile = generate(IdentitySeed(11), &mobile_constraints, ExitFacts::default());
        let mobile_hints = mobile_profile
            .client_hints
            .expect("Android Chromium profile has hints");
        assert_eq!(mobile_hints.form_factors, vec!["Mobile".to_owned()]);
        assert!(!mobile_hints.wow64);

        let mobile_mapped = metadata(&mobile_hints);
        assert_eq!(mobile_mapped.form_factors, Some(vec!["Mobile".to_owned()]));
        assert_eq!(mobile_mapped.wow64, Some(false));

        let mut wow64_hints = mobile_hints;
        wow64_hints.mobile = false;
        wow64_hints.platform = "Windows".to_owned();
        wow64_hints.bitness = "32".to_owned();
        wow64_hints.form_factors = vec!["Desktop".to_owned()];
        wow64_hints.wow64 = true;

        let emulated = super::Emulated {
            user_agent: Some(super::UserAgentOverride {
                user_agent: mobile_profile.user_agent,
                accept_language: None,
                platform: "Win32".to_owned(),
                client_hints: Some(wow64_hints),
            }),
            ..super::Emulated::default()
        };
        let worker_meta = emulated
            .worker_user_agent_command()
            .and_then(|cmd| cmd.user_agent_metadata)
            .expect("worker command carries metadata");
        assert_eq!(worker_meta.wow64, Some(true));
        assert_eq!(worker_meta.form_factors, Some(vec!["Desktop".to_owned()]));
    }

    #[test]
    fn complete_high_entropy_hints_restores_fields_cleared_by_user_agent_flag() {
        let cleared = emulation::UserAgentMetadata {
            brands: Some(vec![
                emulation::UserAgentBrandVersion {
                    brand: "Not:A-Brand".to_owned(),
                    version: "8".to_owned(),
                },
                emulation::UserAgentBrandVersion {
                    brand: "Chromium".to_owned(),
                    version: "156".to_owned(),
                },
            ]),
            full_version_list: Some(Vec::new()),
            full_version: None,
            platform: "Linux".to_owned(),
            platform_version: String::new(),
            architecture: String::new(),
            model: String::new(),
            mobile: false,
            bitness: Some(String::new()),
            wow64: Some(false),
            form_factors: Some(Vec::new()),
        };

        let completed = complete_high_entropy_hints(cleared, "Chrome/156.0.8078.4", "Linux");

        assert_eq!(
            completed.full_version_list,
            Some(vec![
                emulation::UserAgentBrandVersion {
                    brand: "Not:A-Brand".to_owned(),
                    version: "8.0.0.0".to_owned(),
                },
                emulation::UserAgentBrandVersion {
                    brand: "Chromium".to_owned(),
                    version: "156.0.8078.4".to_owned(),
                },
            ])
        );
        assert_eq!(completed.full_version.as_deref(), Some("156.0.8078.4"));
        assert_eq!(completed.platform_version, "");
        assert_ne!(completed.architecture, "");
        assert!(completed.bitness.as_deref().is_some_and(|b| !b.is_empty()));
        assert_eq!(completed.form_factors, Some(vec!["Desktop".to_owned()]));
    }

    #[test]
    fn complete_high_entropy_hints_restores_platform_version_on_macos_and_windows() {
        let cleared = |platform: &str| emulation::UserAgentMetadata {
            brands: Some(vec![emulation::UserAgentBrandVersion {
                brand: "Chromium".to_owned(),
                version: "156".to_owned(),
            }]),
            full_version_list: Some(Vec::new()),
            full_version: None,
            platform: platform.to_owned(),
            platform_version: String::new(),
            architecture: String::new(),
            model: String::new(),
            mobile: false,
            bitness: Some(String::new()),
            wow64: Some(false),
            form_factors: Some(Vec::new()),
        };

        assert_eq!(
            complete_high_entropy_hints(
                cleared("macOS"),
                "Chrome/156.0.8078.4",
                "Version 14.6.1 (Build 23G93)",
            )
            .platform_version,
            "14.6.1"
        );
        assert_eq!(
            complete_high_entropy_hints(
                cleared("macOS"),
                "Chrome/156.0.8078.4",
                "Version 15.2 (Build 24C101)",
            )
            .platform_version,
            "15.2.0"
        );
        assert_eq!(
            complete_high_entropy_hints(cleared("macOS"), "Chrome/156.0.8078.4", "")
                .platform_version,
            "15.0.0"
        );
        assert_eq!(
            complete_high_entropy_hints(
                cleared("Windows"),
                "Chrome/156.0.8078.4",
                "10 Version 22H2 (Build 19045.5011)",
            )
            .platform_version,
            "10.0.0"
        );
        assert_eq!(
            complete_high_entropy_hints(
                cleared("Windows"),
                "Chrome/156.0.8078.4",
                "11 Version 21H2 (Build 22000.2538)",
            )
            .platform_version,
            "14.0.0"
        );
        assert_eq!(
            complete_high_entropy_hints(
                cleared("Windows"),
                "Chrome/156.0.8078.4",
                "11 Version 23H2 (Build 22631.4602)",
            )
            .platform_version,
            "15.0.0"
        );
        assert_eq!(
            complete_high_entropy_hints(
                cleared("Windows"),
                "Chrome/156.0.8078.4",
                "11 Version 24H2 (Build 26100.2033)",
            )
            .platform_version,
            "19.0.0"
        );
        assert_eq!(
            complete_high_entropy_hints(cleared("Windows"), "Chrome/156.0.8078.4", "")
                .platform_version,
            "10.0.0"
        );
        assert_eq!(
            complete_high_entropy_hints(cleared("Linux"), "Chrome/156.0.8078.4", "Linux")
                .platform_version,
            ""
        );
    }

    #[test]
    fn complete_high_entropy_hints_leaves_populated_or_empty_brand_hints_intact() {
        let populated = emulation::UserAgentMetadata {
            brands: Some(vec![emulation::UserAgentBrandVersion {
                brand: "Chromium".to_owned(),
                version: "156".to_owned(),
            }]),
            full_version_list: Some(vec![emulation::UserAgentBrandVersion {
                brand: "Chromium".to_owned(),
                version: "156.0.8078.4".to_owned(),
            }]),
            full_version: Some("156.0.8078.4".to_owned()),
            platform: "macOS".to_owned(),
            platform_version: "14.5.0".to_owned(),
            architecture: "arm".to_owned(),
            model: String::new(),
            mobile: false,
            bitness: Some("64".to_owned()),
            wow64: Some(false),
            form_factors: Some(vec!["Desktop".to_owned()]),
        };
        assert_eq!(
            complete_high_entropy_hints(
                populated.clone(),
                "Chrome/156.0.8078.4",
                "Version 15.2 (Build 24C101)",
            ),
            populated
        );

        let scripted = emulation::UserAgentMetadata {
            brands: Some(Vec::new()),
            full_version_list: Some(Vec::new()),
            full_version: None,
            platform: "macOS".to_owned(),
            platform_version: String::new(),
            architecture: String::new(),
            model: String::new(),
            mobile: false,
            bitness: None,
            wow64: None,
            form_factors: None,
        };
        assert_eq!(
            complete_high_entropy_hints(
                scripted.clone(),
                "Chrome/156.0.8078.4",
                "Version 15.2 (Build 24C101)",
            ),
            scripted
        );
    }

    #[test]
    fn for_headless_shell_masks_headless_chrome_and_populates_client_hints() {
        let identity = for_headless_shell(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/159.0.0.0 Safari/537.36",
            "HeadlessChrome/159.0.8154.6",
        );

        assert_eq!(
            identity.user_agent(),
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36"
        );
        assert!(!identity.user_agent().contains("HeadlessChrome"));

        let hints = identity.hints();
        // Major 159 (odd): Chromium first, made-up brand second (159 % 11 = 5 -> '/', 160 % 11 = 6 -> ')', 159 % 3 = 0 -> '8').
        assert_eq!(
            hints.brands,
            Some(vec![
                emulation::UserAgentBrandVersion {
                    brand: "Chromium".to_owned(),
                    version: "159".to_owned(),
                },
                emulation::UserAgentBrandVersion {
                    brand: "Not/A)Brand".to_owned(),
                    version: "8".to_owned(),
                },
            ])
        );
        assert_eq!(
            hints.full_version_list,
            Some(vec![
                emulation::UserAgentBrandVersion {
                    brand: "Chromium".to_owned(),
                    version: "159.0.8154.6".to_owned(),
                },
                emulation::UserAgentBrandVersion {
                    brand: "Not/A)Brand".to_owned(),
                    version: "8.0.0.0".to_owned(),
                },
            ])
        );
        assert_eq!(hints.full_version.as_deref(), Some("159.0.8154.6"));
        assert!(!hints.mobile);
        assert_eq!(hints.wow64, Some(false));
        assert_eq!(hints.form_factors, Some(vec!["Desktop".to_owned()]));
        assert!(!hints.architecture.is_empty());
        assert!(hints.bitness.as_deref().is_some_and(|b| !b.is_empty()));
        let expected_platform = if cfg!(target_os = "windows") {
            "Windows"
        } else if cfg!(target_os = "macos") {
            "macOS"
        } else {
            "Linux"
        };
        assert_eq!(hints.platform, expected_platform);
    }
}
