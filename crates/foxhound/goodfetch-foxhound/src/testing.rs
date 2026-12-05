//! Foxhound's testing kit (ADRs 0069, 0090 and 0105), behind the `test-util`
//! feature, which builds test values alone (ADR 0087): [`TestEngine`], a real
//! Foxhound engine linked in the test's process whose connection is a
//! [`Foxhound`], [`TestEngine::run_handler`] to test one Label's handler on a
//! saved document or Response recording, the client crate's
//! [`TestEngineOptions`] and [`ReconciliationAnswer`], and [`FakeError`],
//! which builds `Error::fake`.
//!
//! ```no_run
//! use goodfetch_foxhound::testing::{HandlerInput, SavedResponse, TestEngine, TestEngineOptions};
//! use goodfetch_foxhound::{Crawl, CrawlContext};
//!
//! # async fn test() -> Result<(), goodfetch_foxhound::Error> {
//! let engine = TestEngine::start(TestEngineOptions::new()).await?;
//! let mut crawl = Crawl::new();
//! let page = crawl.label::<()>("page")?;
//! crawl.handle(&page, |_ctx: CrawlContext<()>| async { Ok(()) })?;
//! let result = engine
//!     .run_handler(
//!         &crawl,
//!         &page,
//!         HandlerInput::new("https://shop.test/").response(SavedResponse {
//!             body: Some("<h1>Hello</h1>".to_owned()),
//!             content_type: Some("text/html".to_owned()),
//!             ..SavedResponse::default()
//!         }),
//!     )
//!     .await?;
//! assert_eq!(result.ended().kind(), "returned");
//! engine.close().await?;
//! # Ok(())
//! # }
//! ```

use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use data_encoding::BASE64;
use goodfetch_collie::testing::{connect_options, reconcile_file};
use goodfetch_collie_client::Error;
pub use goodfetch_collie_client::testing::{FakeError, ReconciliationAnswer, TestEngineOptions};
use goodfetch_protocol::catalog::{Product, SettingScope};
use goodfetch_protocol::foxhound::dataset::{
    DATASET_UNKNOWN, DatasetUnknownDetails, InvalidRecord, RECORD_INVALID, RecordInvalidDetails,
    RecordIssue,
};
use goodfetch_protocol::foxhound::error_code;
use goodfetch_protocol::foxhound::fetch::FetchTier;
pub use goodfetch_protocol::foxhound::run_handler::{
    AttemptEffect, AttemptEnd, AttemptEndError, PriorEffectAnswer, SavedResponse, StagedEnqueue,
    StagedKeyValueWrite, StagedSeed,
};
use goodfetch_protocol::foxhound::run_handler::{
    CRAWL_RUN_HANDLER, CrawlRunHandlerParams, CrawlRunHandlerResult,
};
use goodfetch_protocol::run::{Recording, RunId, RunUsage};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tempfile::TempDir;

use crate::crawl::{Crawl, CrawlId, Dataset, Label};
use crate::foxhound::{ConnectOptions, Foxhound};
use crate::settings::Settings;

#[expect(
    clippy::disallowed_types,
    reason = "const static monotonic correlation ID counter is outside loom"
)]
static NEXT_RUN_HANDLER_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A real Foxhound engine for a test, linked in its process: in a temporary
/// Goodfetch home, removed when it closes or drops, with a cleared
/// environment, `egress.offline` on, short durations and no project file
/// unless the test names one. Every Run started from it without a Response
/// recording replays an empty one, so no request reaches a site unless a Run
/// records.
#[derive(Debug)]
pub struct TestEngine {
    connection: Foxhound,
    home: TempDir,
}

impl TestEngine {
    /// Starts a Foxhound test engine with `options`.
    ///
    /// # Errors
    ///
    /// `engine_exited` when the temporary Goodfetch home cannot be made, and
    /// what [`Foxhound::connect`] fails with, such as `setting_invalid` for a
    /// project file that is not there.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it completes cancels the connection handshake
    /// and removes the temporary Goodfetch home with its `TempDir` drop.
    pub async fn start(options: TestEngineOptions) -> Result<Self, Error> {
        let home = tempfile::Builder::new()
            .prefix("goodfetch-test-engine-")
            .tempdir()
            .map_err(Error::engine_failed)?;
        let collie_options = connect_options(
            options.into_parts(),
            home.path(),
            goodfetch_protocol::settings::FOXHOUND_ENGINE_PATH_VARIABLE,
        );
        let connection = Foxhound::connect(ConnectOptions::from_collie(collie_options)).await?;
        connection.as_ref().enable_empty_replay_by_default();
        Ok(Self { connection, home })
    }

    /// The connection to the engine, on which the code under test runs
    /// unchanged.
    #[must_use]
    pub fn connection(&self) -> &Foxhound {
        &self.connection
    }

    /// Stands for a person's answer (`happened` or `did_not_happen`) about an
    /// uncertain Effect keyed by `key` in `run_id` (ADRs 0029 and 0106).
    /// Exists in the testing kit only.
    ///
    /// # Errors
    ///
    /// `run_not_found` when the temporary home holds no Run file for `run_id`,
    /// or `value_invalid` when `key` is not an uncertain Effect of that Run.
    ///
    /// # Cancel safety
    ///
    /// Not cancel safe once polled: the SQLite reconciliation runs on the
    /// connection's blocking thread pool and may still commit if the returned
    /// future is dropped. Calling `reconcile` without polling performs no I/O.
    pub async fn reconcile(
        &self,
        run_id: &RunId,
        key: &str,
        answer: ReconciliationAnswer,
    ) -> Result<(), Error> {
        let home = self.home.path().to_path_buf();
        let version = self.connection.engine().version.clone();
        let run_id = run_id.clone();
        let key = key.to_owned();
        self.connection
            .as_ref()
            .run_blocking_in_test(move || reconcile_file(&home, &version, &run_id, &key, answer))
            .await
    }

    /// Runs one Label's handler as the crawl wired it on one saved document or
    /// Response recording, in a Run of its own with one attempt, no Frontier,
    /// no Hooks, no commit and no fetch (ADR 0105). Applies ADR 0093's status
    /// rules and Label tier rules, serves `crawl_request.handle` to the calling
    /// Connection, and returns how the attempt ended together with every
    /// Record, enqueue, seed, Key-value store write, Effect and Usage the
    /// attempt staged, kept even when it ended early.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// # Errors
    ///
    /// Fails only when the handler cannot run: `label_unknown` when `label`
    /// belongs to another crawl, `label_unhandled` when `label` has no
    /// handler, `payload_invalid` for a missing, unexpected or invalid
    /// Payload, `setting_invalid` when `tier` disagrees with a forced
    /// `fetch.tier`, `response_not_recorded` when the document is absent from
    /// the recording, `recording_invalid` when a recording file cannot be read
    /// or parsed, and `setting_not_applicable` for invalid Run settings.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels the in-flight `crawl.run_handler` RPC and
    /// unregisters its correlation ID on drop; any side effect the handler's
    /// own code already ran is not rolled back.
    pub async fn run_handler<P>(
        &self,
        crawl: &Crawl<'_>,
        label: &Label<P>,
        input: HandlerInput<P>,
    ) -> Result<AttemptResult, Error> {
        let (crawl_id, labels, datasets, declared) =
            crawl.run_handler_declarations(label.name(), label.crawl_id())?;
        let client = self.connection.as_ref();
        let crawl_requests = self.connection.crawl_requests();

        let payload = input.payload.transpose()?;
        let settings = input.settings.within(SettingScope::Run)?;
        let response = match (input.response, input.response_file) {
            (base, Some(path)) => {
                let mut saved = base.unwrap_or_default();
                let bytes = client
                    .run_blocking_in_test(move || read_saved_file(&path))
                    .await?;
                if saved.content_type.is_none()
                    && !saved
                        .headers
                        .keys()
                        .any(|key| key.eq_ignore_ascii_case("content-type"))
                    && let Some(content_type) = inferred_content_type(&bytes.0)
                {
                    saved.content_type = Some(content_type.to_owned());
                }
                saved.body = None;
                saved.body_base64 = Some(BASE64.encode(&bytes.1));
                Some(saved)
            }
            (saved, None) => saved,
        };

        let (recording, recording_bytes) = match input.recording {
            Some(path) => {
                let path_str = path.to_string_lossy().into_owned();
                client
                    .prepare_recording(Some(Recording::replay(path_str)))
                    .await?
            }
            None => (Some(Recording::replay("")), Some(String::new())),
        };

        let request_id = format!(
            "run-handler-{}",
            NEXT_RUN_HANDLER_ID.fetch_add(1, Ordering::Relaxed)
        );
        let params = CrawlRunHandlerParams {
            labels,
            datasets,
            label: label.name().to_owned(),
            url: input.url,
            payload,
            response,
            recording,
            recording_bytes,
            tier: input.tier,
            attempt: input.attempt,
            depth: input.depth,
            effects: input.effects,
            request_id: Some(request_id.clone()),
            settings,
        };

        crawl_requests.open(client)?;
        let _registration = crawl_requests.register_run_handler(request_id.clone());
        let rpc = std::future::IntoFuture::into_future(
            client.call::<CrawlRunHandlerResult>(CRAWL_RUN_HANDLER.name, &params),
        );
        tokio::pin!(rpc);

        let result = loop {
            tokio::select! {
                biased;
                rpc_result = &mut rpc => break rpc_result?,
                maybe_call = crawl_requests.next_run_handler(&request_id) => {
                    if let Some(call) = maybe_call {
                        let run_id_text = call.param_str("run_id").unwrap_or("run-handler");
                        let run_id = RunId::parse(run_id_text).unwrap_or_else(|_| {
                            RunId::parse("run-handler").expect("invariant: valid fallback RunId")
                        });
                        let ephemeral = client.ephemeral_run(run_id, Product::Foxhound);
                        crawl
                            .attempt_ephemeral(call, client, &ephemeral, &declared)
                            .await;
                    } else {
                        break rpc.await?;
                    }
                }
            }
        };

        Ok(AttemptResult {
            crawl: crawl_id,
            result,
        })
    }

    /// Closes the connection, then removes the temporary Goodfetch home.
    ///
    /// # Errors
    ///
    /// What [`Foxhound::close`] fails with; the home is removed even then.
    ///
    /// # Cancel safety
    ///
    /// Not cancel safe once polled: dropping the future consumes `self` and
    /// drops the connection and temporary Goodfetch home immediately without
    /// waiting for graceful engine shutdown.
    pub async fn close(self) -> Result<(), Error> {
        let closed = self.connection.close().await;
        drop(self.home);
        closed
    }
}

impl goodfetch_collie_client::testing::TestEngine<Foxhound> for TestEngine {
    fn connection(&self) -> &Foxhound {
        Self::connection(self)
    }

    async fn reconcile(
        &self,
        run_id: &RunId,
        key: &str,
        answer: ReconciliationAnswer,
    ) -> Result<(), Error> {
        Self::reconcile(self, run_id, key, answer).await
    }

    async fn close(self) -> Result<(), Error> {
        Self::close(self).await
    }
}

/// What [`TestEngine::run_handler`] runs a Label's handler on (ADR 0105): the
/// request URL, typed Payload matching `Label<P>`, inline or file-backed saved
/// document, optional Response recording, fetch tier, attempt number, depth,
/// prior Effect answers and Run settings.
#[derive(Debug)]
pub struct HandlerInput<P = ()> {
    url: String,
    payload: Option<Result<Value, Error>>,
    response: Option<SavedResponse>,
    response_file: Option<PathBuf>,
    recording: Option<PathBuf>,
    tier: Option<FetchTier>,
    attempt: Option<u32>,
    depth: Option<u32>,
    effects: BTreeMap<String, PriorEffectAnswer>,
    settings: Settings,
    _payload: PhantomData<fn() -> P>,
}

impl HandlerInput<()> {
    /// Creates an input for `url` with default attempt (1), depth (0), tier
    /// (`http`, or the Label's forced `fetch.tier`), and no inline response or
    /// recording.
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            payload: None,
            response: None,
            response_file: None,
            recording: None,
            tier: None,
            attempt: None,
            depth: None,
            effects: BTreeMap::new(),
            settings: Settings::new(),
            _payload: PhantomData,
        }
    }
}

impl<P> HandlerInput<P> {
    /// Sets the request Payload, typing this input as `HandlerInput<Q>` to
    /// match a `Label<Q>` (ADR 0105).
    #[must_use]
    pub fn payload<Q: Serialize>(self, payload: &Q) -> HandlerInput<Q> {
        HandlerInput {
            url: self.url,
            payload: Some(
                serde_json::to_value(payload).map_err(|error| {
                    Error::of_program(Box::new(error), error_code::PAYLOAD_INVALID)
                }),
            ),
            response: self.response,
            response_file: self.response_file,
            recording: self.recording,
            tier: self.tier,
            attempt: self.attempt,
            depth: self.depth,
            effects: self.effects,
            settings: self.settings,
            _payload: PhantomData,
        }
    }

    /// Sets the inline saved document response (`status`, `headers`,
    /// `content_type`, `body` or `body_base64`).
    #[must_use]
    pub fn response(mut self, response: SavedResponse) -> Self {
        self.response = Some(response);
        self
    }

    /// Reads the saved document body from `path` on the program's machine.
    /// Combines with any `status`, `headers`, or `content_type` set via
    /// [`Self::response`].
    #[must_use]
    pub fn response_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.response_file = Some(path.into());
        self
    }

    /// Sets a Response recording file replayed for any further requests the
    /// handler makes, and for the document itself when no inline or file
    /// response is given.
    #[must_use]
    pub fn recording(mut self, path: impl Into<PathBuf>) -> Self {
        self.recording = Some(path.into());
        self
    }

    /// Sets the fetch tier to serve the document on (`http` by default, or the
    /// Label's forced `fetch.tier`; disagreeing with a forced tier fails with
    /// `setting_invalid` naming `fetch.tier`).
    #[must_use]
    pub fn tier(mut self, tier: FetchTier) -> Self {
        self.tier = Some(tier);
        self
    }

    /// Sets the 1-based attempt number seen on `ctx.attempt()` (1 by default).
    #[must_use]
    pub fn attempt(mut self, attempt: u32) -> Self {
        self.attempt = Some(attempt);
        self
    }

    /// Sets the crawl depth seen on `ctx.request().depth` (0 by default).
    #[must_use]
    pub fn depth(mut self, depth: u32) -> Self {
        self.depth = Some(depth);
        self
    }

    /// Seeds a prior Effect journal answer for `key` (ADRs 0105 and 0106).
    #[must_use]
    pub fn effect(mut self, key: impl Into<String>, answer: PriorEffectAnswer) -> Self {
        self.effects.insert(key.into(), answer);
        self
    }

    /// Sets Run-layer settings layered beneath Label settings.
    #[must_use]
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }
}

/// What [`TestEngine::run_handler`] returns: how the attempt ended and
/// everything it staged, kept even when the attempt ended early (ADR 0105).
#[derive(Clone, Debug)]
pub struct AttemptResult {
    crawl: CrawlId,
    result: CrawlRunHandlerResult,
}

impl AttemptResult {
    /// How the attempt ended (`returned`, `skipped`, `retry_requested`,
    /// `escalated`, `blocked`, `failed`, or an unknown kind kept as received).
    #[must_use]
    pub fn ended(&self) -> &AttemptEnd {
        &self.result.ended
    }

    /// The fetch tier the attempt ran on.
    #[must_use]
    pub fn tier(&self) -> &FetchTier {
        &self.result.tier
    }

    /// Every Record the attempt staged into `dataset`, parsed as `I` and kept
    /// even when the attempt ended early (ADR 0105).
    ///
    /// # Errors
    ///
    /// `dataset_unknown` when `dataset` belongs to another crawl, or
    /// `record_invalid` when a staged Record does not deserialize as `I`.
    pub fn records<I: DeserializeOwned>(&self, dataset: &Dataset<I>) -> Result<Vec<I>, Error> {
        if dataset.crawl_id() != self.crawl {
            return Err(Error::of_sdk(
                &DATASET_UNKNOWN,
                &format!(
                    "the crawl does not declare the Dataset `{}`",
                    dataset.name()
                ),
                "Use a Dataset declared on the same Crawl passed to `run_handler`.",
                &DatasetUnknownDetails {
                    dataset: dataset.name().to_owned(),
                    declared: self.result.records.keys().cloned().collect(),
                },
            ));
        }
        let Some(raw) = self.result.records.get(dataset.name()) else {
            return Ok(Vec::new());
        };
        raw.iter()
            .enumerate()
            .map(|(index, value)| {
                serde_json::from_value(value.clone()).map_err(|error| {
                    Error::of_sdk(
                        &RECORD_INVALID,
                        &format!(
                            "staged Record {index} of Dataset `{}` does not read as its Rust type: {error}",
                            dataset.name()
                        ),
                        "Match the Dataset's Rust type to the Records the handler pushes.",
                        &RecordInvalidDetails {
                            dataset: dataset.name().to_owned(),
                            records: vec![InvalidRecord {
                                position: u64::try_from(index).unwrap_or(u64::MAX),
                                issues: vec![RecordIssue {
                                    path: String::new(),
                                    message: error.to_string(),
                                }],
                            }],
                            number: None,
                        },
                    )
                })
            })
            .collect()
    }

    /// Every enqueue and `enqueueLinks` answer recorded during the attempt.
    #[must_use]
    pub fn enqueued(&self) -> &[StagedEnqueue] {
        &self.result.enqueued
    }

    /// Every live seed (`addSeed` / `addSeeds`) answer recorded during the
    /// attempt.
    #[must_use]
    pub fn seeds(&self) -> &[StagedSeed] {
        &self.result.seeds
    }

    /// Every Key-value store write staged during the attempt.
    #[must_use]
    pub fn key_value_writes(&self) -> &[StagedKeyValueWrite] {
        &self.result.key_value_writes
    }

    /// Every Effect declared during the attempt.
    #[must_use]
    pub fn effects(&self) -> &[AttemptEffect] {
        &self.result.effects
    }

    /// Resource and model usage of the attempt's Run.
    #[must_use]
    pub fn usage(&self) -> &RunUsage {
        &self.result.usage
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on the Connection's tracked blocking thread pool via `run_blocking_in_test`, off the Tokio async worker (ADR 0060)"
)]
fn read_saved_file(path: &Path) -> Result<(PathBuf, Vec<u8>), Error> {
    let bytes = std::fs::read(path).map_err(|error| {
        Error::of_program(
            Box::new(error),
            goodfetch_protocol::error_code::ErrorCode::VALUE_INVALID,
        )
    })?;
    Ok((path.to_path_buf(), bytes))
}

fn inferred_content_type(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html" | "htm") => Some("text/html; charset=utf-8"),
        Some("json") => Some("application/json; charset=utf-8"),
        Some("xml") => Some("application/xml; charset=utf-8"),
        Some("txt") => Some("text/plain; charset=utf-8"),
        _ => None,
    }
}
