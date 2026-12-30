//! The Fetch backend Plugin kind (spec #597; ADRs 0033, 0104, 0127 and 0129):
//! its one primitive, `fetch.request`, its process-Plugin and SDK-handler
//! adapters, its driver that enforces the deadline, validates the answer's
//! shape and accounts for every call, and [`FetchBackendTransport`], which
//! plugs a chosen backend into the HTTP fetch driver after checking every
//! target under the page class and the Run's domain policy.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use goodfetch_engine::client::Client;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::framing::Received;
use goodfetch_engine::home::Home;
use goodfetch_engine::lease::LeaseCheck;
use goodfetch_engine::plugin_gate::is_engine_owned_header;
use goodfetch_engine::plugin_host::instance::{CallFailure, CallOptions, PluginInstance};
use goodfetch_engine::plugin_index::PluginIndexStore;
use goodfetch_engine::plugin_kinds::run_plugins::{RunKindPlugin, StartError};
use goodfetch_engine::plugin_kinds::{Accounts, Failure, PluginCall, call_sdk_handler};
use goodfetch_engine::plugin_store::PluginStore;
use goodfetch_engine::run::accounts::RunAccounts;
use goodfetch_engine::secrets::secret_error;
use goodfetch_engine::settings::{Resolved, Values};
use goodfetch_engine::tasks::BlockingThreads;
use goodfetch_engine::{CallError, named};
use goodfetch_page::BrowserRun;
use goodfetch_protocol::catalog::OperationClass;
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::foxhound::fetch::{
    FETCH_BACKEND, FETCH_BACKEND_CAPABILITIES, FETCH_BACKEND_KIND, FETCH_BACKEND_UNAVAILABLE,
    FETCH_HANDLER_FAILED, FETCH_KIND, FETCH_REQUEST, FetchBackendUnavailableDetails,
    FetchHandlerFailedDetails, FetchRequestParams, FetchRequestResult,
};
use goodfetch_protocol::foxhound::session_pool::SESSION_POOL_SOURCES;
use goodfetch_protocol::page::access_mode::BROWSER_ACCESS_MODE;
use goodfetch_protocol::plugin::net::{NetFetchBody, NetFetchHeader};
use goodfetch_protocol::result_document::Outcome;
use goodfetch_protocol::run::PluginConfinement;
use goodfetch_protocol::secrets::placeholders::SECRETS_PLACEHOLDERS;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SESSION_HTTP_CREDENTIALS, SESSION_SOURCE,
    SettingsLayer,
};

use crate::driver::{
    Body, CallFailure as DriverCallFailure, Hop, Reuse, Sending, Sent, Transport, TransportFailure,
};
use crate::proxied::{BackendProxyPermit, Proxied};
use crate::transports::AddressCheck;

/// A boxed future returned by [`FetchBackendPrimitives`].
pub type BackendFuture<'call, T> = Pin<Box<dyn Future<Output = T> + Send + 'call>>;

/// What every Fetch backend implementation fills: the one primitive of the
/// `fetch` kind (`fetch.request`), answered without any of the driver's checks
/// (ADR 0129).
pub trait FetchBackendPrimitives: Send + Sync {
    /// Its name, as `fetch.backend` names it.
    fn name(&self) -> &str;

    /// Answers `fetch.request` for `params`.
    fn request<'call>(
        &'call self,
        params: &'call FetchRequestParams,
    ) -> BackendFuture<'call, Result<Received, CallFailure>>;

    /// Answers `fetch.request` for `params` under `deadline` directly when the
    /// implementation enforces deadlines itself (sending `$/cancel`). Defaults
    /// to `None`, so [`FetchBackendDriver`] enforces `deadline`.
    fn request_under<'call>(
        &'call self,
        params: &'call FetchRequestParams,
        deadline: &'call Deadline,
    ) -> Option<BackendFuture<'call, Result<Received, CallFailure>>> {
        let _ = (params, deadline);
        None
    }
}

/// A Fetch backend implemented by a confined process Plugin.
#[derive(Clone, Debug)]
pub struct ProcessFetchBackend {
    name: String,
    instance: PluginInstance,
    confinement: PluginConfinement,
    lease: Option<Arc<dyn LeaseCheck>>,
}

impl ProcessFetchBackend {
    /// The Fetch backend `name`, which `instance` answers for.
    #[must_use]
    pub fn new(name: String, instance: PluginInstance) -> Self {
        Self {
            name,
            instance,
            confinement: PluginConfinement::Full,
            lease: None,
        }
    }

    /// Records how this Fetch backend instance was confined (`full` or
    /// `reduced`).
    #[must_use]
    pub const fn with_confinement(mut self, confinement: PluginConfinement) -> Self {
        self.confinement = confinement;
        self
    }

    /// Bounds every `fetch.request` call on this backend by `lease`, refusing
    /// calls once the lease ends and never outliving [`LeaseCheck::enclosing`].
    #[must_use]
    pub fn with_lease(mut self, lease: Arc<dyn LeaseCheck>) -> Self {
        self.lease = Some(lease);
        self
    }

    /// How this process Fetch backend instance was confined.
    #[must_use]
    pub const fn confinement(&self) -> PluginConfinement {
        self.confinement
    }

    fn call_options(
        &self,
        params: &FetchRequestParams,
        deadline: Option<&Deadline>,
    ) -> CallOptions {
        let mut options = match deadline {
            Some(deadline) => CallOptions::read(deadline.clone()),
            None => CallOptions::default(),
        };
        if let Ok(url) = url::Url::parse(&params.url) {
            options = options.with_fetch_target(url.origin());
        }
        if let Some(lease) = &self.lease {
            options = options.with_lease(Arc::clone(lease));
        }
        options
    }
}

impl FetchBackendPrimitives for ProcessFetchBackend {
    fn name(&self) -> &str {
        &self.name
    }

    fn request<'call>(
        &'call self,
        params: &'call FetchRequestParams,
    ) -> BackendFuture<'call, Result<Received, CallFailure>> {
        let options = self.call_options(params, None);
        Box::pin(self.instance.call_under(FETCH_REQUEST, params, options))
    }

    fn request_under<'call>(
        &'call self,
        params: &'call FetchRequestParams,
        deadline: &'call Deadline,
    ) -> Option<BackendFuture<'call, Result<Received, CallFailure>>> {
        let options = self.call_options(params, Some(deadline));
        Some(Box::pin(self.instance.call_under(
            FETCH_REQUEST,
            params,
            options,
        )))
    }
}

/// A Fetch backend implemented by an SDK handler on the Run's owning
/// Connection (ADR 0104): sends `fetch.request` with `handler` naming it,
/// cancels with `$/cancel` if the deadline passes, and maps a dropped
/// Connection or unanswered call to `fetch_backend_unavailable`.
#[derive(Clone, Debug)]
pub struct SdkFetchBackend {
    name: String,
    client: Client,
    clock: Clock,
    lease: Option<Arc<dyn LeaseCheck>>,
}

impl SdkFetchBackend {
    /// The SDK-handler Fetch backend `name` served by `client`, timed on
    /// `clock`.
    #[must_use]
    pub fn new(name: String, client: Client, clock: Clock) -> Self {
        Self {
            name,
            client,
            clock,
            lease: None,
        }
    }

    /// Bounds every `fetch.request` call on this backend by `lease`, refusing
    /// calls once the lease ends and never outliving [`LeaseCheck::enclosing`].
    #[must_use]
    pub fn with_lease(mut self, lease: Arc<dyn LeaseCheck>) -> Self {
        self.lease = Some(lease);
        self
    }

    async fn call_client(
        &self,
        params: &FetchRequestParams,
        deadline: Option<&Deadline>,
    ) -> Result<Received, CallFailure> {
        if let Some(lease) = &self.lease
            && let Err(ended) = lease.check()
        {
            return Err(CallFailure::Unavailable(
                lease.withheld(ended, FETCH_REQUEST),
            ));
        }
        let mut wire_params = params.clone();
        wire_params.handler = Some(self.name.clone());
        let enclosing = self.lease.as_deref().and_then(LeaseCheck::enclosing);
        call_sdk_handler(
            &self.client,
            &self.clock,
            FETCH_REQUEST,
            &wire_params,
            (
                deadline.map(|d| (d, WaitedFor::NAVIGATION)),
                enclosing.as_ref(),
            ),
            || unavailable(&self.name),
            (
                FETCH_HANDLER_FAILED.name,
                &[
                    ("backend", &self.name),
                    ("handler", &self.name),
                    ("url", &params.url),
                ],
            ),
        )
        .await
    }
}

impl FetchBackendPrimitives for SdkFetchBackend {
    fn name(&self) -> &str {
        &self.name
    }

    fn request<'call>(
        &'call self,
        params: &'call FetchRequestParams,
    ) -> BackendFuture<'call, Result<Received, CallFailure>> {
        Box::pin(self.call_client(params, None))
    }

    fn request_under<'call>(
        &'call self,
        params: &'call FetchRequestParams,
        deadline: &'call Deadline,
    ) -> Option<BackendFuture<'call, Result<Received, CallFailure>>> {
        Some(Box::pin(self.call_client(params, Some(deadline))))
    }
}

/// A Fetch backend resolved for a Run: either a confined process Plugin or an
/// unconfined SDK handler on the Run's owning Connection.
#[derive(Clone, Debug)]
pub enum RunFetchBackend {
    /// A confined process Plugin instance.
    Process(ProcessFetchBackend),
    /// An unconfined SDK handler served by the Run's owning Client.
    Sdk(SdkFetchBackend),
}

impl RunFetchBackend {
    /// Wraps what `RunPlugins::plugin_of_kind_for_run` resolved for `name`.
    #[must_use]
    pub fn from_resolved(name: String, resolved: RunKindPlugin) -> Self {
        match resolved {
            RunKindPlugin::Process {
                instance,
                confinement,
            } => Self::Process(
                ProcessFetchBackend::new(name, instance).with_confinement(confinement),
            ),
            RunKindPlugin::Sdk { client, clock } => {
                Self::Sdk(SdkFetchBackend::new(name, client, clock))
            }
        }
    }

    /// Bounds every `fetch.request` call on this backend by `lease`.
    #[must_use]
    pub fn with_lease(self, lease: Arc<dyn LeaseCheck>) -> Self {
        match self {
            Self::Process(backend) => Self::Process(backend.with_lease(lease)),
            Self::Sdk(backend) => Self::Sdk(backend.with_lease(lease)),
        }
    }
}

impl FetchBackendPrimitives for RunFetchBackend {
    fn name(&self) -> &str {
        match self {
            Self::Process(backend) => backend.name(),
            Self::Sdk(backend) => backend.name(),
        }
    }

    fn request<'call>(
        &'call self,
        params: &'call FetchRequestParams,
    ) -> BackendFuture<'call, Result<Received, CallFailure>> {
        match self {
            Self::Process(backend) => backend.request(params),
            Self::Sdk(backend) => backend.request(params),
        }
    }

    fn request_under<'call>(
        &'call self,
        params: &'call FetchRequestParams,
        deadline: &'call Deadline,
    ) -> Option<BackendFuture<'call, Result<Received, CallFailure>>> {
        match self {
            Self::Process(backend) => backend.request_under(params, deadline),
            Self::Sdk(backend) => backend.request_under(params, deadline),
        }
    }
}

/// The Fetch backend's driver (ADRs 0033, 0104, 0127 and 0129): calls one
/// implementation under its deadline, checks its `{ status, headers, body }`
/// shape, translates unknown codes and malformed answers into
/// `fetch_handler_failed`, and accounts for every call through [`Accounts`].
pub struct FetchBackendDriver<'a> {
    implementation: &'a dyn FetchBackendPrimitives,
    accounts: &'a dyn Accounts,
    clock: &'a Clock,
    deadline: &'a Deadline,
}

impl<'a> FetchBackendDriver<'a> {
    /// The driver of `implementation`, whose calls go to `accounts` and wait on
    /// `clock` until `deadline`.
    #[must_use]
    pub fn new(
        implementation: &'a dyn FetchBackendPrimitives,
        accounts: &'a dyn Accounts,
        clock: &'a Clock,
        deadline: &'a Deadline,
    ) -> Self {
        Self {
            implementation,
            accounts,
            clock,
            deadline,
        }
    }

    /// Sends one hop `params` through the implementation, charging
    /// `plugin_calls` before it goes and `plugin_time` + Run trace once it
    /// ends.
    ///
    /// # Errors
    ///
    /// The call's [`Failure`]: `limit_reached` when the Run's Usage refuses it,
    /// `deadline_exceeded` once `deadline` passes, the Error code the
    /// implementation answered when the catalog knows it, or
    /// `fetch_handler_failed` for any unknown code or malformed answer.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future abandons the in-flight call (and cancels a process
    /// Plugin or SDK call); a call dropped after starting stays charged in
    /// `plugin_calls` without a `plugin_time` entry.
    pub async fn request(
        &self,
        params: &FetchRequestParams,
    ) -> Result<FetchRequestResult, Failure> {
        let call = PluginCall {
            plugin: self.implementation.name(),
            kind: FETCH_BACKEND_KIND.name,
            method: FETCH_REQUEST,
            class: OperationClass::Read,
            time: 0,
            failed: None,
        };
        self.accounts
            .call_starts(&call)
            .await
            .map_err(Failure::Refused)?;
        let started = self.clock.now();
        let outcome = self.send(params).await;
        if let Err(ref failure) = outcome
            && let Some(entry) = goodfetch_engine::plugin_kinds::handler_failure_entry(
                self.implementation.name(),
                FETCH_REQUEST,
                Some(params.url.as_str()),
                failure,
                FETCH_HANDLER_FAILED.name,
            )
        {
            self.accounts.record_handler_failure(entry).await;
        }
        let failed = outcome.as_ref().err().map(|failure| failure.error().code());
        let ended = call.ended(self.clock.now().duration_since(started), failed);
        match (outcome, self.accounts.call_ended(&ended).await) {
            (Ok(_), Err(refused)) => Err(Failure::Refused(refused)),
            (outcome, _) => outcome,
        }
    }

    async fn send(&self, params: &FetchRequestParams) -> Result<FetchRequestResult, Failure> {
        let on_malformed = || handler_failed(self.implementation.name(), &params.url);
        let received = if let Some(under) = self.implementation.request_under(params, self.deadline)
        {
            under
                .await
                .map_err(|failure| Failure::of(failure, on_malformed))?
        } else {
            self.deadline
                .within(
                    self.clock,
                    WaitedFor::NAVIGATION,
                    self.implementation.request(params),
                )
                .await
                .map_err(Failure::DeadlineExceeded)?
                .map_err(|failure| Failure::of(failure, on_malformed))?
        };
        let result: FetchRequestResult = received.read().map_err(|error| {
            tracing::warn!(
                backend = self.implementation.name(),
                %error,
                "a Fetch backend answered `fetch.request` with an unreadable result"
            );
            Failure::Malformed(on_malformed())
        })?;
        validate_result(self.implementation.name(), &result)
            .map_err(|()| Failure::Malformed(on_malformed()))?;
        Ok(result)
    }
}

/// Checks that a decoded [`FetchRequestResult`] carries a valid HTTP status
/// code (`100..=599`) and well-formed header names and values (no CR, LF or
/// NUL).
fn validate_result(backend: &str, result: &FetchRequestResult) -> Result<(), ()> {
    if !(100..=599).contains(&result.status) {
        tracing::warn!(
            backend,
            status = result.status,
            "a Fetch backend answered `fetch.request` with an invalid HTTP status code"
        );
        return Err(());
    }
    for header in &result.headers {
        let bad_name = header.name.is_empty()
            || header
                .name
                .bytes()
                .any(|byte| byte <= 0x20 || byte >= 0x7f || byte == b':');
        let bad_value = header
            .value
            .bytes()
            .any(|byte| byte == b'\r' || byte == b'\n' || byte == 0);
        if bad_name || bad_value {
            tracing::warn!(
                backend,
                "a Fetch backend answered `fetch.request` with an invalid header"
            );
            return Err(());
        }
    }
    Ok(())
}

/// Validates a non-empty `fetch.backend` setting value so no path traversal or
/// control characters reach the Plugin store.
///
/// # Errors
///
/// A human-readable reason when `name` is empty or contains a path separator,
/// `..`, or control characters.
pub(crate) fn validate_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("cannot be empty; unset `fetch.backend` to use the engine's own client");
    }
    if name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.chars().any(char::is_control)
    {
        return Err("must name a Fetch backend Plugin or registered handler with no path in it");
    }
    Ok(())
}

/// Name of the Fetch backend conformance suite in recorded `ConformanceResult`
/// entries (`conformance/fetch-backend/cases.toml`).
const FETCH_BACKEND_SUITE: &str = "fetch-backend";

/// Verifies that every capability listed in `fetch.backend_capabilities` is
/// proved before a crawl Run starts (ADR 0033; spec #597, issue 1124).
///
/// When `fetch.backend` names a Plugin, each required capability must be
/// recorded as [`Outcome::Proved`] in its `fetch-backend` conformance result
/// (preferring local `plugin test` results over the signed Plugin index).
/// When `fetch.backend` is unset, the engine's own client supplies `http2` and
/// `proxies`, and `tls_impersonation` only under `access.mode: stealth`.
///
/// # Errors
///
/// `capability_unavailable` naming `fetch.backend_capabilities` when any
/// required capability is unproved, failed, or missing.
///
/// # Cancel safety
///
/// Cancel safe. Reads Plugin store metadata without mutating any state.
pub(crate) async fn check_required_capabilities(
    settings: &Resolved,
    home: &Home,
    blocking: &BlockingThreads,
) -> Result<(), CallError> {
    let required: Vec<String> = settings
        .value(&FETCH_BACKEND_CAPABILITIES)
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if required.is_empty() {
        return Ok(());
    }
    let layer = settings
        .effective(&FETCH_BACKEND_CAPABILITIES)
        .map_or(SettingsLayer::Run, |effective| effective.layer);
    let backend_name = settings.value(&FETCH_BACKEND).as_str().map(str::to_owned);
    let Some(backend) = backend_name else {
        let stealth = settings.value(&BROWSER_ACCESS_MODE).as_str() == Some("stealth");
        for capability in required {
            if capability == "tls_impersonation" && !stealth {
                return Err(unproved_capability_error(
                    None,
                    &capability,
                    None,
                    layer,
                    "set `browser.access_mode: stealth` or choose a Fetch backend whose `tls_impersonation` capability is proved",
                ));
            }
        }
        return Ok(());
    };

    let plugins_dir = home.plugins();
    let index_dir = home.plugin_index();
    let lookup_name = backend.clone();
    let outcomes = blocking
        .run(move || fetch_backend_outcomes(&plugins_dir, &index_dir, &lookup_name))
        .await;

    for capability in required {
        let outcome = outcomes
            .as_ref()
            .and_then(|map| map.get(&capability).copied());
        if outcome != Some(Outcome::Proved) {
            let fix = format!(
                "run `goodfetch-foxhound plugin test {backend}` to prove `{capability}` or remove `{capability}` from `fetch.backend_capabilities`"
            );
            return Err(unproved_capability_error(
                Some(&backend),
                &capability,
                outcome,
                layer,
                &fix,
            ));
        }
    }
    Ok(())
}

/// Reads the `fetch-backend` capability outcomes for an installed Fetch
/// backend Plugin, preferring local `plugin test` results over index results.
fn fetch_backend_outcomes(
    plugins_dir: &std::path::Path,
    index_dir: &std::path::Path,
    name: &str,
) -> Option<std::collections::BTreeMap<String, Outcome>> {
    let installed = PluginStore::new(plugins_dir.to_path_buf())
        .resolve(name, &FETCH_KIND)
        .ok()?;
    if let Some(local) = installed
        .conformance
        .iter()
        .find(|result| result.suite == FETCH_BACKEND_SUITE)
    {
        return Some(local.capabilities.clone());
    }
    let digest = installed.digest.as_deref()?;
    let bundle = PluginIndexStore::new(index_dir.to_path_buf())
        .load_bundle()
        .ok()
        .flatten()?;
    let entry = bundle
        .payload
        .plugins
        .iter()
        .find(|entry| entry.name == name && entry.digest == digest)?;
    entry
        .conformance
        .iter()
        .find(|result| result.suite == FETCH_BACKEND_SUITE)
        .map(|result| result.capabilities.clone())
}

fn unproved_capability_error(
    backend: Option<&str>,
    capability: &str,
    outcome: Option<Outcome>,
    layer: SettingsLayer,
    fix: &str,
) -> CallError {
    let status = match outcome {
        Some(Outcome::Failed) => "failed",
        Some(Outcome::Proved) => "proved",
        Some(Outcome::Unproved) | None => "unproved",
    };
    let subject = match backend {
        Some(name) => format!("Fetch backend `{name}`"),
        None => "the engine's HTTP client".to_owned(),
    };
    CallError::new(
        &CAPABILITY_UNAVAILABLE,
        format!(
            "The Run requires Fetch backend capability `{capability}` in {}, but {subject} reports it as `{status}`: {fix}.",
            named::setting(FETCH_BACKEND_CAPABILITIES.name),
        ),
        &CapabilityUnavailableDetails {
            key: FETCH_BACKEND_CAPABILITIES.name.to_owned(),
            layer,
            kind: capability.to_owned(),
            fix: fix.to_owned(),
        },
    )
}

/// Builds `fetch_handler_failed` for a process Plugin whose answer could not be
/// taken (ADR 0127: keeps the Plugin's text out of the error).
#[must_use]
pub fn handler_failed(backend: &str, url: &str) -> CallError {
    CallError::new(
        &FETCH_HANDLER_FAILED,
        format!(
            "The Fetch backend `{backend}` named by {} answered `fetch.request` with what the engine cannot take.",
            named::setting(FETCH_BACKEND.name),
        ),
        &FetchHandlerFailedDetails {
            backend: backend.to_owned(),
            url: url.to_owned(),
            handler: None,
            exception_type: None,
            exception_message: None,
            exception_stack: None,
        },
    )
}

/// Builds `fetch_backend_unavailable` for a Fetch backend no one answers for.
#[must_use]
pub fn unavailable(backend: &str) -> CallError {
    CallError::new(
        &FETCH_BACKEND_UNAVAILABLE,
        format!(
            "No Fetch backend answers for `{backend}`, which {} names.",
            named::setting(FETCH_BACKEND.name),
        ),
        &FetchBackendUnavailableDetails {
            backend: backend.to_owned(),
        },
    )
}

/// A `driver::Transport` adapter backed by the Run's configured Fetch backend
/// (process Plugin or SDK handler). Checks every target under the page class,
/// domain policy and resolved-address check before the backend ever sees it
/// (ADR 0033; stories 7-201 and 7-202).
#[derive(Clone)]
pub(crate) struct FetchBackendTransport {
    name: String,
    run: Arc<BrowserRun>,
    settings: Resolved,
    addresses: AddressCheck,
    timeout: Deadline,
    fallback: Arc<dyn Transport>,
    session_proxy: Option<Arc<Proxied>>,
    lease: Option<Arc<dyn LeaseCheck>>,
    authenticated_session: bool,
}

impl FetchBackendTransport {
    /// Creates a transport that delegates every allowed hop to the Fetch
    /// backend `name` for `run`, falling back to `fallback` (the engine's own
    /// client) when a third-party backend requests `target_connections` without
    /// Operator policy approval (ADR 0033, issue 1108) or when the Session
    /// carries login or HTTP credentials (story 7-205).
    pub(crate) fn new(
        name: String,
        run: Arc<BrowserRun>,
        settings: Resolved,
        addresses: AddressCheck,
        timeout: Deadline,
        fallback: Arc<dyn Transport>,
        session_proxy: Option<Arc<Proxied>>,
    ) -> Self {
        let authenticated_session = resolved_carries_session_credentials(&settings);
        Self {
            name,
            run,
            settings,
            addresses,
            timeout,
            fallback,
            session_proxy,
            lease: None,
            authenticated_session,
        }
    }

    /// Returns a clone bound to a Session's address check, optional proxy and
    /// engine fallback transport.
    pub(crate) fn for_session(
        &self,
        addresses: AddressCheck,
        session_proxy: Option<Arc<Proxied>>,
        fallback: Arc<dyn Transport>,
    ) -> Self {
        Self {
            addresses,
            fallback,
            session_proxy,
            ..self.clone()
        }
    }

    /// Returns a clone bound to an attempt's lease and Label settings so every
    /// `fetch.request` call refuses once the lease ends, never outlives its
    /// enclosing bound (ADRs 0033 and 0080), and bypasses the Fetch backend
    /// whenever the Label sets `session.source` or `session.http_credentials`
    /// (story 7-205).
    pub(crate) fn for_attempt(&self, lease: Arc<dyn LeaseCheck>, label_settings: &Values) -> Self {
        Self {
            lease: Some(lease),
            authenticated_session: self.authenticated_session
                || values_carry_session_credentials(label_settings),
            ..self.clone()
        }
    }

    /// The engine's own HTTP transport behind this backend, used when a request
    /// must bypass the Fetch backend (such as an Effect sent through
    /// `page.request`, ADR 0106).
    pub(crate) fn fallback(&self) -> Arc<dyn Transport> {
        Arc::clone(&self.fallback)
    }
}

impl Transport for FetchBackendTransport {
    fn send<'a>(&'a self, hop: &'a Hop, reuse: Reuse) -> Sending<'a, Sent> {
        Box::pin(async move {
            // A Fetch backend (process Plugin or program's own SDK handler) is
            // never handed a logged-in Session, a `session.http_credentials`
            // Session, or a Secret/credential-bearing hop: route any such hop
            // through the engine's own HTTP client (ADRs 0033, 0092 and 0104;
            // stories 7-205 and 7-207). Anonymous Sessions' ordinary cookies
            // from `WithJar` ARE forwarded.
            if self.authenticated_session || hop_carries_credentials(hop) {
                return self.fallback.send(hop, reuse).await;
            }

            // Check target URL under the page class, domain policy and
            // resolved-address check BEFORE starting or calling the backend.
            self.addresses
                .check(&hop.url)
                .await
                .map_err(TransportFailure::Egress)?;

            // A third-party Fetch backend that declares `target_connections`
            // without Operator policy approval does not carry the request:
            // the engine fetches the target itself (ADR 0033, issue 1108).
            if self
                .run
                .plugins
                .plugin_lacks_target_connections(&self.name, &FETCH_KIND, Some(&self.settings))
                .await
            {
                return self.fallback.send(hop, reuse).await;
            }

            let (proxy, proxy_permit, forwarded) = match &self.session_proxy {
                Some(proxied) => match proxied.proxy_for_backend(&hop.url).await? {
                    BackendProxyPermit::None => (None, None, false),
                    BackendProxyPermit::Plain {
                        url,
                        permit,
                        forwarded,
                    } => (Some(url), Some(permit), forwarded),
                    BackendProxyPermit::Credentialed => {
                        return self.fallback.send(hop, reuse).await;
                    }
                },
                None => (None, None, false),
            };

            let resolved = self
                .run
                .plugins
                .plugin_of_kind_for_run(
                    &self.name,
                    &FETCH_KIND,
                    Some(&self.settings),
                    self.run.keys.secrets(),
                    unavailable,
                )
                .await
                .map_err(|error| {
                    let call_error = match error {
                        StartError::Refused(error) => error,
                        StartError::Secret(error) => secret_error(&error),
                    };
                    TransportFailure::Backend(DriverCallFailure(call_error))
                })?;

            let mut backend = RunFetchBackend::from_resolved(self.name.clone(), resolved);
            if let Some(lease) = &self.lease {
                backend = backend.with_lease(Arc::clone(lease));
            }
            let params = FetchRequestParams {
                url: hop.url.as_str().to_owned(),
                method: hop.method.as_str().to_owned(),
                headers: forwarded_headers(&hop.headers),
                body: hop
                    .body
                    .as_ref()
                    .map(|bytes| NetFetchBody::new(bytes.to_vec())),
                proxy,
                handler: None,
            };

            let clock = self.run.identity.clock();
            let accounts = RunAccounts {
                identity: &self.run.identity,
                charging: &self.run.charging,
                trace: &self.run.trace,
            };
            let result = FetchBackendDriver::new(&backend, &accounts, &clock, &self.timeout)
                .request(&params)
                .await
                .map_err(|failure| {
                    TransportFailure::Backend(DriverCallFailure(failure.into_error()))
                })?;

            let headers: crate::headers::Headers = result
                .headers
                .into_iter()
                .map(|header| (header.name.to_ascii_lowercase(), header.value))
                .collect();
            if let (Some(proxied), Some(permit)) = (&self.session_proxy, proxy_permit) {
                proxied
                    .classify_backend_response(hop.url.as_str(), result.status, &headers, permit)
                    .await?;
            }
            Ok(Sent {
                status: result.status,
                headers,
                body: Box::new(WholeBody(Some(Bytes::from(result.body.into_bytes())))),
                reused: false,
                decoded: false,
                certificate_exception: None,
                custom_tls: false,
                origin: None,
                forwarded,
            })
        })
    }

    fn presents(&self, url: &url::Url) -> crate::headers::Headers {
        self.fallback.presents(url)
    }

    fn sign(&self, url: &url::Url) -> Option<goodfetch_engine::request_signing::SignedHeaders> {
        self.fallback.sign(url)
    }

    fn proxy(&self) -> Option<url::Url> {
        self.fallback.proxy()
    }

    fn resend_trace(&self) -> Option<&goodfetch_engine::run_trace::RequestLog> {
        self.fallback.resend_trace()
    }

    fn run_trace(&self) -> Option<&goodfetch_engine::run_trace::RunTrace> {
        Some(&self.run.trace)
    }

    fn resend_charging(
        &self,
        url: &url::Url,
    ) -> Option<(&goodfetch_engine::ledger::RunCharging, Option<&str>)> {
        self.fallback.resend_charging(url)
    }
}

/// Strips connection, framing, and `proxy-*` headers the engine owns itself on
/// `net.fetch` before passing `hop.headers` into a Fetch backend's
/// `fetch.request` call so a backend forwarding headers back to `net.fetch` is
/// not refused with `plugin_call_back_refused` (ADR 0033; issue 2536).
fn forwarded_headers(headers: &crate::headers::Headers) -> Vec<NetFetchHeader> {
    headers
        .iter()
        .filter(|(name, _)| !is_engine_owned_header(name))
        .map(|(name, value)| NetFetchHeader {
            name: name.to_owned(),
            value: value.to_owned(),
        })
        .collect()
}

/// Whether `resolved` configures a logged-in Session (`session.source`,
/// `session.pool.sources`) or HTTP credentials (`session.http_credentials`),
/// which must never cross into a Fetch backend (story 7-205, story 6-252).
fn resolved_carries_session_credentials(resolved: &Resolved) -> bool {
    !resolved.value(&SESSION_SOURCE).is_null()
        || resolved
            .value(&SESSION_POOL_SOURCES)
            .as_array()
            .is_some_and(|entries| !entries.is_empty())
        || resolved
            .value(&SESSION_HTTP_CREDENTIALS)
            .as_array()
            .is_some_and(|entries| !entries.is_empty())
}

/// Whether a Label's `session.*` or `secrets.placeholders` overrides make its
/// Session pool carry account credentials, which must never cross into a Fetch
/// backend (ADRs 0033 and 0104; stories 4-110, 4-112, 6-252 and 7-205).
fn values_carry_session_credentials(values: &Values) -> bool {
    values
        .get(SESSION_SOURCE.name)
        .is_some_and(|v| !v.is_null())
        || values
            .get(SESSION_POOL_SOURCES.name)
            .and_then(serde_json::Value::as_array)
            .is_some_and(|entries| !entries.is_empty())
        || values
            .get(SESSION_HTTP_CREDENTIALS.name)
            .and_then(serde_json::Value::as_array)
            .is_some_and(|entries| !entries.is_empty())
        || values
            .get(SECRETS_PLACEHOLDERS.name)
            .and_then(serde_json::Value::as_object)
            .is_some_and(|entries| !entries.is_empty())
}

/// Whether `hop` carries authorization headers or URL credentials that must
/// never be handed to an outside or program Fetch backend (ADRs 0033, 0092 and
/// 0104). Ordinary `Cookie` headers on an anonymous Session are allowed so
/// `WithJar` cookies pass through the Fetch backend (story 7-207); logged-in
/// Sessions bypass via `authenticated_session` (story 7-205).
fn hop_carries_credentials(hop: &Hop) -> bool {
    if !hop.url.username().is_empty() || hop.url.password().is_some() {
        return true;
    }
    hop.headers.iter().any(|(name, _)| {
        name.eq_ignore_ascii_case("authorization")
            || name.eq_ignore_ascii_case("proxy-authorization")
    })
}

/// A whole body returned by a Fetch backend, handed to the fetch driver in one
/// chunk.
struct WholeBody(Option<Bytes>);

impl Body for WholeBody {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        let chunk = self.0.take().filter(|bytes| !bytes.is_empty());
        Box::pin(async move { Ok(chunk) })
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "tests run on the test Clock and Tokio's paused clock (ADR 0059)"
)]
#[expect(
    clippy::disallowed_types,
    reason = "unit-test call recorder held for one push, never across an `.await` (ADR 0060)"
)]
mod tests {
    use std::sync::Mutex;

    use goodfetch_engine::CallError;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::deadline::Deadline;
    use goodfetch_engine::framing::Received;
    use goodfetch_engine::plugin_host::instance::CallFailure;
    use goodfetch_engine::plugin_kinds::{Accounts, Failure, PluginCall};
    use goodfetch_protocol::foxhound::fetch::{
        FETCH_HANDLER_FAILED, FetchRequestParams, FetchRequestResult,
    };
    use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
    use goodfetch_protocol::plugin::net::{NetFetchBody, NetFetchHeader, PLUGIN_FETCH_FAILED};
    use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_NAVIGATION};
    use goodfetch_protocol::usage::LIMIT_REACHED;
    use goodfetch_test_support::capturing;
    use rstest::rstest;
    use serde_json::{Map, Value, json};
    use tracing::Level;

    use super::{BackendFuture, FetchBackendDriver, FetchBackendPrimitives, validate_name};

    type Accounted<'a> = std::pin::Pin<Box<dyn Future<Output = Result<(), CallError>> + Send + 'a>>;

    #[derive(Default)]
    struct RecordedAccounts {
        refuse_start: bool,
        calls: Mutex<Vec<(&'static str, Value)>>,
    }

    impl Accounts for RecordedAccounts {
        fn call_starts<'call>(&'call self, call: &'call PluginCall<'call>) -> Accounted<'call> {
            self.calls
                .lock()
                .unwrap()
                .push(("starts", serde_json::to_value(call).unwrap()));
            let refused = self.refuse_start.then(|| {
                CallError::new(
                    &LIMIT_REACHED,
                    "Limit on plugin_calls reached.".to_owned(),
                    &json!({}),
                )
            });
            Box::pin(async move { refused.map_or(Ok(()), Err) })
        }

        fn call_ended<'call>(&'call self, call: &'call PluginCall<'call>) -> Accounted<'call> {
            self.calls
                .lock()
                .unwrap()
                .push(("ended", serde_json::to_value(call).unwrap()));
            Box::pin(async { Ok(()) })
        }
    }

    struct StubBackend {
        name: String,
        answer: Result<Value, CallFailure>,
    }

    impl FetchBackendPrimitives for StubBackend {
        fn name(&self) -> &str {
            &self.name
        }

        fn request<'call>(
            &'call self,
            _params: &'call FetchRequestParams,
        ) -> BackendFuture<'call, Result<Received, CallFailure>> {
            let reply = match &self.answer {
                Ok(value) => Ok(Received::of_json(value.to_string())),
                Err(failure) => Err(failure.clone()),
            };
            Box::pin(async move { reply })
        }
    }

    fn sample_params() -> FetchRequestParams {
        FetchRequestParams {
            url: "https://catalog.test/item/1".to_owned(),
            method: "GET".to_owned(),
            headers: vec![NetFetchHeader {
                name: "accept".to_owned(),
                value: "text/html".to_owned(),
            }],
            body: None,
            proxy: None,
            handler: None,
        }
    }

    fn run_driver(
        answer: Result<Value, CallFailure>,
        accounts: &RecordedAccounts,
    ) -> (Result<FetchRequestResult, Failure>, String) {
        let (subscriber, log) = capturing(&[
            ("goodfetch_fetch_tier::backend", Level::WARN),
            ("goodfetch_engine::plugin_kinds", Level::WARN),
        ]);
        let _guard = tracing::subscriber::set_default(subscriber);
        let outcome = goodfetch_test_support::runtime().block_on(async {
            let clock = Clock::paused(std::time::SystemTime::UNIX_EPOCH);
            let deadline = Deadline::given(&TIMEOUT_NAVIGATION, 5_000, SettingsLayer::Default);
            let stub = StubBackend {
                name: "toy-fetch".to_owned(),
                answer,
            };
            FetchBackendDriver::new(&stub, accounts, &clock, &deadline)
                .request(&sample_params())
                .await
        });
        (outcome, String::from_utf8(log.written()).unwrap())
    }

    /// Covers: story:7-201
    #[test]
    fn valid_answer_decodes_and_accounts_as_read_on_fetch_kind() {
        let accounts = RecordedAccounts::default();
        let body = NetFetchBody::new(b"<h1>Kettle</h1>".to_vec());
        let wire = json!({
            "status": 200,
            "headers": [{ "name": "Content-Type", "value": "text/html" }],
            "body": body,
        });

        let (outcome, _log) = run_driver(Ok(wire), &accounts);
        let result = outcome.expect("valid fetch.request result");
        assert_eq!(result.status, 200);
        assert_eq!(result.body.bytes(), b"<h1>Kettle</h1>");

        let recorded = accounts.calls.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].0, "starts");
        assert_eq!(recorded[0].1["plugin"], json!("toy-fetch"));
        assert_eq!(recorded[0].1["kind"], json!("fetch"));
        assert_eq!(recorded[0].1["method"], json!("fetch.request"));
        assert_eq!(recorded[0].1["class"], json!("read"));
        assert_eq!(recorded[1].0, "ended");
        assert_eq!(recorded[1].1["failed"], Value::Null);
    }

    /// Unknown catalog Error codes and malformed results become
    /// `fetch_handler_failed`, logging the plugin's text at `warn` without
    /// leaking it into the user-facing error.
    ///
    /// Covers: story:7-201
    #[rstest]
    #[case::unknown_code(Err(CallFailure::Answered(ErrorObject {
        code: -32000,
        message: "canary unknown error text".to_owned(),
        data: ErrorData {
            code: "no_such_backend_code".to_owned(),
            retryable: false,
            details: Map::new(),
        },
    })), "canary unknown error text")]
    #[case::unknown_field(Ok(json!({
        "status": 200,
        "headers": [],
        "body": "",
        "extra_field": "nope",
    })), "extra_field")]
    #[case::missing_headers(Ok(json!({
        "status": 200,
        "body": "",
    })), "headers")]
    #[case::bad_base64_body(Ok(json!({
        "status": 200,
        "headers": [],
        "body": "not valid base64!!!",
    })), "Base64")]
    #[case::status_out_of_range(Ok(json!({
        "status": 999,
        "headers": [],
        "body": "",
    })), "invalid HTTP status")]
    #[case::header_with_crlf(Ok(json!({
        "status": 200,
        "headers": [{ "name": "x-bad", "value": "a\r\nb" }],
        "body": "",
    })), "invalid header")]
    fn unknown_code_and_malformed_answers_become_fetch_handler_failed(
        #[case] answer: Result<Value, CallFailure>,
        #[case] logged: &str,
    ) {
        let accounts = RecordedAccounts::default();
        let (outcome, log) = run_driver(answer, &accounts);
        let failure = outcome.expect_err("malformed or unknown code must fail");
        assert!(matches!(failure, Failure::Malformed(_)));
        let error = failure.error();
        assert_eq!(error.code(), FETCH_HANDLER_FAILED.name);
        assert!(
            !error.message().contains("canary unknown error text"),
            "plugin error text must not leak into fetch_handler_failed message"
        );
        assert!(
            log.contains(logged),
            "expected warning log to contain {logged:?}, got: {log}"
        );
    }

    #[test]
    fn known_catalog_error_code_is_preserved() {
        let accounts = RecordedAccounts::default();
        let answer = Err(CallFailure::Answered(ErrorObject {
            code: -32000,
            message: "Upstream connection refused.".to_owned(),
            data: ErrorData {
                code: PLUGIN_FETCH_FAILED.name.to_owned(),
                retryable: true,
                details: Map::new(),
            },
        }));
        let (outcome, _log) = run_driver(answer, &accounts);
        let failure = outcome.expect_err("known catalog error fails");
        assert!(matches!(failure, Failure::Answered(_)));
        assert_eq!(failure.error().code(), PLUGIN_FETCH_FAILED.name);
    }

    #[test]
    fn refused_start_short_circuits_without_calling_backend() {
        let accounts = RecordedAccounts {
            refuse_start: true,
            ..RecordedAccounts::default()
        };
        let (outcome, _log) = run_driver(
            Ok(json!({ "status": 200, "headers": [], "body": "" })),
            &accounts,
        );
        let failure = outcome.expect_err("limit_reached must refuse");
        assert!(matches!(failure, Failure::Refused(_)));
        assert_eq!(failure.error().code(), LIMIT_REACHED.name);
        assert_eq!(accounts.calls.lock().unwrap().len(), 1);
    }

    #[rstest]
    #[case::valid("toy-fetch", true)]
    #[case::empty("", false)]
    #[case::dotdot("..", false)]
    #[case::slash("a/b", false)]
    #[case::backslash("a\\b", false)]
    #[case::control("bad\nname", false)]
    fn backend_name_validation(#[case] name: &str, #[case] ok: bool) {
        assert_eq!(validate_name(name).is_ok(), ok);
    }

    /// A POST crawl request carried by a Fetch backend is still accounted as
    /// `OperationClass::Read` (ADR 0106; story:7-233).
    ///
    /// Covers: story:7-233
    #[test]
    fn post_crawl_request_accounts_as_read_in_driver() {
        let accounts = RecordedAccounts::default();
        let body = NetFetchBody::new(b"{\"items\":[]}".to_vec());
        let wire = json!({
            "status": 200,
            "headers": [{ "name": "Content-Type", "value": "application/json" }],
            "body": body,
        });
        let outcome = goodfetch_test_support::runtime().block_on(async {
            let clock = Clock::paused(std::time::SystemTime::UNIX_EPOCH);
            let deadline = Deadline::given(&TIMEOUT_NAVIGATION, 5_000, SettingsLayer::Default);
            let stub = StubBackend {
                name: "toy-fetch".to_owned(),
                answer: Ok(wire),
            };
            let mut params = sample_params();
            params.method = "POST".to_owned();
            params.body = Some(NetFetchBody::new(b"{\"query\":\"{ products }\"}".to_vec()));
            FetchBackendDriver::new(&stub, &accounts, &clock, &deadline)
                .request(&params)
                .await
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        let recorded = accounts.calls.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].1["class"], json!("read"));
    }

    #[derive(Debug)]
    struct TestLease {
        enclosing: goodfetch_engine::deadline::Enclosing,
        ended: std::sync::atomic::AtomicBool,
    }

    impl goodfetch_engine::lease::LeaseCheck for TestLease {
        fn check(&self) -> Result<(), goodfetch_engine::lease::LeaseEnded> {
            if self.ended.load(std::sync::atomic::Ordering::Relaxed) {
                Err(goodfetch_engine::lease::LeaseEnded::Lost)
            } else {
                Ok(())
            }
        }

        fn withheld(&self, ended: goodfetch_engine::lease::LeaseEnded, method: &str) -> CallError {
            CallError::new(
                &goodfetch_protocol::connection::CALL_CANCELLED,
                format!("lease {ended}: `{method}` withheld"),
                &(),
            )
        }

        fn enclosing(&self) -> Option<goodfetch_engine::deadline::Enclosing> {
            Some(self.enclosing.clone())
        }
    }

    struct InMemoryFetchPeer {
        lines: tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    }

    impl InMemoryFetchPeer {
        fn new(peer: goodfetch_engine::plugin_host::instance::InMemoryPeer) -> Self {
            use tokio::io::AsyncBufReadExt as _;
            let (reader, _unused_writer) = tokio::io::split(peer.from_engine);
            let (_unused_reader, to_engine) = tokio::io::split(peer.to_engine);
            Self {
                lines: tokio::io::BufReader::new(reader).lines(),
                writer: to_engine,
            }
        }

        async fn read(&mut self) -> Value {
            loop {
                let line = self
                    .lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("engine closed peer stream unexpectedly");
                let msg: Value = serde_json::from_str(&line).unwrap();
                if msg["method"] != json!("$/ping") {
                    return msg;
                }
            }
        }

        async fn accept_hello(&mut self) {
            use tokio::io::AsyncWriteExt as _;
            let hello = self.read().await;
            assert_eq!(hello["method"], json!("hello"));
            let mut reply = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": hello["id"],
                "result": {
                    "protocol_version": "0.1",
                    "name": "hung-fetch",
                    "version": "1.0.0",
                    "kinds": [{ "kind": "fetch", "capabilities": ["transport"] }],
                    "network_level": "none",
                },
            }))
            .unwrap();
            reply.push(b'\n');
            self.writer.write_all(&reply).await.unwrap();
            self.writer.flush().await.unwrap();
        }
    }

    fn start_in_memory_fetch(
        owner: &goodfetch_engine::tasks::TaskOwner,
        clock: Clock,
    ) -> (super::PluginInstance, InMemoryFetchPeer) {
        let manifest_json = json!({
            "manifest_version": "0.1",
            "name": "hung-fetch",
            "version": "1.0.0",
            "kinds": ["fetch"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "plugin",
            "network_level": "none",
        });
        let manifest =
            goodfetch_protocol::plugin::PluginManifest::read(manifest_json.to_string().as_bytes())
                .unwrap();
        let settings = goodfetch_engine::settings::resolve(
            &goodfetch_engine::settings::Layers::default(),
            goodfetch_protocol::catalog::Product::Foxhound,
            goodfetch_protocol::catalog::Product::Foxhound,
        )
        .unwrap();
        let fetch = goodfetch_engine::plugin_gate::PluginFetch::of(
            &settings,
            "hung-fetch",
            clock,
            owner.blocking_threads(),
        )
        .unwrap();
        let (instance, peer) = super::PluginInstance::start_in_memory(
            owner,
            goodfetch_engine::plugin_host::instance::InMemoryPlugin {
                manifest,
                product: goodfetch_protocol::catalog::Product::Foxhound,
                fetch: super::Arc::new(fetch),
                clock,
                spend: None,
            },
            goodfetch_engine::plugin_host::instance::Scope::Task(None),
        );
        (instance, InMemoryFetchPeer::new(peer))
    }

    /// A hung Fetch backend fails with `deadline_exceeded` naming the tier's
    /// request timeout (`timeout.navigation`) and receives `$/cancel`.
    #[tokio::test(start_paused = true)]
    async fn hung_process_backend_fails_deadline_exceeded_naming_tier_timeout_and_sends_cancel() {
        let clock = Clock::paused(std::time::SystemTime::UNIX_EPOCH);
        let root = goodfetch_engine::tasks::TaskOwner::root(
            goodfetch_engine::tasks::BlockingPolicy::Threads,
        );
        let (instance, mut peer) = start_in_memory_fetch(&root, clock);
        peer.accept_hello().await;

        let backend = super::ProcessFetchBackend::new("hung-fetch".to_owned(), instance.clone());
        let accounts = RecordedAccounts::default();
        let deadline = Deadline::given(&TIMEOUT_NAVIGATION, 500, SettingsLayer::Run);
        let (tx, rx) = tokio::sync::oneshot::channel();
        root.spawn(async move {
            let result = FetchBackendDriver::new(&backend, &accounts, &clock, &deadline)
                .request(&sample_params())
                .await;
            let _ = tx.send(result);
        });

        let req = peer.read().await;
        assert_eq!(req["method"], json!("fetch.request"));

        tokio::time::advance(std::time::Duration::from_millis(501)).await;
        let outcome = rx.await.unwrap();
        let Err(Failure::DeadlineExceeded(error)) = outcome else {
            panic!("expected DeadlineExceeded, got {outcome:?}");
        };
        assert_eq!(error.code(), "deadline_exceeded");
        assert_eq!(
            error.details().map(|d| d["limit"]["key"].clone()),
            Some(json!("timeout.navigation")),
            "{error:?}"
        );

        let cancel = peer.read().await;
        assert_eq!(cancel["method"], json!("$/cancel"), "{cancel}");
        assert_eq!(cancel["params"]["call_id"], req["id"], "{cancel}");
        assert_eq!(cancel["params"]["deadline"], json!(true), "{cancel}");

        instance.stop().await;
        root.stop().await;
    }

    /// A hung Fetch backend never outlives the work item's lease: it is
    /// cancelled with `$/cancel` at the lease's end even when
    /// `timeout.navigation` is much longer, and once the lease ends any new
    /// `fetch.request` is withheld immediately without sending.
    #[tokio::test(start_paused = true)]
    async fn hung_process_backend_never_outlives_enclosing_lease_and_withholds_after_lease_ends() {
        let clock = Clock::paused(std::time::SystemTime::UNIX_EPOCH);
        let root = goodfetch_engine::tasks::TaskOwner::root(
            goodfetch_engine::tasks::BlockingPolicy::Threads,
        );
        let (instance, mut peer) = start_in_memory_fetch(&root, clock);
        peer.accept_hello().await;

        let lease_end = clock.now() + std::time::Duration::from_millis(5_000);
        let enclosing = goodfetch_engine::deadline::Enclosing::new(
            &Deadline::given(
                &goodfetch_protocol::settings::TIMEOUT_HOOK,
                5_000,
                SettingsLayer::Run,
            ),
            goodfetch_protocol::connection::EnclosingCall {
                operation: "crawl_request.handle".to_owned(),
                call_id: goodfetch_protocol::jsonrpc::RequestId::Number(1),
            },
            move || lease_end,
        );
        let lease = super::Arc::new(TestLease {
            enclosing,
            ended: std::sync::atomic::AtomicBool::new(false),
        });

        let backend = super::ProcessFetchBackend::new("hung-fetch".to_owned(), instance.clone())
            .with_lease(super::Arc::clone(&lease) as _);
        let accounts = RecordedAccounts::default();
        let deadline = Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Default);
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let backend = backend.clone();
            root.spawn(async move {
                let result = FetchBackendDriver::new(&backend, &accounts, &clock, &deadline)
                    .request(&sample_params())
                    .await;
                let _ = tx.send(result);
            });
        }

        let req = peer.read().await;
        assert_eq!(req["method"], json!("fetch.request"));

        tokio::time::advance(std::time::Duration::from_millis(5_001)).await;
        let outcome = rx.await.unwrap();
        let Err(Failure::DeadlineExceeded(error)) = outcome else {
            panic!("expected DeadlineExceeded from enclosing lease, got {outcome:?}");
        };
        assert_eq!(error.code(), "deadline_exceeded");
        assert_eq!(
            error.details().map(|d| d["ended_by"]["operation"].clone()),
            Some(json!("crawl_request.handle")),
            "{error:?}"
        );

        let cancel = peer.read().await;
        assert_eq!(cancel["method"], json!("$/cancel"), "{cancel}");
        assert_eq!(cancel["params"]["call_id"], req["id"], "{cancel}");
        assert_eq!(cancel["params"]["deadline"], json!(true), "{cancel}");

        // Once the lease has ended, a new fetch.request is withheld immediately.
        lease
            .ended
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let accounts_after = RecordedAccounts::default();
        let deadline_after = Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Default);
        let withheld = FetchBackendDriver::new(&backend, &accounts_after, &clock, &deadline_after)
            .request(&sample_params())
            .await;
        assert!(
            matches!(withheld, Err(Failure::Ended(_))),
            "expected withheld call after lease ended, got {withheld:?}"
        );

        instance.stop().await;
        root.stop().await;
    }

    type SdkLines =
        tokio::io::Lines<tokio::io::BufReader<goodfetch_engine::transport::ConnectionReader>>;

    const CAPTURE_CLIENT: goodfetch_protocol::catalog::Operation =
        goodfetch_protocol::catalog::Operation {
            name: "test.capture_client",
            description: "Captures the Connection's Client handle.",
            class: goodfetch_protocol::catalog::OperationClass::Read,
            kind: goodfetch_protocol::catalog::OperationKind::RoundTrip,
            reach: goodfetch_protocol::catalog::Reach::AllSurfaces,
            params: goodfetch_protocol::catalog::schema_of::<Value>,
            result: goodfetch_protocol::catalog::schema_of::<Value>,
            events: &[],
            cancellable: true,
            input: None,
            bound: None,
            stability: goodfetch_protocol::catalog::Stability::Experimental,
            deprecated: None,
            arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
        };

    async fn read_sdk_line(lines: &mut SdkLines) -> Value {
        let line = lines
            .next_line()
            .await
            .unwrap()
            .expect("engine closed SDK connection unexpectedly");
        serde_json::from_str(&line).unwrap()
    }

    async fn write_sdk_line(
        writer: &mut goodfetch_engine::transport::ConnectionWriter,
        msg: &Value,
    ) {
        use tokio::io::AsyncWriteExt as _;
        let mut bytes = serde_json::to_vec(msg).unwrap();
        bytes.push(b'\n');
        writer.write_all(&bytes).await.unwrap();
        writer.flush().await.unwrap();
    }

    struct SdkTestPeer {
        _env: goodfetch_test_support::TestEnv,
        client: goodfetch_engine::client::Client,
        lines: SdkLines,
        writer: goodfetch_engine::transport::ConnectionWriter,
        server: tokio::task::JoinHandle<()>,
    }

    async fn spawn_in_memory_engine(
        env: &goodfetch_test_support::TestEnv,
        clock: Clock,
        contribution: goodfetch_engine::Contribution,
    ) -> (
        goodfetch_engine::transport::ConnectionWriter,
        tokio::io::Lines<tokio::io::BufReader<goodfetch_engine::transport::ConnectionReader>>,
        tokio::task::JoinHandle<()>,
    ) {
        use goodfetch_engine::entropy::Entropy;
        use goodfetch_engine::home::{Home, RunStateLocation};
        use goodfetch_engine::politeness::PolitenessOptions;
        use goodfetch_engine::run_state::RunStateOptions;
        use goodfetch_engine::secrets::Keychain;
        use goodfetch_engine::tasks::BlockingPolicy;
        use goodfetch_engine::transport::{self, Network};
        use goodfetch_engine::{Channel, Composition, Dependencies, Engine, Identity};
        use goodfetch_protocol::catalog::Product;
        use goodfetch_protocol::connection::ProductVersion;
        use tokio::io::AsyncBufReadExt as _;

        let engine = Engine::new(
            Identity {
                product: Product::Foxhound,
                product_version: ProductVersion::parse("1.4.0").unwrap(),
                channel: Channel::CratesIo,
            },
            &Composition::default()
                .with(goodfetch_engine::contribution())
                .with(contribution),
        )
        .unwrap();
        let dependencies = Dependencies {
            environment: std::collections::BTreeMap::new(),
            keychain: Keychain::absent(),
            home: Home::new(env.home().to_path_buf()),
            clock,
            entropy: Entropy::seeded(1),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
        };
        let (network, dialer) = transport::in_memory();
        let server = tokio::spawn(async move {
            engine
                .run_attached(Network::InMemory(network), dependencies)
                .await
                .unwrap();
        });
        let (reader, writer) = dialer.connect().await.unwrap().split();
        (writer, tokio::io::BufReader::new(reader).lines(), server)
    }

    impl SdkTestPeer {
        async fn start(clock: Clock) -> Self {
            use goodfetch_engine::{CallContext, Contribution, Handler};

            let env = goodfetch_test_support::TestEnv::new();
            let (client_tx, client_rx) = tokio::sync::oneshot::channel();
            let slot = super::Arc::new(Mutex::new(Some(client_tx)));
            let capture = Contribution::new("test").with_handler(Handler::new(
                &CAPTURE_CLIENT,
                move |_: Value, context: CallContext| {
                    let slot = super::Arc::clone(&slot);
                    async move {
                        if let Some(tx) = slot.lock().unwrap().take() {
                            let _ = tx.send(context.client().clone());
                        }
                        Ok::<Value, CallError>(json!({ "ok": true }))
                    }
                },
            ));
            let (mut writer, mut lines, server) =
                spawn_in_memory_engine(&env, clock, capture).await;

            write_sdk_line(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "hello",
                    "params": {
                        "protocol_version": "0.1",
                        "surface": "rust",
                        "needs": "foxhound",
                        "product_version": "1.4.0",
                        "handlers": { "fetch": ["sdk-fetch"] },
                    },
                }),
            )
            .await;
            let hello_reply = read_sdk_line(&mut lines).await;
            assert!(hello_reply.get("result").is_some(), "{hello_reply}");

            write_sdk_line(
                &mut writer,
                &json!({ "jsonrpc": "2.0", "id": 2, "method": "test.capture_client", "params": {} }),
            )
            .await;
            let capture_reply = read_sdk_line(&mut lines).await;
            assert_eq!(
                capture_reply["result"]["ok"],
                json!(true),
                "{capture_reply}"
            );
            let client = client_rx.await.unwrap();

            Self {
                _env: env,
                client,
                lines,
                writer,
                server,
            }
        }

        async fn finish(self) {
            drop(self.writer);
            drop(self.lines);
            self.server.await.unwrap();
        }
    }

    /// `SdkFetchBackend` dispatches `fetch.request` with `handler` set and
    /// backfills `backend`/`handler`/`url` on `fetch_handler_failed` (ADR 0104).
    #[tokio::test(start_paused = true)]
    async fn sdk_fetch_backend_dispatches_handler_and_backfills_fetch_handler_failed() {
        let clock = Clock::paused(std::time::SystemTime::UNIX_EPOCH);
        let mut peer = SdkTestPeer::start(clock).await;
        let sdk_backend =
            super::SdkFetchBackend::new("sdk-fetch".to_owned(), peer.client.clone(), clock);

        let accounts = RecordedAccounts::default();
        let deadline = Deadline::given(&TIMEOUT_NAVIGATION, 5_000, SettingsLayer::Run);
        let req_task = {
            let backend = sdk_backend.clone();
            tokio::spawn(async move {
                FetchBackendDriver::new(&backend, &accounts, &clock, &deadline)
                    .request(&sample_params())
                    .await
            })
        };
        let sent = read_sdk_line(&mut peer.lines).await;
        assert_eq!(sent["method"], json!("fetch.request"), "{sent}");
        assert_eq!(sent["params"]["handler"], json!("sdk-fetch"), "{sent}");
        assert_eq!(
            sent["params"]["url"],
            json!("https://catalog.test/item/1"),
            "{sent}"
        );
        let body = NetFetchBody::new(b"<h1>SDK</h1>".to_vec());
        write_sdk_line(
            &mut peer.writer,
            &json!({
                "jsonrpc": "2.0",
                "id": sent["id"],
                "result": {
                    "status": 200,
                    "headers": [{ "name": "Content-Type", "value": "text/html" }],
                    "body": body,
                },
            }),
        )
        .await;
        let ok = req_task.await.unwrap().expect("SDK fetch should succeed");
        assert_eq!(ok.status, 200);
        assert_eq!(ok.body.bytes(), b"<h1>SDK</h1>");

        let err_accounts = RecordedAccounts::default();
        let err_deadline = Deadline::given(&TIMEOUT_NAVIGATION, 5_000, SettingsLayer::Run);
        let err_task = {
            let backend = sdk_backend.clone();
            tokio::spawn(async move {
                FetchBackendDriver::new(&backend, &err_accounts, &clock, &err_deadline)
                    .request(&sample_params())
                    .await
            })
        };
        let sent_err = read_sdk_line(&mut peer.lines).await;
        write_sdk_line(
            &mut peer.writer,
            &json!({
                "jsonrpc": "2.0",
                "id": sent_err["id"],
                "error": {
                    "code": -32000,
                    "message": "handler threw",
                    "data": {
                        "code": "fetch_handler_failed",
                        "retryable": false,
                        "details": {},
                    },
                },
            }),
        )
        .await;
        let Err(Failure::Answered(err)) = err_task.await.unwrap() else {
            panic!("expected Failure::Answered for fetch_handler_failed");
        };
        assert_eq!(err.code(), FETCH_HANDLER_FAILED.name);
        let details = err.details().expect("backfilled details");
        assert_eq!(details["backend"], json!("sdk-fetch"), "{details:?}");
        assert_eq!(details["handler"], json!("sdk-fetch"), "{details:?}");
        assert_eq!(
            details["url"],
            json!("https://catalog.test/item/1"),
            "{details:?}"
        );

        peer.finish().await;
    }

    /// `SdkFetchBackend` bounds hung calls by the enclosing lease (sending
    /// `$/cancel` when it elapses) and withholds calls once the lease has ended
    /// (ADRs 0080 and 0104).
    #[tokio::test(start_paused = true)]
    async fn sdk_fetch_backend_bounds_enclosing_lease_and_withholds_after_end() {
        let clock = Clock::paused(std::time::SystemTime::UNIX_EPOCH);
        let mut peer = SdkTestPeer::start(clock).await;
        let lease_end = clock.now() + std::time::Duration::from_millis(2_000);
        let enclosing = goodfetch_engine::deadline::Enclosing::new(
            &Deadline::given(
                &goodfetch_protocol::settings::TIMEOUT_HOOK,
                2_000,
                SettingsLayer::Run,
            ),
            goodfetch_protocol::connection::EnclosingCall {
                operation: "crawl_request.handle".to_owned(),
                call_id: goodfetch_protocol::jsonrpc::RequestId::Number(9),
            },
            move || lease_end,
        );
        let lease = super::Arc::new(TestLease {
            enclosing,
            ended: std::sync::atomic::AtomicBool::new(false),
        });
        let leased_backend =
            super::SdkFetchBackend::new("sdk-fetch".to_owned(), peer.client.clone(), clock)
                .with_lease(super::Arc::clone(&lease) as _);

        let lease_accounts = RecordedAccounts::default();
        let long_deadline = Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Default);
        let hung_task = {
            let backend = leased_backend.clone();
            tokio::spawn(async move {
                FetchBackendDriver::new(&backend, &lease_accounts, &clock, &long_deadline)
                    .request(&sample_params())
                    .await
            })
        };
        let sent_hung = read_sdk_line(&mut peer.lines).await;
        assert_eq!(sent_hung["method"], json!("fetch.request"));

        tokio::time::advance(std::time::Duration::from_millis(2_001)).await;
        let hung_outcome = hung_task.await.unwrap();
        let Err(Failure::DeadlineExceeded(timeout_err)) = hung_outcome else {
            panic!("expected DeadlineExceeded from enclosing lease, got {hung_outcome:?}");
        };
        assert_eq!(timeout_err.code(), "deadline_exceeded");
        assert_eq!(
            timeout_err
                .details()
                .map(|d| d["ended_by"]["operation"].clone()),
            Some(json!("crawl_request.handle")),
            "{timeout_err:?}"
        );

        let cancel = read_sdk_line(&mut peer.lines).await;
        assert_eq!(cancel["method"], json!("$/cancel"), "{cancel}");
        assert_eq!(cancel["params"]["id"], sent_hung["id"], "{cancel}");

        lease
            .ended
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let after_accounts = RecordedAccounts::default();
        let after_deadline = Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Default);
        let withheld =
            FetchBackendDriver::new(&leased_backend, &after_accounts, &clock, &after_deadline)
                .request(&sample_params())
                .await;
        assert!(
            matches!(withheld, Err(Failure::Ended(_))),
            "expected withheld call after lease ended, got {withheld:?}"
        );

        peer.finish().await;
    }

    /// Authorization headers and URL userinfo are identified so
    /// `FetchBackendTransport` bypasses the Fetch backend (story 7-205), while
    /// ordinary `Cookie` headers on an anonymous Session pass through to the
    /// Fetch backend (story 7-207; ADRs 0033, 0092 and 0104; issue 1140).
    ///
    /// Covers: story:7-205, story:7-207, story:7-209
    #[rstest]
    #[case::clean("https://catalog.test/item/1", &[], false)]
    #[case::accept_header("https://catalog.test/item/1", &[("Accept", "text/html")], false)]
    #[case::anonymous_cookie_header("https://catalog.test/item/1", &[("Cookie", "sid=abc")], false)]
    #[case::anonymous_cookie_lowercase("https://catalog.test/item/1", &[("cookie", "sid=abc")], false)]
    #[case::authorization("https://catalog.test/item/1", &[("Authorization", "Bearer tok")], true)]
    #[case::proxy_auth("https://catalog.test/item/1", &[("Proxy-Authorization", "Basic x")], true)]
    #[case::url_username("https://user@catalog.test/item/1", &[], true)]
    #[case::url_password("https://user:pass@catalog.test/item/1", &[], true)]
    fn hop_carries_credentials_detects_auth_headers_and_userinfo(
        #[case] url: &str,
        #[case] headers: &[(&str, &str)],
        #[case] expected: bool,
    ) {
        let mut hop = crate::driver::Hop::get(url::Url::parse(url).unwrap());
        hop.headers = headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        assert_eq!(super::hop_carries_credentials(&hop), expected);
    }

    /// Credentialed proxy routes (`route.credentials` or URL userinfo) classify
    /// as `BackendProxy::Credentialed` so `FetchBackendTransport` bypasses the
    /// Fetch backend (story 7-205), while plain proxies forward their URL
    /// (story 7-207).
    ///
    /// Covers: story:7-205, story:7-207
    #[rstest]
    #[case::plain("http://proxy.test:8080", None, crate::proxied::BackendProxy::Plain("http://proxy.test:8080/".to_owned()))]
    #[case::route_credentials("http://proxy.test:8080", Some(("alice", "secret")), crate::proxied::BackendProxy::Credentialed)]
    #[case::url_userinfo(
        "http://alice:secret@proxy.test:8080",
        None,
        crate::proxied::BackendProxy::Credentialed
    )]
    #[case::url_user_only(
        "http://alice@proxy.test:8080",
        None,
        crate::proxied::BackendProxy::Credentialed
    )]
    fn backend_proxy_classifies_plain_vs_credentialed_routes(
        #[case] url: &str,
        #[case] credentials: Option<(&str, &str)>,
        #[case] expected: crate::proxied::BackendProxy,
    ) {
        let route = goodfetch_page::ProxyRoute {
            url: url.to_owned(),
            credentials: credentials
                .map(|(user, pass)| (user.to_owned(), secrecy::SecretString::from(pass))),
        };
        assert_eq!(crate::proxied::BackendProxy::from_route(&route), expected);
    }

    /// Logged-in (`session.source`) and `session.http_credentials` Sessions are
    /// flagged so `FetchBackendTransport` bypasses the Fetch backend even on
    /// the first request before any cookie exists (story 7-205), while
    /// anonymous Sessions are not (story 7-207).
    ///
    /// Covers: story:7-205, story:7-207
    #[test]
    fn session_credentials_detection_flags_logged_in_and_http_credentials() {
        use goodfetch_engine::settings::{Layers, Values, resolve};
        use goodfetch_protocol::catalog::Product;
        use serde_json::{Map, json};

        let anon = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
        assert!(!super::resolved_carries_session_credentials(&anon));

        let mut source_map = Map::new();
        source_map.insert(
            "session".to_owned(),
            json!({ "source": { "kind": "saved_identity", "name": "member" } }),
        );
        let source_values =
            Values::read(SettingsLayer::Run, &source_map, Product::Foxhound).unwrap();
        assert!(super::values_carry_session_credentials(&source_values));
        let logged_in = resolve(
            &Layers {
                run: source_values,
                ..Default::default()
            },
            Product::Foxhound,
            Product::Foxhound,
        )
        .unwrap();
        assert!(super::resolved_carries_session_credentials(&logged_in));

        let mut creds_map = Map::new();
        creds_map.insert(
            "session".to_owned(),
            json!({
                "http_credentials": [{
                    "domains": ["private.test"],
                    "username": "alice",
                    "password": "env:TEST_PASS"
                }]
            }),
        );
        let creds_values = Values::read(SettingsLayer::Run, &creds_map, Product::Foxhound).unwrap();
        assert!(super::values_carry_session_credentials(&creds_values));
        let with_creds = resolve(
            &Layers {
                run: creds_values,
                ..Default::default()
            },
            Product::Foxhound,
            Product::Foxhound,
        )
        .unwrap();
        assert!(super::resolved_carries_session_credentials(&with_creds));
    }

    #[test]
    fn label_secrets_placeholders_flag_session_credentials_while_run_level_does_not() {
        use goodfetch_engine::settings::{Layers, Values, resolve};
        use goodfetch_protocol::catalog::Product;
        use serde_json::{Map, json};

        let mut secrets_map = Map::new();
        secrets_map.insert(
            "secrets".to_owned(),
            json!({
                "placeholders": {
                    "api_token": {
                        "reference": "env:TEST_API_TOKEN",
                        "domains": ["canaries.test"],
                    }
                }
            }),
        );
        let label_values =
            Values::read(SettingsLayer::Run, &secrets_map, Product::Foxhound).unwrap();
        assert!(
            super::values_carry_session_credentials(&label_values),
            "Label declaring non-empty secrets.placeholders must bypass fetch.backend"
        );
        let run_resolved = resolve(
            &Layers {
                run: label_values,
                ..Default::default()
            },
            Product::Foxhound,
            Product::Foxhound,
        )
        .unwrap();
        assert!(
            !super::resolved_carries_session_credentials(&run_resolved),
            "Run-level secrets.placeholders alone must not force bypass so anonymous Labels can use a Fetch backend Plugin's own net.fetch secrets"
        );

        let mut empty_map = Map::new();
        empty_map.insert("secrets".to_owned(), json!({ "placeholders": {} }));
        let empty_values = Values::read(SettingsLayer::Run, &empty_map, Product::Foxhound).unwrap();
        assert!(
            !super::values_carry_session_credentials(&empty_values),
            "empty secrets.placeholders must not flag session credentials"
        );
    }

    #[test]
    fn forwarded_headers_strips_engine_owned_framing_headers() {
        let mut headers = crate::headers::Headers::new();
        headers.push("Content-Length", "4");
        headers.push("Host", "pacing.test");
        headers.push("Transfer-Encoding", "chunked");
        headers.push("Connection", "keep-alive");
        headers.push("Keep-Alive", "timeout=5");
        headers.push("TE", "trailers");
        headers.push("Trailer", "expires");
        headers.push("Upgrade", "h2c");
        headers.push("Proxy-Connection", "keep-alive");
        headers.push("PROXY-Custom", "ignored");
        headers.push("Content-Type", "application/json");
        headers.push("X-Custom", "value");

        let forwarded = super::forwarded_headers(&headers);
        let pairs: Vec<(&str, &str)> = forwarded
            .iter()
            .map(|h| (h.name.as_str(), h.value.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![("content-type", "application/json"), ("x-custom", "value")]
        );
        assert!(
            forwarded
                .iter()
                .all(|h| !goodfetch_engine::plugin_gate::is_engine_owned_header(&h.name))
        );
    }

    /// Run-level and Label-level non-empty `session.pool.sources` mark
    /// `authenticated_session` so `FetchBackendTransport` bypasses the Fetch
    /// backend even on forced `fetch.tier: "http"`, while empty `[]` and
    /// `null` do not.
    ///
    /// Covers: story:6-252, story:7-205, story:7-207
    #[test]
    fn session_credentials_detection_flags_non_empty_session_pool_sources() {
        use goodfetch_engine::settings::{Layers, Values, resolve};
        use goodfetch_protocol::catalog::Product;
        use serde_json::{Map, json};

        let mut pool_map = Map::new();
        pool_map.insert(
            "session".to_owned(),
            json!({
                "pool": {
                    "sources": [{ "kind": "saved_identity", "name": "member" }]
                }
            }),
        );
        let pool_values = Values::read(SettingsLayer::Run, &pool_map, Product::Foxhound).unwrap();
        assert!(super::values_carry_session_credentials(&pool_values));
        let run_pooled = resolve(
            &Layers {
                run: pool_values,
                ..Default::default()
            },
            Product::Foxhound,
            Product::Foxhound,
        )
        .unwrap();
        assert!(super::resolved_carries_session_credentials(&run_pooled));

        for empty in [json!([]), json!(null)] {
            let mut empty_map = Map::new();
            empty_map.insert(
                "session".to_owned(),
                json!({ "pool": { "sources": empty } }),
            );
            let empty_values =
                Values::read(SettingsLayer::Run, &empty_map, Product::Foxhound).unwrap();
            assert!(
                !super::values_carry_session_credentials(&empty_values),
                "empty/null session.pool.sources must not flag credentials: {empty}"
            );
            let run_empty = resolve(
                &Layers {
                    run: empty_values,
                    ..Default::default()
                },
                Product::Foxhound,
                Product::Foxhound,
            )
            .unwrap();
            assert!(
                !super::resolved_carries_session_credentials(&run_empty),
                "empty/null session.pool.sources must not flag resolved credentials: {empty}"
            );
        }
    }

    /// `FetchBackendTransport::send` enforces mandatory proxy Permits on plain
    /// unauthenticated proxies before invoking the Fetch backend or falling
    /// back: both store-open failure and permit-take failure (`IoFault::Full`)
    /// withhold the hop unsent with `TransportFailure::Proxy` carrying
    /// `run_state_unavailable` (`retryable: false`) and zero fallback sends,
    /// while a granted `Plain` Permit holds the proxy slot until dropped
    /// (#4904).
    #[tokio::test]
    async fn fetch_backend_transport_withholds_plain_proxy_when_permit_unavailable() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use goodfetch_engine::dns::{HostMapping, ResolverSource};
        use goodfetch_engine::egress::Policy;
        use goodfetch_engine::entropy::Entropy;
        use goodfetch_engine::happy_eyeballs::Delays;
        use goodfetch_engine::home::Home;
        use goodfetch_engine::politeness::{
            PolitenessOptions, PolitenessTables, RunPoliteness, RunPolitenessParts,
            SharedPoliteness, SharedPolitenessParts,
        };
        use goodfetch_engine::secrets::Keychain;
        use goodfetch_engine::settings::{Layers, Values, resolve};
        use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
        use goodfetch_engine::tls::{CertificateExceptions, Trust};
        use goodfetch_engine::{CallContext, Contribution, Handler};
        use goodfetch_page::BrowserRun;
        use goodfetch_protocol::catalog::{
            Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
            schema_of,
        };
        use goodfetch_protocol::page::SessionId;
        use goodfetch_protocol::run::{RUN_STATE_UNAVAILABLE, RunId};
        use goodfetch_test_support::{CrashVfs, IoFault, TestEnv};
        use url::Url;

        use crate::driver::{Hop, Reuse, Sending, Sent, Transport, TransportFailure};
        use crate::proxied::{BackendProxyPermit, SessionProxies};
        use crate::transports::{Reqwest, TransportConfig};

        static CAPTURE_BACKEND_RUN: Operation = Operation {
            name: "test.capture_backend_run",
            description: "Test-only run capture for FetchBackendTransport",
            class: OperationClass::Read,
            kind: OperationKind::RoundTrip,
            reach: Reach::AllSurfaces,
            params: schema_of::<Value>,
            result: schema_of::<Value>,
            events: &[],
            cancellable: true,
            input: None,
            bound: None,
            stability: Stability::Experimental,
            deprecated: None,
            arrived_in: PROTOCOL_VERSION,
        };

        struct CountingFallback {
            calls: AtomicUsize,
        }

        impl Transport for CountingFallback {
            fn send<'a>(&'a self, _hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { unreachable!("withheld hop must never fall back to direct") })
            }

            fn presents(&self, _url: &Url) -> crate::headers::Headers {
                crate::headers::Headers::new()
            }
        }

        let env = TestEnv::new();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let slot = Arc::new(Mutex::new(Some(tx)));
        let capture = Contribution::new("test").with_handler(Handler::new(
            &CAPTURE_BACKEND_RUN,
            move |_: Value, context: CallContext| {
                let slot = Arc::clone(&slot);
                async move {
                    let parts = context
                        .runs()
                        .live(RunId::parse("backend-proxy-test").unwrap())
                        .await
                        .expect("live run");
                    if let Some(tx) = slot.lock().unwrap().take() {
                        let _ = tx.send((parts, context.engine().clone()));
                    }
                    Ok::<Value, CallError>(json!({ "ok": true }))
                }
            },
        ));
        let (mut writer, mut lines, server) =
            spawn_in_memory_engine(&env, Clock::system(), capture).await;
        for msg in [
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "hello",
                "params": {
                    "protocol_version": "0.1", "surface": "rust",
                    "needs": "foxhound", "product_version": "1.4.0",
                },
            }),
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "run.start",
                "params": { "run_id": "backend-proxy-test" },
            }),
            json!({
                "jsonrpc": "2.0", "id": 3, "method": CAPTURE_BACKEND_RUN.name,
                "params": {},
            }),
        ] {
            write_sdk_line(&mut writer, &msg).await;
            let reply = read_sdk_line(&mut lines).await;
            assert!(reply.get("result").is_some(), "{reply}");
        }
        let (parts, engine_ctx) = rx.await.unwrap();

        let make_politeness =
            |path: std::path::PathBuf, store_owner: &Arc<TaskOwner>, vfs: Option<String>| {
                let tables = PolitenessTables {
                    name: "goodfetch-page",
                    statements: &["CREATE TABLE IF NOT EXISTS proxy_limits (
                        key TEXT NOT NULL PRIMARY KEY,
                        ready_at INTEGER,
                        backoff INTEGER,
                        ceiling INTEGER,
                        ceiling_changed_at INTEGER,
                        last_start INTEGER
                    ) STRICT"],
                    prepared: &[],
                };
                let home = Home::new(env.home().to_path_buf());
                let secrets = goodfetch_engine::secrets::Secrets::new(
                    goodfetch_engine::secrets::Carried {
                        environment: std::collections::BTreeMap::new(),
                        keychain: Keychain::absent(),
                        home: home.clone(),
                        entropy: Entropy::seeded(1),
                    },
                    Arc::new(goodfetch_engine::audit::AuditLog::of(
                        &home,
                        None,
                        Arc::clone(store_owner),
                    )),
                    Arc::clone(store_owner),
                    parts.identity.clock(),
                );
                let shared = Arc::new(SharedPoliteness::new(SharedPolitenessParts {
                    path,
                    options: PolitenessOptions {
                        vfs,
                        ..PolitenessOptions::default()
                    },
                    tables: vec![tables],
                    holder_gone: |_, _| false,
                    engine: "test-backend".to_owned(),
                    clock: parts.identity.clock(),
                    secrets,
                    owner: store_owner.part("Politeness store"),
                }));
                RunPoliteness::new(RunPolitenessParts {
                    shared,
                    run_id: parts.identity.id().to_string(),
                    epoch: 1,
                    folder: parts.identity.folder().to_owned(),
                    admits: false,
                    on_storage_failures: Box::new(|_, _| {}),
                    on_store_degraded: None,
                    owner: parts.identity.owner().state_owner(),
                })
            };

        let Value::Object(run_map) = json!({
            "proxy": {
                "server": "http://127.0.0.1:3128",
                "bypass": "direct.test",
            },
            "politeness": { "delegation": false, "proxy": { "concurrency": 1 } },
            "network": {
                "resolve": {
                    "proxied.test": ["127.0.0.1"],
                    "direct.test": ["127.0.0.1"],
                },
            },
        }) else {
            unreachable!()
        };
        let settings = resolve(
            &Layers {
                run: Values::read(SettingsLayer::Run, &run_map, Product::Foxhound).unwrap(),
                ..Layers::default()
            },
            Product::Foxhound,
            Product::Foxhound,
        )
        .unwrap();
        let egress = Policy::new(&["*"], &[] as &[&str])
            .unwrap()
            .with_private_ranges(&["127.0.0.0/8".to_owned()])
            .unwrap();
        let config = TransportConfig {
            trust: Trust::default_roots(),
            exceptions: CertificateExceptions::default(),
            client_certificates: None,
            proxy: None,
            resolve: HostMapping::of(&settings),
            egress: egress.clone(),
            clock: parts.identity.clock(),
            resolver: ResolverSource::system(),
            local: None,
            delays: Delays::default(),
        };
        let addresses = Reqwest::new(config.clone()).unwrap().address_check();
        let deadline = Deadline::given(&TIMEOUT_NAVIGATION, 5_000, SettingsLayer::Run);
        let fallback = Arc::new(CountingFallback {
            calls: AtomicUsize::new(0),
        });

        // 1. Store-open failure on Plain proxy -> withheld before invoking backend or fallback.
        let store_owner_open = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let broken_dir = env.home().join("backend-broken-store");
        std::fs::create_dir_all(&broken_dir).unwrap();
        let mut broken_parts = parts.clone();
        broken_parts.politeness = make_politeness(broken_dir, &store_owner_open, None);
        let broken_run = BrowserRun::of(&broken_parts, &engine_ctx);
        let broken_proxies = SessionProxies::new(
            &broken_run,
            &settings,
            config.clone(),
            None,
            Arc::clone(&fallback) as Arc<dyn Transport>,
        );
        let broken_session = broken_proxies.of(&SessionId("s-open".to_owned()), None, None, None);
        let broken_transport = super::FetchBackendTransport::new(
            "nonexistent-backend".to_owned(),
            Arc::clone(&broken_run),
            settings.clone(),
            addresses.clone(),
            deadline.clone(),
            Arc::clone(&fallback) as Arc<dyn Transport>,
            None,
        )
        .for_session(
            addresses.clone(),
            Some(Arc::clone(&broken_session)),
            Arc::clone(&fallback) as Arc<dyn Transport>,
        );
        let proxied_hop = Hop::get(Url::parse("http://proxied.test/item").unwrap());
        let open_err = broken_transport
            .send(&proxied_hop, Reuse::Never)
            .await
            .expect_err("store-open failure must withhold plain proxy backend hop");
        let TransportFailure::Proxy(open_failure) = open_err else {
            panic!("expected TransportFailure::Proxy, got {open_err:?}");
        };
        assert_eq!(open_failure.0.code(), RUN_STATE_UNAVAILABLE.name);
        assert!(!open_failure.0.retryable());
        assert_eq!(fallback.calls.load(Ordering::SeqCst), 0);
        // Policy-authorized bypass route still returns `BackendProxyPermit::None`.
        let bypass_url = Url::parse("http://direct.test/ok").unwrap();
        assert!(matches!(
            broken_session.proxy_for_backend(&bypass_url).await,
            Ok(BackendProxyPermit::None)
        ));

        // 2. Active Plain proxy holds Permit, then permit-take failure (`IoFault::Full`)
        //    withholds `FetchBackendTransport::send` with `run_state_unavailable`.
        let store_owner_take = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let vfs = CrashVfs::register(&env.unique_name("backend-take-fail"), env.seed()).unwrap();
        let mut take_parts = parts.clone();
        take_parts.politeness = make_politeness(
            env.home().join("backend-take.sqlite"),
            &store_owner_take,
            Some(vfs.name().to_owned()),
        );
        let take_run = BrowserRun::of(&take_parts, &engine_ctx);
        let take_proxies = SessionProxies::new(
            &take_run,
            &settings,
            config,
            None,
            Arc::clone(&fallback) as Arc<dyn Transport>,
        );
        let take_session = take_proxies.of(&SessionId("s-take".to_owned()), None, None, None);
        let granted = take_session
            .proxy_for_backend(&proxied_hop.url)
            .await
            .expect("active plain proxy grants Permit");
        let BackendProxyPermit::Plain {
            permit: granted_permit,
            forwarded,
            ..
        } = granted
        else {
            panic!("expected BackendProxyPermit::Plain for http: URL");
        };
        assert!(
            forwarded,
            "http: hop through plain HTTP proxy must mark forwarded = true"
        );
        // Proxy 429 with `Proxy-Status` reports refusal via `classify_backend_response`.
        let proxy_429_headers: crate::headers::Headers =
            [("proxy-status", "goodfetch; error=proxy_internal_error")]
                .into_iter()
                .collect();
        let refusal = take_session
            .classify_backend_response(
                proxied_hop.url.as_str(),
                429,
                &proxy_429_headers,
                granted_permit,
            )
            .await
            .expect_err("proxy 429 with Proxy-Status must fail as TransportFailure::Proxy");
        assert!(
            matches!(refusal, TransportFailure::Proxy(_)),
            "expected TransportFailure::Proxy, got {refusal:?}"
        );
        // An https: hop tunnels through the plain HTTP proxy (`forwarded == false`).
        let https_url = Url::parse("https://proxied.test/item").unwrap();
        let granted_https = take_session
            .proxy_for_backend(&https_url)
            .await
            .expect("active plain proxy grants Permit for https:");
        let BackendProxyPermit::Plain {
            forwarded: https_forwarded,
            ..
        } = granted_https
        else {
            panic!("expected BackendProxyPermit::Plain for https: URL");
        };
        assert!(!https_forwarded);
        drop(granted_https);

        vfs.fail_at(vfs.operations(), IoFault::Full);
        let take_transport = super::FetchBackendTransport::new(
            "nonexistent-backend".to_owned(),
            Arc::clone(&take_run),
            settings,
            addresses.clone(),
            deadline,
            Arc::clone(&fallback) as Arc<dyn Transport>,
            None,
        )
        .for_session(
            addresses,
            Some(take_session),
            Arc::clone(&fallback) as Arc<dyn Transport>,
        );
        let take_err = take_transport
            .send(&proxied_hop, Reuse::Never)
            .await
            .expect_err("permit-take failure must withhold plain proxy backend hop");
        let TransportFailure::Proxy(take_failure) = take_err else {
            panic!("expected TransportFailure::Proxy, got {take_err:?}");
        };
        assert_eq!(take_failure.0.code(), RUN_STATE_UNAVAILABLE.name);
        assert!(!take_failure.0.retryable());
        assert_eq!(fallback.calls.load(Ordering::SeqCst), 0);

        store_owner_open.stop().await;
        store_owner_take.stop().await;
        drop((
            broken_run,
            take_run,
            broken_parts,
            take_parts,
            parts,
            engine_ctx,
        ));
        write_sdk_line(
            &mut writer,
            &json!({
                "jsonrpc": "2.0", "id": 4, "method": "run.finish",
                "params": { "run_id": "backend-proxy-test" },
            }),
        )
        .await;
        let _ = read_sdk_line(&mut lines).await;
        drop((writer, lines));
        server.await.unwrap();
    }

    #[test]
    fn fetch_backend_driver_records_handler_failure_on_sdk_exception_and_malformed() {
        use std::sync::{Arc, Mutex};

        use goodfetch_engine::plugin_kinds::Accounts;
        use goodfetch_protocol::foxhound::fetch::FETCH_REQUEST;
        use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
        use goodfetch_protocol::settings::TIMEOUT_PLUGIN;

        struct RecordingAccounts {
            recorded: Arc<Mutex<Vec<goodfetch_engine::run_trace::HandlerFailureEntry>>>,
        }

        impl Accounts for RecordingAccounts {
            fn call_starts<'call>(
                &'call self,
                _call: &'call goodfetch_engine::plugin_kinds::PluginCall<'call>,
            ) -> super::BackendFuture<'call, Result<(), CallError>> {
                Box::pin(async { Ok(()) })
            }

            fn call_ended<'call>(
                &'call self,
                _call: &'call goodfetch_engine::plugin_kinds::PluginCall<'call>,
            ) -> super::BackendFuture<'call, Result<(), CallError>> {
                Box::pin(async { Ok(()) })
            }

            fn record_handler_failure<'call>(
                &'call self,
                entry: goodfetch_engine::run_trace::HandlerFailureEntry,
            ) -> super::BackendFuture<'call, ()> {
                self.recorded.lock().unwrap().push(entry);
                Box::pin(async {})
            }
        }

        struct FailingBackend {
            malformed: bool,
        }

        impl super::FetchBackendPrimitives for FailingBackend {
            fn name(&self) -> &'static str {
                "sdk-fetch"
            }

            fn request<'call>(
                &'call self,
                _params: &'call FetchRequestParams,
            ) -> super::BackendFuture<'call, Result<Received, CallFailure>> {
                let malformed = self.malformed;
                Box::pin(async move {
                    if malformed {
                        return Ok(Received::of_json(r#"{"status":999}"#.to_owned()));
                    }
                    let mut details = serde_json::Map::new();
                    details.insert(
                        "exception_type".to_owned(),
                        serde_json::Value::from("TlsError"),
                    );
                    details.insert(
                        "exception_message".to_owned(),
                        serde_json::Value::from("handshake failed"),
                    );
                    Err(CallFailure::Answered(ErrorObject {
                        code: -32000,
                        message: "handshake failed".to_owned(),
                        data: ErrorData {
                            code: FETCH_HANDLER_FAILED.name.to_owned(),
                            retryable: false,
                            details,
                        },
                    }))
                })
            }
        }

        goodfetch_test_support::runtime().block_on(async {
            let recorded = Arc::new(Mutex::new(Vec::new()));
            let accounts = RecordingAccounts {
                recorded: Arc::clone(&recorded),
            };
            let clock = Clock::system();
            let deadline = Deadline::of_resolved(None, &TIMEOUT_PLUGIN);
            let params = FetchRequestParams {
                url: "https://site.test/item".to_owned(),
                method: "GET".to_owned(),
                headers: Vec::new(),
                body: None,
                proxy: None,
                handler: Some("sdk-fetch".to_owned()),
            };

            let err_backend = FailingBackend { malformed: false };
            let _ = super::FetchBackendDriver::new(&err_backend, &accounts, &clock, &deadline)
                .request(&params)
                .await
                .unwrap_err();

            let bad_backend = FailingBackend { malformed: true };
            let _ = super::FetchBackendDriver::new(&bad_backend, &accounts, &clock, &deadline)
                .request(&params)
                .await
                .unwrap_err();

            let entries = recorded.lock().unwrap();
            assert_eq!(entries.len(), 2, "{entries:?}");
            assert_eq!(entries[0].name.as_deref(), Some("sdk-fetch"));
            assert_eq!(entries[0].operation.as_deref(), Some(FETCH_REQUEST));
            assert_eq!(entries[0].url.as_deref(), Some("https://site.test/item"));
            assert_eq!(entries[0].exception.exception_type, "TlsError");
            assert_eq!(entries[0].exception.message, "handshake failed");
            assert_eq!(entries[1].exception.exception_type, "MalformedAnswer");
        });
    }
}
