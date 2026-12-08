//! `page.observe` and `locator.observe` operation handlers (ADRs 0091 and 0101;
//! issue #829).

use std::fmt::Write as _;
use std::future::Future;
use std::sync::Arc;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::{Deadline, safe_end};
use goodfetch_engine::ledger::Reservation;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_model_providers::{
    ModelDriver, ModelFailure, ModelJournal, build_declared_provider, resolve_model_reference,
};
use goodfetch_page::locator::{LocatorRef, render, validate};
use goodfetch_protocol::connection::{
    CALL_CANCELLED, CLOSED, CallCancelledDetails, CancelledBy, WaitedFor,
};
use goodfetch_protocol::page::observe::{
    LOCATOR_OBSERVE, LocatorObserveParams, ObserveResult, Observed, PAGE_OBSERVE,
    PageObserveParams, StepReport, StepSource,
};
use goodfetch_protocol::page::{Locator, PageId};
use goodfetch_protocol::settings::{TIMEOUT_AI, TIMEOUT_MODEL};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::compile::{CompileCall, compile_observe};
use crate::observation::ObservationSource;

enum TimeoutOverride {
    Inherit,
    None,
    Millis(u64),
}

impl TimeoutOverride {
    fn resolve(self, scope: &Deadline) -> Result<Option<Deadline>, CallError> {
        match self {
            Self::Inherit => Ok(Some(scope.clone())),
            Self::None => Ok(None),
            Self::Millis(millis) => Deadline::argument(&TIMEOUT_AI, millis).map(Some),
        }
    }
}

struct ObserveCall {
    operation_name: &'static str,
    page_id: PageId,
    scope: Option<Locator>,
    instruction: String,
    model_override: Option<String>,
    timeout: TimeoutOverride,
}

/// Handles `page.observe`.
pub(crate) async fn handle_page_observe(
    params: PageObserveParams,
    context: CallContext,
    source: Arc<dyn ObservationSource>,
) -> Result<ObserveResult, CallError> {
    let timeout = match params.timeout {
        None => TimeoutOverride::Inherit,
        Some(None) => TimeoutOverride::None,
        Some(Some(millis)) => TimeoutOverride::Millis(millis),
    };
    run_observe(
        ObserveCall {
            operation_name: PAGE_OBSERVE.name,
            page_id: params.page_id,
            scope: None,
            instruction: params.instruction,
            model_override: params.model,
            timeout,
        },
        context,
        source,
    )
    .await
}

/// Handles `locator.observe`.
pub(crate) async fn handle_locator_observe(
    params: LocatorObserveParams,
    context: CallContext,
    source: Arc<dyn ObservationSource>,
) -> Result<ObserveResult, CallError> {
    validate(LocatorRef::of(&params.locator))?;
    let page_id = params.locator.page_id.clone();
    let timeout = match params.timeout {
        None => TimeoutOverride::Inherit,
        Some(None) => TimeoutOverride::None,
        Some(Some(millis)) => TimeoutOverride::Millis(millis),
    };
    run_observe(
        ObserveCall {
            operation_name: LOCATOR_OBSERVE.name,
            page_id,
            scope: Some(params.locator),
            instruction: params.instruction,
            model_override: params.model,
            timeout,
        },
        context,
        source,
    )
    .await
}

async fn run_observe(
    request: ObserveCall,
    context: CallContext,
    source: Arc<dyn ObservationSource>,
) -> Result<ObserveResult, CallError> {
    let ObserveCall {
        operation_name,
        page_id,
        scope,
        instruction,
        model_override,
        timeout,
    } = request;

    // Reject `timeout: 0` immediately with `setting_invalid` (ADR 0080).
    if let TimeoutOverride::Millis(millis) = timeout {
        let _ = Deadline::argument(&TIMEOUT_AI, millis)?;
    }

    let page_info = context
        .page_info(page_id.0.as_str())
        .await?
        .ok_or_else(|| page_closed(&page_id))?;
    let run = context
        .runs()
        .live(page_info.run_id)
        .await
        .map_err(|_| page_closed(&page_id))?;

    let effective_settings = run.identity.settings().map(|run_settings| {
        run_settings
            .resolved()
            .for_page(&page_info.session_settings, &page_info.page_settings)
    });
    let settings = effective_settings.as_ref();
    let scope_ai_deadline = Deadline::of_resolved(settings, &TIMEOUT_AI);
    let enclosing_timeout = timeout.resolve(&scope_ai_deadline)?;
    let attempt_timeout = Deadline::of_resolved(settings, &TIMEOUT_MODEL);

    let reference = resolve_model_reference(model_override.as_deref(), settings)
        .map_err(ModelFailure::into_call_error)?;

    let clock = run.identity.clock();
    let cancel = context.child_cancellation();
    let budget = EnclosingBudget::new(&clock, enclosing_timeout.as_ref(), &cancel);

    let observation = budget
        .run(source.observe(&page_id, scope.as_ref(), &context))
        .await?;

    let resolved_provider = budget
        .run(async {
            build_declared_provider(
                reference.clone(),
                settings,
                run.keys.secrets(),
                Some(run.identity.id()),
                clock,
                run.identity.owner(),
                Some(run.charging.clone()),
            )
            .await
            .map_err(ModelFailure::into_call_error)
        })
        .await?;

    let journal = ModelJournal::new(
        run.state.clone(),
        clock,
        run.keys.secrets().mask().masks().clone(),
    );
    let entropy = run.entropy.fork().await;
    let driver = ModelDriver::new(resolved_provider.adapter, clock, entropy)
        .with_journal(journal)
        .with_trace(run.trace.clone());

    let journal_key = observe_journal_key(
        operation_name,
        &page_id,
        scope.as_ref(),
        &instruction,
        reference.as_str(),
        &observation.url,
        &observation.snapshot,
    );

    let reservation = Reservation::default();
    let compiled = compile_observe(
        &driver,
        reference.as_str(),
        &instruction,
        &observation,
        CompileCall {
            run: &run.identity,
            reservation: &reservation,
            attempt_timeout: Some(&attempt_timeout),
            enclosing_timeout: enclosing_timeout.as_ref(),
            enclosing_started: Some(budget.started),
            cancellation: &cancel,
            journal_key: Some(&journal_key),
        },
    )
    .await
    .map_err(ModelFailure::into_call_error)?;

    Ok(finish_observe(compiled, context.form(), reference.as_str()))
}

fn page_closed(page_id: &PageId) -> CallError {
    CallError::new(
        &CLOSED,
        format!("the page `{}` is closed, or its Run ended", page_id.0),
        &json!({ "page_id": page_id }),
    )
}

struct EnclosingBudget<'a> {
    clock: &'a Clock,
    started: Instant,
    timeout: Option<&'a Deadline>,
    end: Option<Instant>,
    cancel: &'a CancellationToken,
}

impl<'a> EnclosingBudget<'a> {
    fn new(clock: &'a Clock, timeout: Option<&'a Deadline>, cancel: &'a CancellationToken) -> Self {
        let started = clock.now();
        let end = timeout.and_then(|deadline| safe_end(started, deadline.duration()));
        Self {
            clock,
            started,
            timeout,
            end,
            cancel,
        }
    }

    async fn run<T>(
        &self,
        work: impl Future<Output = Result<T, CallError>>,
    ) -> Result<T, CallError> {
        if self.cancel.is_cancelled() {
            return Err(call_cancelled());
        }
        if let (Some(deadline), Some(end)) = (self.timeout, self.end)
            && self.clock.now() >= end
        {
            return Err(deadline.exceeded(
                WaitedFor::ANSWER,
                self.clock.now().saturating_duration_since(self.started),
            ));
        }
        match (self.timeout, self.end) {
            (Some(deadline), Some(end)) => {
                tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => Err(call_cancelled()),
                    answer = work => answer,
                    () = self.clock.sleep_until(end) => Err(deadline.exceeded(
                        WaitedFor::ANSWER,
                        self.clock.now().saturating_duration_since(self.started),
                    )),
                }
            }
            _ => {
                tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => Err(call_cancelled()),
                    answer = work => answer,
                }
            }
        }
    }
}

fn call_cancelled() -> CallError {
    CallError::new(
        &CALL_CANCELLED,
        "observe call was cancelled",
        &CallCancelledDetails {
            by: CancelledBy::Client,
            closed: None,
            person: None,
        },
    )
}

fn finish_observe(
    compiled: crate::compile::CompiledObserve,
    form: goodfetch_protocol::connection::Form,
    model_reference: &str,
) -> ObserveResult {
    let output = compiled
        .candidates
        .into_iter()
        .map(|candidate| {
            let code = render(form, LocatorRef::of(&candidate.locator), None);
            Observed {
                locator: candidate.locator,
                description: candidate.description,
                code,
            }
        })
        .collect();
    let step = if compiled.from_journal {
        StepReport {
            source: StepSource::Journal,
            model: None,
        }
    } else {
        StepReport {
            source: StepSource::Model,
            model: Some(model_reference.to_owned()),
        }
    };
    ObserveResult {
        output,
        step,
        usage: compiled.usage,
    }
}

fn observe_journal_key(
    operation_name: &str,
    page_id: &PageId,
    scope: Option<&Locator>,
    instruction: &str,
    model: &str,
    url: &str,
    snapshot: &str,
) -> String {
    let mut hasher = Sha256::new();
    for field in [
        operation_name,
        page_id.0.as_str(),
        model,
        instruction,
        url,
        snapshot,
    ] {
        hasher.update(field.len().to_le_bytes());
        hasher.update(field.as_bytes());
    }
    if let Some(locator) = scope {
        let rendered =
            serde_json::to_string(locator).expect("invariant: Locator always serializes to JSON");
        hasher.update(rendered.len().to_le_bytes());
        hasher.update(rendered.as_bytes());
    }
    let digest = hasher.finalize();
    let mut key = String::with_capacity(8 + digest.len() * 2);
    key.push_str("observe:");
    for byte in digest {
        let _ = write!(key, "{byte:02x}");
    }
    key
}

#[cfg(test)]
pub(crate) mod test_support {
    #![expect(
        clippy::disallowed_methods,
        reason = "unit tests run on the test Clock and Entropy (ADR 0059)"
    )]

    use std::future::Future;
    use std::sync::Arc;

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::runs::RunParts;
    use goodfetch_engine::sync::AsyncMutex;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_engine::{
        CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine, Handler,
        Identity,
    };
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
        schema_of,
    };
    use goodfetch_protocol::jsonrpc::ProtocolFailure;
    use goodfetch_protocol::run::RunId;
    use goodfetch_test_support::TestEnv;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    const PROBE: Operation = Operation {
        name: "test.plan_probe",
        description: "Runs a test closure inside a live Run.",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: PROTOCOL_VERSION,
    };

    pub(crate) async fn run_session(
        env: &TestEnv,
        composition: Composition,
        clock: Clock,
        hello: Value,
        messages: Vec<Value>,
    ) -> Vec<Value> {
        let identity = Identity {
            product: Product::Collie,
            product_version: goodfetch_test_client::product_version(),
            channel: Channel::CratesIo,
        };
        let engine =
            Engine::new(identity, &composition).expect("invariant: test composition composes");
        let deps = Dependencies {
            environment: std::collections::BTreeMap::new(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned()),
            clock,
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        };
        let (network, dialer) = transport::in_memory();
        let (served, replies) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            async move {
                let (reader, mut writer) = dialer.connect().await.unwrap().split();
                let mut lines = BufReader::new(reader).lines();
                let mut out = Vec::with_capacity(messages.len());
                for message in std::iter::once(hello).chain(messages) {
                    let mut line = serde_json::to_vec(&message).unwrap();
                    line.push(b'\n');
                    writer.write_all(&line).await.unwrap();
                    let reply = loop {
                        let line = lines.next_line().await.unwrap().unwrap();
                        let reply: Value = serde_json::from_str(&line).unwrap();
                        if reply["id"] == message["id"] {
                            break reply;
                        }
                    };
                    out.push(reply);
                }
                writer.shutdown().await.unwrap();
                out
            }
        );
        served.expect("invariant: in-memory engine finished cleanly");
        drop(engine);
        drop(composition);
        replies
    }

    pub(crate) async fn with_live_run<T, F, Fut>(body: F) -> T
    where
        T: Send + 'static,
        F: FnOnce(RunParts) -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
    {
        let body_slot = Arc::new(AsyncMutex::new(Some(body)));
        let result_slot: Arc<AsyncMutex<Option<T>>> = Arc::new(AsyncMutex::new(None));
        let body_for_handler = Arc::clone(&body_slot);
        let result_for_handler = Arc::clone(&result_slot);

        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(
                Contribution::new("test-plan-probe").with_handler(Handler::new(
                    &PROBE,
                    move |params: Value, context: CallContext| {
                        let body_slot = Arc::clone(&body_for_handler);
                        let result_slot = Arc::clone(&result_for_handler);
                        async move {
                            let id = params["run_id"].as_str().unwrap_or("plan-test-run");
                            let run_id = RunId::parse(id).map_err(|err| {
                                CallError::protocol(ProtocolFailure::InternalError, err.to_string())
                            })?;
                            let run = context.runs().live(run_id).await.map_err(|err| {
                                CallError::protocol(ProtocolFailure::InternalError, err.to_string())
                            })?;
                            let func = body_slot.lock().await.take().expect("probe runs once");
                            *result_slot.lock().await = Some(func(run).await);
                            Ok::<Value, CallError>(json!({ "ok": true }))
                        }
                    },
                )),
            );

        let env = TestEnv::new();
        let replies = run_session(
            &env,
            composition,
            Clock::paused(env.start_time()),
            goodfetch_test_client::hello(Product::Collie),
            vec![
                json!({ "jsonrpc": "2.0", "id": 1, "method": "run.start", "params": { "run_id": "plan-test-run" } }),
                json!({ "jsonrpc": "2.0", "id": 2, "method": PROBE.name, "params": { "run_id": "plan-test-run" } }),
            ],
        )
        .await;
        for reply in replies {
            assert!(reply.get("result").is_some(), "unexpected error: {reply}");
        }
        result_slot
            .lock()
            .await
            .take()
            .expect("probe stored its result")
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::disallowed_methods,
        reason = "in-memory engine tests use the test Clock and Entropy (ADR 0059)"
    )]
    #![expect(
        clippy::doc_markdown,
        reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
    )]

    use std::collections::BTreeMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::{CallContext, Composition, Contribution, RunOfCall};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::Surface;
    use goodfetch_protocol::page::observe::{ObserveResult, StepSource};
    use goodfetch_protocol::page::{Locator, PageId};
    use goodfetch_protocol::run::RunId;
    use goodfetch_test_support::TestEnv;
    use httpmock::prelude::*;
    use serde_json::{Value, json};

    use crate::contribution::{contribution, contribution_with};
    use crate::observation::{Observation, ObservationAnswer, ObservationSource};

    struct FixedPageRun {
        page_id: String,
        run_id: RunId,
    }

    impl RunOfCall for FixedPageRun {
        fn page_run<'a>(
            &'a self,
            page_id: &'a str,
        ) -> Pin<Box<dyn Future<Output = Option<RunId>> + Send + 'a>> {
            let found = (page_id == self.page_id).then(|| self.run_id.clone());
            Box::pin(std::future::ready(found))
        }

        fn session_run(&self, _session_id: &str) -> Option<RunId> {
            None
        }
    }

    #[derive(Clone)]
    struct StaticObservationSource {
        observation: Observation,
    }

    impl ObservationSource for StaticObservationSource {
        fn observe<'a>(
            &'a self,
            page_id: &'a PageId,
            scope: Option<&'a Locator>,
            _context: &'a CallContext,
        ) -> ObservationAnswer<'a> {
            let mut obs = self.observation.clone();
            obs.page_id = page_id.clone();
            obs.scope = scope.cloned();
            Box::pin(std::future::ready(Ok(obs)))
        }
    }

    fn fixture_observation() -> Observation {
        let page_id = PageId("page-1".to_owned());
        let mut elements = BTreeMap::new();
        elements.insert(
            "e1".to_owned(),
            Locator::new(page_id.clone(), "a[title=\"it's\"]"),
        );
        elements.insert("e2".to_owned(), Locator::new(page_id.clone(), "button.cta"));
        Observation {
            page_id,
            url: "https://shop.test/".to_owned(),
            scope: None,
            snapshot: "- link \"Sign in\" [ref=e1]\n- button \"Start\" [ref=e2]".to_owned(),
            elements,
        }
    }

    fn provider_start_params(run_id: &str, base_url: &str) -> Value {
        json!({
            "run_id": run_id,
            "settings": {
                "ai": {
                    "model": "lab/qwen3",
                    "providers": {
                        "lab": {
                            "format": "openai",
                            "base_url": base_url
                        }
                    }
                }
            }
        })
    }

    use super::test_support::run_session;

    fn test_composition(run_id: &str, source: impl ObservationSource + 'static) -> Composition {
        let page_runs = Arc::new(FixedPageRun {
            page_id: "page-1".to_owned(),
            run_id: RunId::parse(run_id).unwrap(),
        });
        Composition::default()
            .with(goodfetch_engine::contribution())
            .with(Contribution::new("test-page-runs").with_run_of_call(page_runs))
            .with(contribution_with(source))
    }

    fn sse_completion(content: &str, prompt_tokens: u64, completion_tokens: u64) -> String {
        let chunk_1 = json!({
            "id": "chatcmpl-obs-1",
            "object": "chat.completion.chunk",
            "created": 1_760_000_000_u64,
            "model": "qwen3",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": content },
                "finish_reason": null
            }]
        });
        let chunk_2 = json!({
            "id": "chatcmpl-obs-1",
            "object": "chat.completion.chunk",
            "created": 1_760_000_000_u64,
            "model": "qwen3",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
                "total_tokens": prompt_tokens + completion_tokens
            }
        });
        format!("data: {chunk_1}\n\ndata: {chunk_2}\n\ndata: [DONE]\n\n")
    }

    fn hello_for(surface: Surface) -> Value {
        let mut msg = goodfetch_test_client::hello(Product::Collie);
        msg["params"]["surface"] = json!(surface);
        msg
    }

    fn rpc_call(id: u64, method: &str, params: &Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    /// `page.observe` and `locator.observe` call the declared OpenAI-compatible
    /// provider, render `Observed.code` in the caller's language form, return
    /// `StepSource::Model` + `ModelUsage`, and replay from `effect_journal` as
    /// `StepSource::Journal` across a killed and resumed Run without a second
    /// HTTP request (ADRs 0010, 0079, 0091 and 0101; issue #829).
    /// Covers: story:9-3, story:9-76, story:9-78
    #[test]
    fn page_and_locator_observe_render_code_and_replay_across_kill_resume() {
        goodfetch_test_support::real_time_runtime().block_on(async {
            let server = MockServer::start_async().await;
            let body = sse_completion(
                r#"{"candidates":[{"element":"e1","description":"Sign in link"}]}"#,
                110,
                18,
            );
            let mock = server
                .mock_async(move |when, then| {
                    when.method(POST).path("/v1/chat/completions");
                    then.status(200)
                        .header("content-type", "text/event-stream")
                        .body(body.clone());
                })
                .await;

            let env = TestEnv::new();
            let base_url = format!("{}/v1", server.base_url());
            let run_id = "observe-resume-run";
            let source = StaticObservationSource {
                observation: fixture_observation(),
            };
            let start = rpc_call(1, "run.start", &provider_start_params(run_id, &base_url));
            let page_obs = rpc_call(
                2,
                "page.observe",
                &json!({ "page_id": "page-1", "instruction": "Find sign in" }),
            );

            let first_replies = run_session(
                &env,
                test_composition(run_id, source.clone()),
                Clock::system(),
                hello_for(Surface::SdkTypescript),
                vec![start.clone(), page_obs.clone()],
            )
            .await;

            assert!(
                first_replies[2].get("result").is_some(),
                "page.observe failed: {}",
                first_replies[2]
            );
            let first: ObserveResult =
                serde_json::from_value(first_replies[2]["result"].clone()).unwrap();
            assert_eq!(first.output.len(), 1);
            assert_eq!(first.output[0].description, "Sign in link");
            assert_eq!(first.output[0].code, "page.locator('a[title=\"it\\'s\"]')");
            assert_eq!(first.step.source, StepSource::Model);
            assert_eq!(first.step.model.as_deref(), Some("lab/qwen3"));
            assert_eq!(first.usage.counts.calls, 1);
            assert_eq!(first.usage.counts.tokens, 128);
            mock.assert_calls_async(1).await;

            // Resumed Run (Python form) replays from effect_journal with 0
            // extra HTTP calls; scoped `locator.observe` makes 1 fresh call.
            let loc_obs = rpc_call(
                3,
                "locator.observe",
                &json!({
                    "locator": { "page_id": "page-1", "selector": "nav.primary" },
                    "instruction": "Find sign in"
                }),
            );
            let resumed_replies = run_session(
                &env,
                test_composition(run_id, source.clone()),
                Clock::system(),
                hello_for(Surface::SdkPython),
                vec![start, page_obs, loc_obs],
            )
            .await;

            let replayed: ObserveResult =
                serde_json::from_value(resumed_replies[2]["result"].clone()).unwrap();
            assert_eq!(replayed.step.source, StepSource::Journal);
            assert_eq!(replayed.step.model, None);
            assert_eq!(replayed.usage.counts.calls, 0);
            assert_eq!(
                replayed.output[0].code,
                "page.locator(\"a[title=\\\"it's\\\"]\")"
            );

            let scoped: ObserveResult =
                serde_json::from_value(resumed_replies[3]["result"].clone()).unwrap();
            assert_eq!(scoped.step.source, StepSource::Model);
            assert_eq!(scoped.usage.counts.calls, 1);
            mock.assert_calls_async(2).await;
        });
    }

    /// `timeout: 0` fails with `setting_invalid`, missing model fails with
    /// `model_not_configured`, and the default `contribution()` returns a clear
    /// error naming issue `#824` once a model is configured.
    /// Covers: error:model_not_configured
    #[test]
    fn observe_validates_timeout_missing_model_and_default_seam_names_824() {
        goodfetch_test_support::runtime().block_on(async {
            let env = TestEnv::new();
            let run_id = "observe-errors-run";
            let page_runs = Arc::new(FixedPageRun {
                page_id: "page-1".to_owned(),
                run_id: RunId::parse(run_id).unwrap(),
            });
            let comp = Composition::default()
                .with(goodfetch_engine::contribution())
                .with(Contribution::new("test-page-runs").with_run_of_call(page_runs))
                .with(contribution());

            let replies = run_session(
                &env,
                comp,
                Clock::paused(env.start_time()),
                goodfetch_test_client::hello(Product::Collie),
                vec![
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "run.start",
                        "params": { "run_id": run_id }
                    }),
                    json!({
                        "jsonrpc": "2.0",
                        "id": 2,
                        "method": "page.observe",
                        "params": {
                            "page_id": "page-1",
                            "instruction": "Find links",
                            "timeout": 0
                        }
                    }),
                    json!({
                        "jsonrpc": "2.0",
                        "id": 3,
                        "method": "page.observe",
                        "params": {
                            "page_id": "page-1",
                            "instruction": "Find links"
                        }
                    }),
                    json!({
                        "jsonrpc": "2.0",
                        "id": 4,
                        "method": "page.observe",
                        "params": {
                            "page_id": "page-1",
                            "instruction": "Find links",
                            "model": "lab/qwen3"
                        }
                    }),
                ],
            )
            .await;

            assert_eq!(replies[2]["error"]["data"]["code"], "setting_invalid");
            assert_eq!(replies[3]["error"]["data"]["code"], "model_not_configured");
            let seam_message = replies[4]["error"]["message"].as_str().unwrap_or_default();
            assert!(
                seam_message.contains("#824"),
                "default ObservationSource must name #824: {seam_message}"
            );
        });
    }

    /// Unknown/closed pages return `closed` with `{ "page_id": ... }` (never
    /// `InvalidParams`), crashed pages propagate `page_crashed`, Page -> Session
    /// -> Run settings resolve `ai.model`/`ai.providers`/`timeout.ai`, enclosing
    /// deadlines bound `timeout: null`, and `observation.url` separates journal
    /// keys for identical snapshots across URLs.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "in-memory JSON-RPC scenario covering closed, crashed, Page->Session->Run settings, enclosing deadline, and URL journal key"
    )]
    fn observe_closed_crashed_scoped_settings_enclosing_and_url_journal_key() {
        use goodfetch_engine::deadline::{Deadline, Enclosing};
        use goodfetch_engine::settings::Values;
        use goodfetch_engine::{CallError, PageCallInfo, PageCallInfoAnswer};
        use goodfetch_protocol::connection::EnclosingCall;
        use goodfetch_protocol::page::PAGE_CRASHED;
        use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_AI};

        struct ScopedPageRuns {
            run_id: RunId,
            session_settings: Values,
            page_settings: Values,
            enclosing: Option<Enclosing>,
        }

        impl RunOfCall for ScopedPageRuns {
            fn page_run<'a>(
                &'a self,
                page_id: &'a str,
            ) -> Pin<Box<dyn Future<Output = Option<RunId>> + Send + 'a>> {
                let found = matches!(page_id, "page-scoped" | "page-crashed" | "page-enclosed")
                    .then(|| self.run_id.clone());
                Box::pin(std::future::ready(found))
            }

            fn session_run(&self, _session_id: &str) -> Option<RunId> {
                None
            }

            fn page_info<'a>(
                &'a self,
                page_id: &'a str,
                _context: &'a CallContext,
            ) -> PageCallInfoAnswer<'a> {
                match page_id {
                    "page-crashed" => Box::pin(std::future::ready(Some(Err(CallError::new(
                        &PAGE_CRASHED,
                        "page crashed",
                        &json!({ "browser_exit": null }),
                    ))))),
                    "page-scoped" => Box::pin(std::future::ready(Some(Ok(PageCallInfo {
                        run_id: self.run_id.clone(),
                        session_settings: self.session_settings.clone(),
                        page_settings: self.page_settings.clone(),
                        enclosing: None,
                        enclosing_observed: None,
                    })))),
                    "page-enclosed" => Box::pin(std::future::ready(Some(Ok(PageCallInfo {
                        run_id: self.run_id.clone(),
                        session_settings: self.session_settings.clone(),
                        page_settings: Values::default(),
                        enclosing: self.enclosing.clone(),
                        enclosing_observed: Some("handler enclosing".to_owned()),
                    })))),
                    _ => Box::pin(std::future::ready(None)),
                }
            }
        }

        // 1. Journal key includes `observation.url`.
        let pid = PageId("page-1".to_owned());
        let key_a = super::observe_journal_key(
            "page.observe",
            &pid,
            None,
            "Find login",
            "lab/qwen3",
            "https://a.test/",
            "- link [ref=e1]",
        );
        let key_b = super::observe_journal_key(
            "page.observe",
            &pid,
            None,
            "Find login",
            "lab/qwen3",
            "https://b.test/",
            "- link [ref=e1]",
        );
        assert_ne!(key_a, key_b, "observation.url must affect journal key");

        // 2. Closed, crashed, Page->Session->Run settings, and enclosing deadline.
        goodfetch_test_support::real_time_runtime().block_on(async {
            let server = MockServer::start_async().await;
            let body = sse_completion(
                r#"{"candidates":[{"element":"e1","description":"Page model won"}]}"#,
                40,
                10,
            );
            let mock = server
                .mock_async(move |when, then| {
                    when.method(POST)
                        .path("/v1/chat/completions")
                        .is_true(|req| {
                            serde_json::from_slice::<Value>(req.body().as_ref())
                                .is_ok_and(|b| b["model"] == "page-model")
                        });
                    then.status(200)
                        .header("content-type", "text/event-stream")
                        .body(body.clone());
                })
                .await;

            let base_url = format!("{}/v1", server.base_url());
            let mut sess_map = serde_json::Map::new();
            sess_map.insert("ai.model".to_owned(), json!("sess_prov/session-model"));
            sess_map.insert(
                "ai.providers".to_owned(),
                json!({
                    "sess_prov": {
                        "format": "openai",
                        "base_url": base_url
                    }
                }),
            );
            let session_settings =
                Values::read(SettingsLayer::Run, &sess_map, Product::Collie).unwrap();

            let mut page_map = serde_json::Map::new();
            page_map.insert("ai.model".to_owned(), json!("sess_prov/page-model"));
            let page_settings =
                Values::read(SettingsLayer::Run, &page_map, Product::Collie).unwrap();

            let clock = Clock::system();
            let already_ended = clock.now();
            let handler_deadline = Deadline::given(&TIMEOUT_AI, 10, SettingsLayer::Run);
            let enclosing = Enclosing::new(
                &handler_deadline,
                EnclosingCall {
                    operation: "crawl.handle".to_owned(),
                    call_id: goodfetch_protocol::jsonrpc::RequestId::Number(99),
                },
                move || already_ended,
            );

            let run_id = "observe-scoped-run";
            let page_runs = Arc::new(ScopedPageRuns {
                run_id: RunId::parse(run_id).unwrap(),
                session_settings,
                page_settings,
                enclosing: Some(enclosing),
            });
            let comp = Composition::default()
                .with(goodfetch_engine::contribution())
                .with(Contribution::new("test-scoped-pages").with_run_of_call(page_runs))
                .with(contribution_with(StaticObservationSource {
                    observation: fixture_observation(),
                }));

            let env = TestEnv::new();
            // Run itself sets NO ai.model and NO ai.providers: Session supplies
            // `ai.providers.sess_prov` and `ai.model`, Page overrides `ai.model`.
            let replies = run_session(
                &env,
                comp,
                clock,
                goodfetch_test_client::hello(Product::Collie),
                vec![
                    rpc_call(1, "run.start", &json!({ "run_id": run_id })),
                    rpc_call(
                        2,
                        "page.observe",
                        &json!({ "page_id": "missing-page", "instruction": "Find" }),
                    ),
                    rpc_call(
                        3,
                        "page.observe",
                        &json!({ "page_id": "page-crashed", "instruction": "Find" }),
                    ),
                    rpc_call(
                        4,
                        "page.observe",
                        &json!({ "page_id": "page-scoped", "instruction": "Find sign in" }),
                    ),
                    rpc_call(
                        5,
                        "page.observe",
                        &json!({
                            "page_id": "page-enclosed",
                            "instruction": "Find sign in",
                            "timeout": null
                        }),
                    ),
                ],
            )
            .await;

            // Missing page -> `closed` with `{ "page_id": "missing-page" }`.
            assert_eq!(replies[2]["error"]["data"]["code"], "closed");
            assert_eq!(replies[2]["error"]["data"]["page_id"], "missing-page");

            // Crashed page -> `page_crashed`.
            assert_eq!(replies[3]["error"]["data"]["code"], "page_crashed");

            // Page -> Session -> Run settings resolved `sess_prov/page-model` using
            // Session's `ai.providers.sess_prov`!
            assert!(
                replies[4].get("result").is_some(),
                "page.observe with Session/Page settings failed: {}",
                replies[4]
            );
            let scoped: ObserveResult =
                serde_json::from_value(replies[4]["result"].clone()).unwrap();
            assert_eq!(scoped.step.model.as_deref(), Some("sess_prov/page-model"));
            mock.assert_calls_async(1).await;

            // Enclosing deadline bounds `timeout: null` via `.enclosed(...)`.
            assert_eq!(replies[5]["error"]["data"]["code"], "deadline_exceeded");
            assert_eq!(
                replies[5]["error"]["data"]["ended_by"]["operation"],
                "crawl.handle"
            );
        });
    }
}
