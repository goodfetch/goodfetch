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
use goodfetch_engine::client::{Client, ClientRawError};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::framing::Received;
use goodfetch_engine::lease::LeaseCheck;
use goodfetch_engine::plugin_host::instance::{CallFailure, CallOptions, PluginInstance};
use goodfetch_engine::plugin_kinds::run_plugins::{RunKindPlugin, StartError};
use goodfetch_engine::plugin_kinds::{Accounts, Failure, PluginCall, call_sdk_handler};
use goodfetch_engine::run::accounts::RunAccounts;
use goodfetch_engine::secrets::secret_error;
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{CallError, named};
use goodfetch_page::BrowserRun;
use goodfetch_protocol::catalog::OperationClass;
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::foxhound::fetch::{
    FETCH_BACKEND, FETCH_BACKEND_KIND, FETCH_BACKEND_UNAVAILABLE, FETCH_HANDLER_FAILED, FETCH_KIND,
    FETCH_REQUEST, FetchBackendUnavailableDetails, FetchHandlerFailedDetails, FetchRequestParams,
    FetchRequestResult,
};
use goodfetch_protocol::plugin::net::{NetFetchBody, NetFetchHeader};
use goodfetch_protocol::run::PluginConfinement;

use crate::driver::{
    Body, CallFailure as DriverCallFailure, Hop, Reuse, Sending, Sent, Transport, TransportFailure,
};
use crate::proxied::Proxied;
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
        let Some(enclosing) = enclosing else {
            return call_sdk_handler(
                &self.client,
                &self.clock,
                FETCH_REQUEST,
                &wire_params,
                deadline.map(|d| (d, WaitedFor::NAVIGATION)),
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
            .await;
        };
        let mut sent = self
            .client
            .send_raw(FETCH_REQUEST, &wire_params)
            .await
            .map_err(|_| CallFailure::Unavailable(unavailable(&self.name)))?;
        let timed = async {
            match deadline {
                Some(deadline) => {
                    deadline
                        .within(&self.clock, WaitedFor::NAVIGATION, sent.answer())
                        .await
                }
                None => Ok(sent.answer().await),
            }
        };
        let outcome = match enclosing.bound(&self.clock, timed, || None).await {
            Ok(outcome) => outcome,
            Err(exceeded) => {
                sent.cancel().await;
                return Err(CallFailure::DeadlineExceeded(exceeded));
            }
        };
        match outcome {
            Ok(received) => Ok(received),
            Err(ClientRawError::Answered(mut error)) => {
                if error.data.code == FETCH_HANDLER_FAILED.name {
                    for (key, value) in [
                        ("backend", self.name.as_str()),
                        ("handler", self.name.as_str()),
                        ("url", params.url.as_str()),
                    ] {
                        error
                            .data
                            .details
                            .entry(key.to_owned())
                            .or_insert_with(|| serde_json::Value::String(value.to_owned()));
                    }
                }
                Err(CallFailure::Answered(error))
            }
            Err(_) => Err(CallFailure::Unavailable(unavailable(&self.name))),
        }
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
}

impl FetchBackendTransport {
    /// Creates a transport that delegates every allowed hop to the Fetch
    /// backend `name` for `run`, falling back to `fallback` (the engine's own
    /// client) when a third-party backend requests `target_connections` without
    /// Operator policy approval (ADR 0033, issue 1108).
    pub(crate) fn new(
        name: String,
        run: Arc<BrowserRun>,
        settings: Resolved,
        addresses: AddressCheck,
        timeout: Deadline,
        fallback: Arc<dyn Transport>,
    ) -> Self {
        Self {
            name,
            run,
            settings,
            addresses,
            timeout,
            fallback,
            session_proxy: None,
            lease: None,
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

    /// Returns a clone bound to an attempt's lease so every `fetch.request`
    /// call refuses once the lease ends and never outlives its enclosing bound
    /// (ADRs 0033 and 0080).
    pub(crate) fn for_lease(&self, lease: Arc<dyn LeaseCheck>) -> Self {
        Self {
            lease: Some(lease),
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

            let proxy = match &self.session_proxy {
                Some(proxied) => proxied.proxy_server_for(&hop.url).await?,
                None => None,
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
                headers: hop
                    .headers
                    .iter()
                    .map(|(name, value)| NetFetchHeader {
                        name: name.clone(),
                        value: value.clone(),
                    })
                    .collect(),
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

            let headers = result
                .headers
                .into_iter()
                .map(|header| (header.name.to_ascii_lowercase(), header.value))
                .collect();
            Ok(Sent {
                status: result.status,
                headers,
                body: Box::new(WholeBody(Some(Bytes::from(result.body.into_bytes())))),
                reused: false,
                decoded: false,
                certificate_exception: None,
                custom_tls: false,
                origin: None,
                forwarded: false,
            })
        })
    }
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
    use goodfetch_test_support::{capturing, real_time_runtime};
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
        let outcome = real_time_runtime().block_on(async {
            let clock = Clock::system();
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
        let outcome = real_time_runtime().block_on(async {
            let clock = Clock::system();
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
}
