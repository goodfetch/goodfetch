//! The Extractor (ADRs 0007, 0033 and 0129): its one primitive,
//! `extract.content`, which reads a page's main content, and the driver
//! that calls it under `timeout.plugin`, checks its answer's shape and
//! accounts for it to the Run.
//!
//! Everything an Extractor answers is page content (ADR 0014): the driver
//! hands it on as such and never reads an instruction in it.

use data_encoding::BASE64;
use futures_util::future::BoxFuture;
use goodfetch_counted_work::{CountedWork, Row as CountedRow};
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::page::CONTENT_EXTRACTOR;
use goodfetch_protocol::plugin::extractor::{
    EXTRACT_CONTENT, EXTRACT_HANDLER_FAILED, EXTRACTOR_UNAVAILABLE, ExtractContentParams,
    ExtractContentResult, ExtractHandlerFailedDetails, ExtractorUnavailableDetails,
    is_metadata_key,
};
use goodfetch_protocol::run::PluginConfinement;
use tokio_util::sync::CancellationToken;
use url::Url;

use super::{Accounts, Failure, PluginCall, Primitive, call_sdk_handler, handler_failure_entry};
use crate::call_error::{CallError, named};
use crate::client::Client;
use crate::clock::Clock;
use crate::deadline::Deadline;
use crate::plugin_host::instance::{CallFailure, CallOptions, PluginInstance};
use crate::wire::Received;

/// What every Extractor implementation fills: the one primitive of its
/// kind, answered without any of the driver's checks.
pub trait ExtractPrimitives: Send + Sync {
    /// Its name, as `content.extractor` names it.
    fn name(&self) -> &str;

    /// Answers `extract.content` for `params`.
    fn content<'call>(
        &'call self,
        params: &'call ExtractContentParams,
    ) -> BoxFuture<'call, Result<Received, CallFailure>>;

    /// Answers `extract.content` for `params` under `deadline` directly
    /// when the implementation enforces deadlines itself (such as a process
    /// Plugin sending `$/cancel`). Defaults to delegating to
    /// [`Self::content`] while the driver enforces `deadline`.
    fn content_under<'call>(
        &'call self,
        params: &'call ExtractContentParams,
        deadline: &'call Deadline,
    ) -> Option<BoxFuture<'call, Result<Received, CallFailure>>> {
        let _ = (params, deadline);
        None
    }

    /// Answers `extract.content` for `params` under full [`CallOptions`] (such
    /// as `forbid_network_callbacks` and caller `cancel`) when supported by the
    /// implementation (#4860). Defaults to `None`, letting the driver fall back
    /// to [`Self::content_under`].
    fn content_with_options<'call>(
        &'call self,
        params: &'call ExtractContentParams,
        options: CallOptions,
    ) -> Option<BoxFuture<'call, Result<Received, CallFailure>>> {
        let _ = (params, options);
        None
    }
}

/// An Extractor a process Plugin implements, through its instance.
#[derive(Clone, Debug)]
pub struct ProcessExtractor {
    name: String,
    instance: PluginInstance,
    confinement: PluginConfinement,
}

impl ProcessExtractor {
    /// The Extractor `name`, which `instance` answers for.
    #[must_use]
    pub fn new(name: String, instance: PluginInstance) -> Self {
        Self {
            name,
            instance,
            confinement: PluginConfinement::Full,
        }
    }

    /// Records how this Extractor instance was confined (`full` or `reduced`).
    #[must_use]
    pub const fn with_confinement(mut self, confinement: PluginConfinement) -> Self {
        self.confinement = confinement;
        self
    }

    /// How this process Extractor instance was confined.
    #[must_use]
    pub const fn confinement(&self) -> PluginConfinement {
        self.confinement
    }

    /// Whether this process Extractor instance's network gate forbids every
    /// outbound network call back (`net.fetch` and `net.connect`, #4860).
    #[must_use]
    pub const fn is_network_forbidden(&self) -> bool {
        self.instance.is_network_forbidden()
    }
}

impl ExtractPrimitives for ProcessExtractor {
    fn name(&self) -> &str {
        &self.name
    }

    fn content<'call>(
        &'call self,
        params: &'call ExtractContentParams,
    ) -> BoxFuture<'call, Result<Received, CallFailure>> {
        Box::pin(self.instance.call(EXTRACT_CONTENT, params))
    }

    fn content_under<'call>(
        &'call self,
        params: &'call ExtractContentParams,
        deadline: &'call Deadline,
    ) -> Option<BoxFuture<'call, Result<Received, CallFailure>>> {
        Some(Box::pin(self.instance.call_under(
            EXTRACT_CONTENT,
            params,
            CallOptions::read(deadline.clone()),
        )))
    }

    fn content_with_options<'call>(
        &'call self,
        params: &'call ExtractContentParams,
        options: CallOptions,
    ) -> Option<BoxFuture<'call, Result<Received, CallFailure>>> {
        Some(Box::pin(self.instance.call_under(
            EXTRACT_CONTENT,
            params,
            options,
        )))
    }
}

/// An Extractor implemented by an SDK handler on the Run's owning Connection
/// (ADR 0104): sends `extract.content` with `handler` naming it, cancels with
/// `$/cancel` if the deadline passes, and returns the raw reply without
/// copying (ADR 0140's E1).
#[derive(Clone, Debug)]
pub struct SdkExtractor {
    name: String,
    client: Client,
    clock: Clock,
}

impl SdkExtractor {
    /// The SDK-handler Extractor `name` served by `client`, timed on `clock`.
    #[must_use]
    pub fn new(name: String, client: Client, clock: Clock) -> Self {
        Self {
            name,
            client,
            clock,
        }
    }

    async fn call_client(
        &self,
        params: &ExtractContentParams,
        deadline: Option<&Deadline>,
    ) -> Result<Received, CallFailure> {
        let wire_params = ExtractContentParams {
            url: params.url.clone(),
            html: params.html.clone(),
            handler: Some(self.name.clone()),
            content_type: params.content_type.clone(),
            bytes: params.bytes.clone(),
            filename: params.filename.clone(),
        };
        call_sdk_handler(
            &self.client,
            &self.clock,
            EXTRACT_CONTENT,
            &wire_params,
            (deadline.map(|d| (d, WaitedFor::PLUGIN_ANSWER)), None),
            || unavailable(&self.name),
            (
                EXTRACT_HANDLER_FAILED.name,
                &[
                    ("extractor", &self.name),
                    ("handler", &self.name),
                    ("url", &params.url),
                ],
            ),
        )
        .await
    }
}

impl ExtractPrimitives for SdkExtractor {
    fn name(&self) -> &str {
        &self.name
    }

    fn content<'call>(
        &'call self,
        params: &'call ExtractContentParams,
    ) -> BoxFuture<'call, Result<Received, CallFailure>> {
        Box::pin(self.call_client(params, None))
    }

    fn content_under<'call>(
        &'call self,
        params: &'call ExtractContentParams,
        deadline: &'call Deadline,
    ) -> Option<BoxFuture<'call, Result<Received, CallFailure>>> {
        Some(Box::pin(self.call_client(params, Some(deadline))))
    }
}

/// An Extractor resolved for a Run: either a confined process Plugin or an
/// unconfined SDK handler on the Run's owning Connection.
#[derive(Clone, Debug)]
pub enum RunExtractor {
    /// A confined process Plugin instance.
    Process(ProcessExtractor),
    /// An unconfined SDK handler served by the Run's owning Client.
    Sdk(SdkExtractor),
}

impl RunExtractor {
    /// Whether this Extractor runs as an unconfined SDK handler.
    #[must_use]
    pub const fn is_sdk_handler(&self) -> bool {
        matches!(self, Self::Sdk(_))
    }

    /// How this Extractor is confined (`full`, `reduced` or `unconfined`).
    #[must_use]
    pub const fn confinement(&self) -> PluginConfinement {
        match self {
            Self::Process(extractor) => extractor.confinement(),
            Self::Sdk(_) => PluginConfinement::Unconfined,
        }
    }
}

impl ExtractPrimitives for RunExtractor {
    fn name(&self) -> &str {
        match self {
            Self::Process(extractor) => extractor.name(),
            Self::Sdk(extractor) => extractor.name(),
        }
    }

    fn content<'call>(
        &'call self,
        params: &'call ExtractContentParams,
    ) -> BoxFuture<'call, Result<Received, CallFailure>> {
        match self {
            Self::Process(extractor) => extractor.content(params),
            Self::Sdk(extractor) => extractor.content(params),
        }
    }

    fn content_under<'call>(
        &'call self,
        params: &'call ExtractContentParams,
        deadline: &'call Deadline,
    ) -> Option<BoxFuture<'call, Result<Received, CallFailure>>> {
        match self {
            Self::Process(extractor) => extractor.content_under(params, deadline),
            Self::Sdk(extractor) => extractor.content_under(params, deadline),
        }
    }

    fn content_with_options<'call>(
        &'call self,
        params: &'call ExtractContentParams,
        options: CallOptions,
    ) -> Option<BoxFuture<'call, Result<Received, CallFailure>>> {
        match self {
            Self::Process(extractor) => extractor.content_with_options(params, options),
            Self::Sdk(_) => None,
        }
    }
}

/// The Extractor's driver: it calls one implementation under a deadline,
/// checks what it answers and accounts for the call.
pub struct ExtractorDriver<'a> {
    implementation: &'a dyn ExtractPrimitives,
    accounts: &'a dyn Accounts,
    clock: &'a Clock,
    deadline: &'a Deadline,
    counted_work: Option<&'a CountedWork>,
    forbid_network_callbacks: bool,
    cancel: Option<CancellationToken>,
}

impl<'a> ExtractorDriver<'a> {
    /// The driver of `implementation`, whose calls go to `accounts`, the
    /// Run's, and wait on `clock` until `deadline`, which `timeout.plugin`
    /// sets.
    #[must_use]
    pub fn new(
        implementation: &'a dyn ExtractPrimitives,
        accounts: &'a dyn Accounts,
        clock: &'a Clock,
        deadline: &'a Deadline,
    ) -> Self {
        Self {
            implementation,
            accounts,
            clock,
            deadline,
            counted_work: None,
            forbid_network_callbacks: false,
            cancel: None,
        }
    }

    /// Counts `F1.plugin_serializations` and `F1.plugin_answer_parses` on
    /// `work` (ADR 0140, #4860).
    #[must_use]
    pub fn with_counted_work(mut self, work: &'a CountedWork) -> Self {
        self.counted_work = Some(work);
        self
    }

    /// Forbids every `net.fetch` and `net.connect` call back while this
    /// extraction call is in flight (#4860).
    #[must_use]
    pub fn with_forbid_network_callbacks(mut self, forbid: bool) -> Self {
        self.forbid_network_callbacks = forbid;
        self
    }

    /// Attaches a caller cancellation token that abandons the in-flight call
    /// with `$/cancel` (#4860).
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// The main content of the page at `url`, read from its document
    /// `html`. The call is charged before it goes and recorded once it
    /// ended, however it ended ([`Accounts`]).
    ///
    /// # Errors
    ///
    /// The call's [`Failure`]: `limit_reached` when the Run's Usage refused
    /// it, `deadline_exceeded` once `timeout.plugin` passed first, the Error
    /// code the implementation answered when the catalog knows it, and
    /// `extract_handler_failed` for any answer the driver cannot take.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future abandons the call, whose answer, when it comes,
    /// goes to nobody; a call dropped once it went stays charged, with no
    /// time and no line in the Run trace.
    pub async fn content(&self, url: &Url, html: String) -> Result<ExtractContentResult, Failure> {
        self.content_for_params(ExtractContentParams {
            url: url.as_str().to_owned(),
            html,
            handler: None,
            content_type: None,
            bytes: None,
            filename: None,
        })
        .await
    }

    /// Runs `extract.content` for arbitrary [`ExtractContentParams`] (including
    /// content-type extraction with Base64 `bytes` and `content_type`),
    /// accounting for the call and counting `F1.plugin_serializations` and
    /// `F1.plugin_answer_parses` when [`Self::with_counted_work`] is set.
    ///
    /// # Errors
    ///
    /// As [`Self::content`].
    ///
    /// # Cancel safety
    ///
    /// As [`Self::content`].
    pub async fn content_for_params(
        &self,
        params: ExtractContentParams,
    ) -> Result<ExtractContentResult, Failure> {
        self.run_params(params, self.forbid_network_callbacks).await
    }

    /// Runs `extract.content` for a non-HTML document supplied as raw `bytes`,
    /// Base64-encoding the payload into [`ExtractContentParams`] with empty
    /// `html`, `handler: None`, `content_type`, and optional `filename`, while
    /// unconditionally forbidding outbound network call backs
    /// (`forbid_network_callbacks = true`, #4860, #5152).
    ///
    /// # Errors
    ///
    /// As [`Self::content`].
    ///
    /// # Cancel safety
    ///
    /// As [`Self::content`].
    pub async fn content_for_document(
        &self,
        url: &str,
        content_type: &str,
        bytes: &[u8],
        filename: Option<&str>,
    ) -> Result<ExtractContentResult, Failure> {
        let params = ExtractContentParams {
            url: url.to_owned(),
            html: String::new(),
            handler: None,
            content_type: Some(content_type.to_owned()),
            bytes: Some(BASE64.encode(bytes)),
            filename: filename.map(str::to_owned),
        };
        self.run_params(params, true).await
    }

    async fn run_params(
        &self,
        params: ExtractContentParams,
        forbid_network_callbacks: bool,
    ) -> Result<ExtractContentResult, Failure> {
        let call = PluginCall::of(self.implementation.name(), Primitive::ExtractContent);
        self.accounts
            .call_starts(&call)
            .await
            .map_err(Failure::Refused)?;
        let url = params.url.clone();
        let started = self.clock.now();
        let read = self.read_params(params, forbid_network_callbacks).await;
        if let Err(ref failure) = read
            && let Some(entry) = handler_failure_entry(
                self.implementation.name(),
                EXTRACT_CONTENT,
                (!url.is_empty()).then_some(url.as_str()),
                failure,
                EXTRACT_HANDLER_FAILED.name,
            )
        {
            self.accounts.record_handler_failure(entry).await;
        }
        let failed = read.as_ref().err().map(|failure| failure.error().code());
        let ended = call.ended(self.clock.now().duration_since(started), failed);
        match (read, self.accounts.call_ended(&ended).await) {
            (Ok(_), Err(refused)) => Err(Failure::Refused(refused)),
            (read, _) => read,
        }
    }

    /// What the implementation answers for `params`, as the driver reads and
    /// checks it.
    async fn read_params(
        &self,
        params: ExtractContentParams,
        forbid_network_callbacks: bool,
    ) -> Result<ExtractContentResult, Failure> {
        if let Some(work) = self.counted_work {
            work.count(CountedRow::PagePluginSerializations);
        }
        let handler_failed = || self.handler_failed(&params.url);
        let mut options = CallOptions::read(self.deadline.clone())
            .with_forbid_network_callbacks(forbid_network_callbacks);
        if let Some(cancel) = &self.cancel {
            options = options.with_cancel(cancel.clone());
        }
        let received =
            if let Some(with_opts) = self.implementation.content_with_options(&params, options) {
                with_opts
                    .await
                    .map_err(|failure| Failure::of(failure, handler_failed))?
            } else if let Some(under) = self.implementation.content_under(&params, self.deadline) {
                under
                    .await
                    .map_err(|failure| Failure::of(failure, handler_failed))?
            } else {
                self.deadline
                    .within(
                        self.clock,
                        WaitedFor::PLUGIN_ANSWER,
                        self.implementation.content(&params),
                    )
                    .await
                    .map_err(Failure::DeadlineExceeded)?
                    .map_err(|failure| Failure::of(failure, handler_failed))?
            };
        if let Some(work) = self.counted_work {
            work.count(CountedRow::PagePluginAnswerParses);
        }
        let result = received.read::<ExtractContentResult>().map_err(|error| {
            tracing::warn!(
                extractor = self.implementation.name(),
                %error,
                "an Extractor's result is not `{{ title, text, markdown, metadata }}`"
            );
            Failure::Malformed(handler_failed())
        })?;
        if let Some(key) = result.metadata.keys().find(|key| !is_metadata_key(key)) {
            tracing::warn!(
                extractor = self.implementation.name(),
                key,
                "an Extractor's metadata holds a key that is not snake_case"
            );
            return Err(Failure::Malformed(handler_failed()));
        }
        Ok(result)
    }

    /// The `extract_handler_failed` of a call for `url`, which names the
    /// Extractor and never holds what it answered.
    fn handler_failed(&self, url: &str) -> CallError {
        let extractor = self.implementation.name();
        CallError::new(
            &EXTRACT_HANDLER_FAILED,
            format!(
                "The Extractor `{extractor}` that {} names answered what the engine cannot take; its answer is in the log at `warn`.",
                named::setting(CONTENT_EXTRACTOR.name),
            ),
            &ExtractHandlerFailedDetails {
                extractor: extractor.to_owned(),
                url: url.to_owned(),
                handler: None,
                exception_type: None,
                exception_message: None,
                exception_stack: None,
            },
        )
    }
}

/// The `extractor_unavailable` of the Extractor `extractor`, which no
/// built-in and no installed Plugin of the Extractor kind answers for, or
/// whose Plugin cannot start. It names the Extractor, never a path.
pub fn unavailable(extractor: &str) -> CallError {
    CallError::new(
        &EXTRACTOR_UNAVAILABLE,
        format!(
            "No one answers for the Extractor `{extractor}` that {} names: no built-in has its name, and no installed Plugin of the Extractor kind does or its Plugin cannot start; why is in the log at `warn`.",
            named::setting(CONTENT_EXTRACTOR.name),
        ),
        &ExtractorUnavailableDetails {
            extractor: extractor.to_owned(),
        },
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use data_encoding::BASE64;
    use goodfetch_counted_work::{CountedWork, Row as CountedRow};
    use goodfetch_protocol::settings::TIMEOUT_PLUGIN;

    use super::*;
    use crate::sync::Mutex;

    struct NoopAccounts;

    impl Accounts for NoopAccounts {
        fn call_starts<'call>(
            &'call self,
            _call: &'call PluginCall<'call>,
        ) -> BoxFuture<'call, Result<(), CallError>> {
            Box::pin(async { Ok(()) })
        }

        fn call_ended<'call>(
            &'call self,
            _call: &'call PluginCall<'call>,
        ) -> BoxFuture<'call, Result<(), CallError>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct CapturingExtractor {
        captured: Arc<Mutex<Option<(ExtractContentParams, CallOptions)>>>,
    }

    impl ExtractPrimitives for CapturingExtractor {
        fn name(&self) -> &'static str {
            "capturing-ext"
        }

        fn content<'call>(
            &'call self,
            _params: &'call ExtractContentParams,
        ) -> BoxFuture<'call, Result<Received, CallFailure>> {
            unreachable!("content_for_document must invoke content_with_options when implemented")
        }

        fn content_with_options<'call>(
            &'call self,
            params: &'call ExtractContentParams,
            options: CallOptions,
        ) -> Option<BoxFuture<'call, Result<Received, CallFailure>>> {
            let captured = Arc::clone(&self.captured);
            let params = params.clone();
            Some(Box::pin(async move {
                *captured.lock() = Some((params, options));
                let result = ExtractContentResult {
                    title: Some("Doc Title".to_owned()),
                    text: "Extracted text".to_owned(),
                    markdown: "# Doc Title\n\nExtracted text".to_owned(),
                    metadata: BTreeMap::from([("reader".to_owned(), "capturing".to_owned())]),
                };
                Ok(Received::of_json(serde_json::to_string(&result).unwrap()))
            }))
        }
    }

    #[test]
    fn content_for_document_enforces_network_forbidden_and_non_html_params() {
        let rt = goodfetch_test_support::runtime();
        rt.block_on(async {
            let captured = Arc::new(Mutex::new(None));
            let extractor = CapturingExtractor {
                captured: Arc::clone(&captured),
            };
            let accounts = NoopAccounts;
            let clock = Clock::system();
            let deadline = Deadline::of_resolved(None, &TIMEOUT_PLUGIN);
            let work = CountedWork::default();
            let raw_bytes = b"binary-\x00-\xff-payload";

            // Even if a caller explicitly disabled forbid_network_callbacks,
            // `content_for_document` must unconditionally enforce `true`.
            let driver = ExtractorDriver::new(&extractor, &accounts, &clock, &deadline)
                .with_counted_work(&work)
                .with_forbid_network_callbacks(false);

            let out = driver
                .content_for_document(
                    "https://docs.test/report.acme",
                    "application/x-acme",
                    raw_bytes,
                    Some("report.acme"),
                )
                .await
                .expect("content_for_document must succeed");

            assert_eq!(out.title.as_deref(), Some("Doc Title"));
            assert_eq!(out.text, "Extracted text");
            assert_eq!(work.read(CountedRow::PagePluginSerializations), 1);
            assert_eq!(work.read(CountedRow::PagePluginAnswerParses), 1);

            let (params, options) = captured
                .lock()
                .take()
                .expect("content_with_options must have been called");
            assert!(
                options.forbid_network_callbacks,
                "content_for_document must enforce forbid_network_callbacks(true)"
            );
            assert_eq!(params.url, "https://docs.test/report.acme");
            assert_eq!(
                params.html, "",
                "non-HTML document helper must pass empty html"
            );
            assert_eq!(params.handler, None);
            assert_eq!(params.content_type.as_deref(), Some("application/x-acme"));
            assert_eq!(
                params.bytes.as_deref(),
                Some(BASE64.encode(raw_bytes).as_str())
            );
            assert_eq!(params.filename.as_deref(), Some("report.acme"));

            // Also verify `filename: None` and empty `url` (offline conversion without base_url).
            driver
                .content_for_document("", "application/x-acme", b"abc", None)
                .await
                .expect("offline document without base_url/filename must succeed");
            let (params_no_file, options_no_file) = captured
                .lock()
                .take()
                .expect("second call must invoke content_with_options");
            assert!(options_no_file.forbid_network_callbacks);
            assert_eq!(params_no_file.url, "");
            assert_eq!(params_no_file.html, "");
            assert_eq!(params_no_file.handler, None);
            assert_eq!(
                params_no_file.bytes.as_deref(),
                Some(BASE64.encode(b"abc").as_str())
            );
            assert_eq!(params_no_file.filename, None);
        });
    }

    #[test]
    fn extractor_driver_records_handler_failure_on_sdk_exception_and_malformed() {
        use std::sync::Mutex;

        use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
        use goodfetch_protocol::plugin::extractor::EXTRACT_HANDLER_FAILED;

        struct RecordingAccounts {
            recorded: Arc<Mutex<Vec<crate::run_trace::HandlerFailureEntry>>>,
        }

        impl Accounts for RecordingAccounts {
            fn call_starts<'call>(
                &'call self,
                _call: &'call PluginCall<'call>,
            ) -> BoxFuture<'call, Result<(), CallError>> {
                Box::pin(async { Ok(()) })
            }

            fn call_ended<'call>(
                &'call self,
                _call: &'call PluginCall<'call>,
            ) -> BoxFuture<'call, Result<(), CallError>> {
                Box::pin(async { Ok(()) })
            }

            fn record_handler_failure<'call>(
                &'call self,
                entry: crate::run_trace::HandlerFailureEntry,
            ) -> BoxFuture<'call, ()> {
                self.recorded.lock().unwrap().push(entry);
                Box::pin(async {})
            }
        }

        struct FailingExtractor {
            malformed: bool,
        }

        impl ExtractPrimitives for FailingExtractor {
            fn name(&self) -> &'static str {
                "sdk-ext"
            }

            fn content<'call>(
                &'call self,
                _params: &'call ExtractContentParams,
            ) -> BoxFuture<'call, Result<Received, CallFailure>> {
                let malformed = self.malformed;
                Box::pin(async move {
                    if malformed {
                        return Ok(Received::of_json("{not-an-extract-result}".to_owned()));
                    }
                    let mut details = serde_json::Map::new();
                    details.insert(
                        "exception_type".to_owned(),
                        serde_json::Value::from("ParseError"),
                    );
                    details.insert(
                        "exception_message".to_owned(),
                        serde_json::Value::from("bad dom"),
                    );
                    Err(CallFailure::Answered(ErrorObject {
                        code: -32000,
                        message: "bad dom".to_owned(),
                        data: ErrorData {
                            code: EXTRACT_HANDLER_FAILED.name.to_owned(),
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
            let url = Url::parse("https://site.test/doc").unwrap();

            let err_ext = FailingExtractor { malformed: false };
            let _ = ExtractorDriver::new(&err_ext, &accounts, &clock, &deadline)
                .content(&url, "<p>hi</p>".to_owned())
                .await
                .unwrap_err();

            let bad_ext = FailingExtractor { malformed: true };
            let _ = ExtractorDriver::new(&bad_ext, &accounts, &clock, &deadline)
                .content(&url, "<p>hi</p>".to_owned())
                .await
                .unwrap_err();

            let entries = recorded.lock().unwrap();
            assert_eq!(entries.len(), 2, "{entries:?}");
            assert_eq!(entries[0].name.as_deref(), Some("sdk-ext"));
            assert_eq!(entries[0].operation.as_deref(), Some(EXTRACT_CONTENT));
            assert_eq!(entries[0].url.as_deref(), Some("https://site.test/doc"));
            assert_eq!(entries[0].exception.exception_type, "ParseError");
            assert_eq!(entries[0].exception.message, "bad dom");
            assert_eq!(entries[1].exception.exception_type, "MalformedAnswer");
        });
    }
}
