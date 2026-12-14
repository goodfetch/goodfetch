//! A browser's service workers on Chromium (ADR 0121): per-context policy
//! tracking, attached-worker cancellation state, and worker-script identity
//! header rewriting. Chromium fetches a worker's script outside every target's
//! interception, so the browser's own interception pauses worker script
//! fetches (`Service-Worker: script`) to fail blocked contexts or substitute
//! the context's user agent and client hints.

use std::collections::BTreeMap;
use std::future::Future;

use crate::sync::{Mutex, MutexGuard};

use goodfetch_cdp::SessionId as TargetSession;
use goodfetch_cdp::generated::{browser, emulation, fetch, network, target};
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use super::identity::{Emulated, Identity, metadata};

/// The target type of a service worker.
pub(super) const SERVICE_WORKER: &str = "service_worker";

/// The target type of a shared worker.
pub(super) const SHARED_WORKER: &str = "shared_worker";

/// The header the browser's fetch of a worker's script carries.
const SCRIPT_HEADER: &str = "service-worker";

/// A browser's service workers: each context's choice, and the targets of
/// the workers it attached to.
pub(super) struct ServiceWorkerChoices<C, S> {
    contexts: Mutex<BTreeMap<browser::BrowserContextID, C>>,
    /// What each context's Session does with its shared workers.
    shared: Mutex<BTreeMap<browser::BrowserContextID, S>>,
    /// The values each context's service and shared workers show in place
    /// of the machine's, when its Session's Fingerprint method has any.
    masks: Mutex<BTreeMap<browser::BrowserContextID, Emulated>>,
    /// Each attached worker's token, by its session, cancelled once it goes.
    attached: Mutex<BTreeMap<TargetSession, CancellationToken>>,
    /// The browser's own interception of workers' scripts, once a context
    /// blocks its workers or shows another user agent than the browser's.
    scripts: OnceCell<()>,
}

impl<C, S> Default for ServiceWorkerChoices<C, S> {
    fn default() -> Self {
        Self {
            contexts: Mutex::new(BTreeMap::new()),
            shared: Mutex::new(BTreeMap::new()),
            masks: Mutex::new(BTreeMap::new()),
            attached: Mutex::new(BTreeMap::new()),
            scripts: OnceCell::new(),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

impl<C, S> ServiceWorkerChoices<C, S> {
    /// The values the workers of the context `context` show, if its
    /// Session's Fingerprint method has any.
    pub(super) fn mask_of(&self, context: Option<&browser::BrowserContextID>) -> Option<Emulated> {
        lock(&self.masks).get(context?).cloned()
    }

    /// Lets go of the choices of the context `context`, which closed, with
    /// what they hold of its Session's Run.
    pub(super) fn forget(&self, context: &browser::BrowserContextID) {
        let forgotten = lock(&self.contexts).remove(context);
        let shared = lock(&self.shared).remove(context);
        let masks = lock(&self.masks).remove(context);
        drop((forgotten, shared, masks));
    }

    pub(super) fn record_context(&self, context: &browser::BrowserContextID, choice: C) {
        lock(&self.contexts)
            .entry(context.clone())
            .or_insert(choice);
    }

    pub(super) fn record_shared(&self, context: &browser::BrowserContextID, handler: S) {
        lock(&self.shared).entry(context.clone()).or_insert(handler);
    }

    pub(super) fn record_mask(&self, context: &browser::BrowserContextID, values: Emulated) {
        lock(&self.masks).entry(context.clone()).or_insert(values);
    }

    pub(super) fn attach_worker(&self, session: TargetSession, gone: CancellationToken) {
        lock(&self.attached).insert(session, gone);
    }

    pub(super) fn detach_worker(&self, session: &TargetSession) {
        if let Some(gone) = lock(&self.attached).remove(session) {
            gone.cancel();
        }
    }

    /// Runs `init` once per browser to enable worker-script fetch interception.
    pub(super) async fn init_scripts<F, Fut, E>(&self, init: F) -> Result<(), E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(), E>>,
    {
        self.scripts.get_or_try_init(init).await.copied()
    }

    /// The user agent and client hints a worker of the context `context` shows:
    /// its Session's Fingerprint method's, or else its headless browser's
    /// identity; none with a window and no such method, where the browser's
    /// own are already right.
    pub(super) fn shown(
        &self,
        identity: Option<&Identity>,
        context: Option<&browser::BrowserContextID>,
    ) -> Option<Shown> {
        let masked = self.mask_of(context).and_then(|mask| mask.user_agent);
        match masked {
            Some(agent) => Some(Shown {
                hints: agent.client_hints.as_ref().map(metadata),
                user_agent: agent.user_agent,
                accept_language: agent.accept_language,
            }),
            None => identity.map(|identity| Shown {
                user_agent: identity.user_agent().to_owned(),
                accept_language: None,
                hints: Some(identity.hints().clone()),
            }),
        }
    }
}

impl<C: Clone, S> ServiceWorkerChoices<C, S> {
    /// The choice of the context `context`, if one was made.
    pub(super) fn of(&self, context: Option<&browser::BrowserContextID>) -> Option<C> {
        lock(&self.contexts).get(context?).cloned()
    }
}

impl<C, S: Clone> ServiceWorkerChoices<C, S> {
    /// What the context `context` does with its shared workers, if a
    /// Session said.
    pub(super) fn shared_of(&self, context: Option<&browser::BrowserContextID>) -> Option<S> {
        lock(&self.shared).get(context?).cloned()
    }
}

/// The `Target.setAutoAttach` parameters that attach the browser to service
/// workers, shared workers, and page targets (`page_type`) before they run.
pub(super) fn auto_attach_params(page_type: &str) -> target::SetAutoAttachParams {
    target::SetAutoAttachParams {
        auto_attach: true,
        wait_for_debugger_on_start: true,
        flatten: Some(true),
        filter: Some(vec![
            target::FilterEntry {
                exclude: Some(false),
                r#type: Some(SERVICE_WORKER.to_owned()),
            },
            target::FilterEntry {
                exclude: Some(false),
                r#type: Some(SHARED_WORKER.to_owned()),
            },
            // Pages, so a popup is prepared before it runs.
            target::FilterEntry {
                exclude: Some(false),
                r#type: Some(page_type.to_owned()),
            },
            target::FilterEntry {
                exclude: Some(true),
                r#type: None,
            },
        ]),
    }
}

/// The `Fetch.enable` parameters for browser-level interception of worker
/// script fetches (`Other` requests at request stage).
pub(super) fn script_fetch_enable_params() -> fetch::EnableParams {
    fetch::EnableParams {
        patterns: Some(vec![fetch::RequestPattern {
            url_pattern: Some("*".to_owned()),
            // The kind the browser gives a worker's script, so no page's
            // document, script or call pauses here.
            resource_type: Some(network::ResourceType::Other),
            request_stage: Some(fetch::RequestStage::Request),
        }]),
        handle_auth_requests: None,
    }
}

/// Whether `headers` mark a browser fetch of a service worker's script.
pub(super) fn is_script_fetch(headers: &network::Headers) -> bool {
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case(SCRIPT_HEADER) && value.as_str() == Some("script")
    })
}

/// The identity a worker's script fetch sends in place of the browser's
/// own.
pub(super) struct Shown {
    /// The `User-Agent` header.
    user_agent: String,
    /// The `Accept-Language` header; none keeps the browser's.
    accept_language: Option<String>,
    /// The client hints; none for a user agent shown without them.
    hints: Option<emulation::UserAgentMetadata>,
}

/// `headers`, those of the fetch of a worker's script, with the identity
/// `shown` in place of the browser's own: Chromium fetches the script
/// outside every override a worker takes, and adds its own `User-Agent` and
/// `Accept-Language` after its interception unless they are set. A client
/// hint `shown` has no value for is left out, so no request carries one
/// the worker does not show.
pub(super) fn with_identity(headers: &network::Headers, shown: &Shown) -> Vec<fetch::HeaderEntry> {
    let entry = |name: &str, value: String| fetch::HeaderEntry {
        name: name.to_owned(),
        value,
    };
    let mut sent: Vec<_> = headers
        .iter()
        .filter_map(|(name, value)| {
            let lower = name.to_ascii_lowercase();
            let value = match lower.as_str() {
                "user-agent" => None,
                "accept-language" if shown.accept_language.is_some() => None,
                hint_name if hint_name.starts_with("sec-ch-ua") => shown
                    .hints
                    .as_ref()
                    .and_then(|hints| hint(hint_name, hints)),
                _ => value.as_str().map(str::to_owned),
            };
            value.map(|value| entry(name, value))
        })
        .collect();
    sent.push(entry("User-Agent", shown.user_agent.clone()));
    if let Some(languages) = &shown.accept_language {
        sent.push(entry("Accept-Language", languages.clone()));
    }
    sent
}

/// The value of the client hint header `name`, in lower case, that
/// `hints` show, as Chromium spells it; none for a hint they have no value
/// for.
fn hint(name: &str, hints: &emulation::UserAgentMetadata) -> Option<String> {
    let quoted = |value: &str| format!("\"{value}\"");
    let flag = |on: bool| if on { "?1" } else { "?0" }.to_owned();
    let brands = |list: &[emulation::UserAgentBrandVersion]| {
        list.iter()
            .map(|brand| format!("\"{}\";v=\"{}\"", brand.brand, brand.version))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let strings = |list: &[String]| {
        (!list.is_empty()).then(|| {
            list.iter()
                .map(|item| {
                    let escaped = item.replace('\\', "\\\\").replace('"', "\\\"");
                    format!("\"{escaped}\"")
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
    };
    match name {
        "sec-ch-ua" => hints.brands.as_deref().map(brands),
        "sec-ch-ua-full-version-list" => hints.full_version_list.as_deref().map(brands),
        "sec-ch-ua-mobile" => Some(flag(hints.mobile)),
        "sec-ch-ua-platform" => Some(quoted(&hints.platform)),
        "sec-ch-ua-platform-version" => Some(quoted(&hints.platform_version)),
        "sec-ch-ua-arch" => Some(quoted(&hints.architecture)),
        "sec-ch-ua-model" => Some(quoted(&hints.model)),
        "sec-ch-ua-full-version" => hints.full_version.as_deref().map(quoted),
        "sec-ch-ua-bitness" => hints.bitness.as_deref().map(quoted),
        "sec-ch-ua-wow64" => hints.wow64.map(flag),
        "sec-ch-ua-form-factors" => hints.form_factors.as_deref().and_then(strings),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;

    use super::{ServiceWorkerChoices, Shown, browser, emulation, fetch, network, with_identity};

    #[derive(Clone)]
    struct TestChoice;

    /// A context's choice goes once the context closes, with what it holds
    /// of its Session's Run, and another context's stays.
    #[test]
    fn a_closed_contexts_choice_goes() {
        let choices = ServiceWorkerChoices::<TestChoice, ()>::default();
        let (closed, open) = (
            browser::BrowserContextID::from("closed"),
            browser::BrowserContextID::from("open"),
        );
        for context in [&closed, &open] {
            choices.record_context(context, TestChoice);
        }

        choices.forget(&closed);

        assert_eq!(
            (
                choices.of(Some(&closed)).is_some(),
                choices.of(Some(&open)).is_some()
            ),
            (false, true)
        );
    }

    /// The hints a Session shows: Edge 156 on Windows.
    fn hints() -> emulation::UserAgentMetadata {
        let brands = |version: &str| {
            Some(vec![
                emulation::UserAgentBrandVersion {
                    brand: "Microsoft Edge".to_owned(),
                    version: version.to_owned(),
                },
                emulation::UserAgentBrandVersion {
                    brand: "Chromium".to_owned(),
                    version: version.to_owned(),
                },
            ])
        };
        emulation::UserAgentMetadata {
            brands: brands("156"),
            full_version_list: brands("156.0.1.2"),
            full_version: Some("156.0.1.2".to_owned()),
            platform: "Windows".to_owned(),
            platform_version: "15.0.0".to_owned(),
            architecture: "x86".to_owned(),
            model: String::new(),
            mobile: false,
            bitness: Some("64".to_owned()),
            wow64: Some(false),
            form_factors: None,
        }
    }

    /// A headless build's script fetch, as the browser paused it.
    fn headless_fetch() -> network::Headers {
        serde_json::from_value(json!({
            "Service-Worker": "script",
            "Accept-Language": "en-US,en;q=0.9",
            "User-Agent": "Mozilla/5.0 (X11; Linux x86_64) HeadlessChrome/156.0.0.0",
            "sec-ch-ua": "\"HeadlessChrome\";v=\"156\"",
            "sec-ch-ua-mobile": "?0",
            "sec-ch-ua-platform": "\"Linux\"",
            "sec-ch-ua-full-version-list": "\"HeadlessChrome\";v=\"156.0.0.0\"",
            "sec-ch-ua-arch": "\"arm\"",
            "sec-ch-ua-form-factors": "\"Desktop\"",
        }))
        .expect("headers as the browser reports them")
    }

    /// The headers sent, by name.
    fn sent(headers: &[fetch::HeaderEntry]) -> Vec<(&str, &str)> {
        let mut sent: Vec<_> = headers
            .iter()
            .map(|header| (header.name.as_str(), header.value.as_str()))
            .collect();
        sent.sort_unstable();
        sent
    }

    /// The fetch of a worker's script sends the user agent, languages and
    /// client hints its Session shows, in place of the browser's own, and
    /// no hint it cannot show.
    #[test]
    fn a_script_fetch_sends_the_identity_its_session_shows() {
        let shown = Shown {
            user_agent: "Mozilla/5.0 (Windows NT 10.0) Edg/156".to_owned(),
            accept_language: Some("fr-FR,fr;q=0.9".to_owned()),
            hints: Some(hints()),
        };

        let headers = with_identity(&headless_fetch(), &shown);

        assert_eq!(
            sent(&headers),
            [
                ("Accept-Language", "fr-FR,fr;q=0.9"),
                ("Service-Worker", "script"),
                ("User-Agent", "Mozilla/5.0 (Windows NT 10.0) Edg/156"),
                (
                    "sec-ch-ua",
                    "\"Microsoft Edge\";v=\"156\", \"Chromium\";v=\"156\""
                ),
                ("sec-ch-ua-arch", "\"x86\""),
                (
                    "sec-ch-ua-full-version-list",
                    "\"Microsoft Edge\";v=\"156.0.1.2\", \"Chromium\";v=\"156.0.1.2\""
                ),
                ("sec-ch-ua-mobile", "?0"),
                ("sec-ch-ua-platform", "\"Windows\""),
            ]
        );
    }

    /// A user agent shown without client hints sends none, and one shown
    /// without languages keeps the browser's.
    #[test]
    fn a_user_agent_without_hints_sends_no_hint() {
        let shown = Shown {
            user_agent: "Mozilla/5.0 (Windows NT 10.0) Firefox/140".to_owned(),
            accept_language: None,
            hints: None,
        };

        let headers = with_identity(&headless_fetch(), &shown);

        assert_eq!(
            sent(&headers),
            [
                ("Accept-Language", "en-US,en;q=0.9"),
                ("Service-Worker", "script"),
                ("User-Agent", "Mozilla/5.0 (Windows NT 10.0) Firefox/140"),
            ]
        );
    }

    /// `Sec-CH-UA-Form-Factors` on a service-worker script fetch is formatted
    /// from `hints.form_factors` as an RFC 8941 structured-field string list,
    /// and omitted when absent or empty; `Sec-CH-UA-WoW64` maps `hints.wow64`.
    #[rstest]
    #[case::single(Some(vec!["Desktop".to_owned()]), Some(false), Some("\"Desktop\""), Some("?0"))]
    #[case::multiple(
        Some(vec!["Mobile".to_owned(), "Tablet".to_owned()]),
        Some(true),
        Some("\"Mobile\", \"Tablet\""),
        Some("?1")
    )]
    #[case::empty_omitted(Some(Vec::new()), Some(false), None, Some("?0"))]
    #[case::none_omitted(None, None, None, None)]
    fn a_script_fetch_formats_form_factors_as_structured_field_string_list(
        #[case] form_factors: Option<Vec<String>>,
        #[case] wow64: Option<bool>,
        #[case] expected_form_factors: Option<&str>,
        #[case] expected_wow64: Option<&str>,
    ) {
        let mut metadata = hints();
        metadata.form_factors = form_factors;
        metadata.wow64 = wow64;
        let shown = Shown {
            user_agent: "Mozilla/5.0 (Windows NT 10.0) Edg/156".to_owned(),
            accept_language: None,
            hints: Some(metadata),
        };
        let paused: network::Headers = serde_json::from_value(json!({
            "Service-Worker": "script",
            "sec-ch-ua-form-factors": "\"Headless\"",
            "sec-ch-ua-wow64": "?0",
        }))
        .expect("headers as the browser reports them");

        let headers = with_identity(&paused, &shown);
        let lookup = |name: &str| {
            headers
                .iter()
                .find(|entry| entry.name == name)
                .map(|entry| entry.value.as_str())
        };

        assert_eq!(lookup("sec-ch-ua-form-factors"), expected_form_factors);
        assert_eq!(lookup("sec-ch-ua-wow64"), expected_wow64);
    }
}
