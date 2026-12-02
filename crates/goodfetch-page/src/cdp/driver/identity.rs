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
        wow64: Some(false),
        form_factors: None,
    }
}

/// The product token of a headless build's user agent.
const HEADLESS_PRODUCT: &str = "HeadlessChrome/";

/// The product token the same build shows with a window.
const WINDOW_PRODUCT: &str = "Chrome/";

/// A page of the build's own, in a secure context.
const SECURE_PAGE: &str = "chrome://version/";

/// What the page reads: every client hint `navigator.userAgentData` gives,
/// in the shape of CDP's `UserAgentMetadata`.
const READ_HINTS: &str = r#"(async () => {
  const data = navigator.userAgentData;
  const high = await data.getHighEntropyValues([
    "architecture", "bitness", "formFactors", "fullVersionList", "model",
    "platformVersion", "wow64",
  ]);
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
  };
})()"#;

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
    /// `navigator.userAgent`; a service or shared worker's
    /// `navigator.userAgent` stays the browser's own.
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

    /// Has the worker this driver drives show those of `values` a worker reads,
    /// its user agent, time zone and core count, from now on, within a deadline
    /// of opening a page.
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave some of the values set.
    pub(crate) async fn emulate_worker_opening(&self, values: &Emulated) -> Result<(), CallError> {
        if let Some(agent) = &values.user_agent {
            self.opening_command(&network::SetUserAgentOverrideParams {
                user_agent: agent.user_agent.clone(),
                accept_language: agent.accept_language.as_deref().map(languages),
                platform: Some(agent.platform.clone()),
                user_agent_metadata: agent.client_hints.as_ref().map(metadata),
            })
            .await?;
        }
        if let Some(zone) = &values.time_zone {
            self.opening_command(&emulation::SetTimezoneOverrideParams {
                timezone_id: zone.clone(),
            })
            .await?;
        }
        if let Some(cores) = values.core_count {
            self.opening_command(&emulation::SetHardwareConcurrencyOverrideParams {
                hardware_concurrency: i64::from(cores),
            })
            .await?;
        }
        Ok(())
    }
}

/// The user agent `headless`, a headless build's, shows with a window.
fn window_user_agent(headless: &str) -> String {
    headless.replace(HEADLESS_PRODUCT, WINDOW_PRODUCT)
}

/// Reads the identity of `browser`, a headless build whose own user agent
/// is `user_agent`.
///
/// # Errors
///
/// `browser_launch_failed` when the browser does not open, load or read its
/// secure page; a lost browser raises what [`Browser::send`] raises.
pub(super) async fn read(browser: &Browser, user_agent: &str) -> Result<Identity, CallError> {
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
    Ok(Identity {
        user_agent: window_user_agent(user_agent),
        hints: hints?,
    })
}

/// Loads the secure page on `session` and reads its client hints.
async fn hints_of(
    browser: &Browser,
    session: &TargetSession,
) -> Result<emulation::UserAgentMetadata, CallError> {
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

    use super::metadata;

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
        assert_eq!(mapped.wow64, Some(false));
    }
}
