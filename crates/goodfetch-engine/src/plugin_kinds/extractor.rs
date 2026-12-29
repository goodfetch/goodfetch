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

use super::{
    Accounts, Failure, PluginCall, Primitive, SdkCallBounds, SdkHandlerFailed, accounted,
    call_sdk_handler_bounded,
};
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

    /// Answers `extract.content` for `params` under `options` (including
    /// `deadline`, `forbid_network_callbacks`, and caller `cancel`).
    fn content<'call>(
        &'call self,
        params: &'call ExtractContentParams,
        options: CallOptions,
    ) -> BoxFuture<'call, Result<Received, CallFailure>>;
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
        options: CallOptions,
    ) -> BoxFuture<'call, Result<Received, CallFailure>> {
        Box::pin(self.instance.call_under(EXTRACT_CONTENT, params, options))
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
        options: CallOptions,
    ) -> Result<Received, CallFailure> {
        let wire_params = ExtractContentParams {
            url: params.url.clone(),
            html: params.html.clone(),
            handler: Some(self.name.clone()),
            content_type: params.content_type.clone(),
            bytes: params.bytes.clone(),
            filename: params.filename.clone(),
        };
        call_sdk_handler_bounded(
            &self.client,
            &self.clock,
            EXTRACT_CONTENT,
            &wire_params,
            SdkCallBounds {
                deadline: options
                    .deadline
                    .as_ref()
                    .map(|d| (d, WaitedFor::PLUGIN_ANSWER)),
                enclosing: options.enclosing.as_ref(),
                cancel: options.cancel.as_ref(),
            },
            || unavailable(&self.name),
            SdkHandlerFailed {
                code: EXTRACT_HANDLER_FAILED.name,
                extra_details: &[
                    ("extractor", &self.name),
                    ("handler", &self.name),
                    ("url", &params.url),
                ],
            },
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
        options: CallOptions,
    ) -> BoxFuture<'call, Result<Received, CallFailure>> {
        Box::pin(self.call_client(params, options))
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
        options: CallOptions,
    ) -> BoxFuture<'call, Result<Received, CallFailure>> {
        match self {
            Self::Process(extractor) => extractor.content(params, options),
            Self::Sdk(extractor) => extractor.content(params, options),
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
        accounted::run(
            call,
            self.accounts,
            self.clock,
            self.read_params(params, forbid_network_callbacks),
            |failure| Some(failure.error().code()),
            |_, refused| Failure::Refused(refused),
        )
        .await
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
        let received = self
            .implementation
            .content(&params, options)
            .await
            .map_err(|failure| Failure::of(failure, handler_failed))?;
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
            params: &'call ExtractContentParams,
            options: CallOptions,
        ) -> BoxFuture<'call, Result<Received, CallFailure>> {
            let captured = Arc::clone(&self.captured);
            let params = params.clone();
            Box::pin(async move {
                *captured.lock() = Some((params, options));
                let result = ExtractContentResult {
                    title: Some("Doc Title".to_owned()),
                    text: "Extracted text".to_owned(),
                    markdown: "# Doc Title\n\nExtracted text".to_owned(),
                    metadata: BTreeMap::from([("reader".to_owned(), "capturing".to_owned())]),
                };
                Ok(Received::of_json(serde_json::to_string(&result).unwrap()))
            })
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
                .expect("ExtractPrimitives::content must have been called");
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
                .expect("second call must invoke ExtractPrimitives::content");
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

    #[expect(
        clippy::disallowed_methods,
        reason = "in-process unit test drives SdkExtractor on a paused Clock (ADR 0059)"
    )]
    #[test]
    fn run_extractor_sdk_honors_caller_cancel_and_sends_cancel_notification() {
        use std::time::{Duration, UNIX_EPOCH};

        use goodfetch_protocol::connection::CALL_CANCELLED;
        use goodfetch_protocol::settings::SettingsLayer;

        use crate::client::Outgoing;

        goodfetch_test_support::runtime().block_on(async {
            let clock = Clock::paused(UNIX_EPOCH + Duration::from_hours(490_000));
            let (client, mut outgoing) = Client::new();
            let extractor = RunExtractor::Sdk(SdkExtractor::new(
                "sdk-ext".to_owned(),
                client,
                clock,
            ));
            let deadline = Deadline::given(&TIMEOUT_PLUGIN, 5_000, SettingsLayer::Default);
            let cancel = CancellationToken::new();
            let driver = ExtractorDriver::new(&extractor, &NoopAccounts, &clock, &deadline)
                .with_cancel(cancel.clone());
            let url = Url::parse("https://example.test/page").unwrap();

            let call_fut = driver.content(&url, "<p>hello</p>".to_owned());
            tokio::pin!(call_fut);

            let (sent_id, _reply) = tokio::select! {
                biased;
                res = &mut call_fut => panic!("expected request before cancel, got {res:?}"),
                req = outgoing.recv() => match req {
                    Some(Outgoing::Request { id, method, reply, .. }) => {
                        assert_eq!(method, EXTRACT_CONTENT);
                        (id, reply)
                    }
                    _ => panic!("expected Outgoing::Request"),
                }
            };

            cancel.cancel();

            // Must resolve promptly without waiting for the 5s deadline.
            let outcome = tokio::time::timeout(Duration::from_millis(50), &mut call_fut)
                .await
                .expect("cancelling CallOptions.cancel must abort SdkExtractor without waiting for deadline");
            let failure = outcome.expect_err("cancelled call must fail");
            assert_eq!(failure.error().code(), CALL_CANCELLED.name);

            match outgoing.try_recv() {
                Ok(Outgoing::Cancel(cancel_id)) => assert_eq!(cancel_id, sent_id),
                _ => panic!("expected Outgoing::Cancel({sent_id:?})"),
            }
        });
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "in-process unit test drives SdkExtractor on a paused Clock (ADR 0059)"
    )]
    #[test]
    fn run_extractor_sdk_honors_deadline_and_sends_cancel_notification() {
        use std::time::{Duration, UNIX_EPOCH};

        use goodfetch_protocol::settings::SettingsLayer;

        use crate::client::Outgoing;

        goodfetch_test_support::runtime().block_on(async {
            let clock = Clock::paused(UNIX_EPOCH + Duration::from_hours(490_000));
            let (client, mut outgoing) = Client::new();
            let extractor =
                RunExtractor::Sdk(SdkExtractor::new("sdk-ext".to_owned(), client, clock));
            let deadline = Deadline::given(&TIMEOUT_PLUGIN, 500, SettingsLayer::Default);
            let driver = ExtractorDriver::new(&extractor, &NoopAccounts, &clock, &deadline);
            let url = Url::parse("https://example.test/page").unwrap();

            let call_fut = driver.content(&url, "<p>slow</p>".to_owned());
            tokio::pin!(call_fut);

            let (sent_id, _reply) = tokio::select! {
                biased;
                res = &mut call_fut => panic!("expected request before deadline, got {res:?}"),
                req = outgoing.recv() => match req {
                    Some(Outgoing::Request { id, method, reply, .. }) => {
                        assert_eq!(method, EXTRACT_CONTENT);
                        (id, reply)
                    }
                    _ => panic!("expected Outgoing::Request"),
                }
            };

            tokio::time::advance(Duration::from_secs(1)).await;
            let outcome = call_fut.await;
            assert!(
                matches!(outcome, Err(Failure::DeadlineExceeded(_))),
                "expected DeadlineExceeded, got {outcome:?}"
            );
            match outgoing.try_recv() {
                Ok(Outgoing::Cancel(cancel_id)) => assert_eq!(cancel_id, sent_id),
                _ => panic!("expected Outgoing::Cancel({sent_id:?})"),
            }
        });
    }
}
