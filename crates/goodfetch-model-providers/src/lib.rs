//! Built-in Model providers, provider registry, model driver and Usage
//! accounting (ADRs 0012, 0041, 0059, 0065, 0101, 0127 and 0129; spec #602).
//!
//! Its own crate for STYLE.md's reason 4: the Model provider is a Plugin kind
//! (ADR 0033), and its built-in implementations pull `async-openai`, `reqwest`
//! and Tower layers that nothing else in the engine needs, while keeping the
//! driver separate from `goodfetch-model-provider` so unit tests take
//! `goodfetch-scripted-model` as a dev-dependency (ADR 0125).

pub mod adapters;
pub mod classify;
pub mod driver;
pub mod journal;
pub mod registry;
pub mod usage;

pub use adapters::openai_compatible::{EndpointConfig, OpenAiCompatibleAdapter};
pub use classify::{BASE_RETRY_DELAY, MAX_RETRY_DELAY, ModelFailure, PartyText, retry_delay};
pub use driver::{DriverAnswer, DriverCall, ModelDriver};
pub use journal::{JournalLookup, JournaledAnswer, ModelJournal, ModelJournalEntry};
pub use registry::{
    ResolvedProvider, build_declared_provider, resolve_declared_provider, resolve_model_reference,
};
pub use usage::{DEFAULT_MAX_OUTPUT_TOKENS, estimate_worst_case_tokens};

#[cfg(test)]
pub(crate) mod test_run {
    #![expect(
        clippy::disallowed_methods,
        reason = "unit tests run on the test Clock and Entropy (ADR 0059)"
    )]

    use std::collections::BTreeMap;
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
        CallContext as EngineCallContext, CallError, Channel, Composition, Contribution,
        Dependencies, Engine, Handler, Identity,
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
        name: "test.model_provider_probe",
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

    async fn drive_probe_client(
        dialer: transport::InMemoryDialer,
        start_params: Value,
        run_id: String,
    ) {
        let (reader, mut writer) = dialer
            .connect()
            .await
            .expect("invariant: in-memory engine listens")
            .split();
        let mut lines = BufReader::new(reader).lines();
        for message in [
            goodfetch_test_client::hello(Product::Collie),
            json!({ "jsonrpc": "2.0", "id": 1, "method": "run.start", "params": start_params }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": PROBE.name, "params": { "run_id": run_id } }),
        ] {
            let mut line = serde_json::to_vec(&message).expect("invariant: JSON");
            line.push(b'\n');
            writer.write_all(&line).await.expect("invariant: in memory");
            let reply = loop {
                let line = lines
                    .next_line()
                    .await
                    .expect("invariant: in memory")
                    .expect("invariant: engine answers");
                let reply: Value =
                    serde_json::from_str(&line).expect("invariant: engine writes JSON");
                if reply["id"] == message["id"] {
                    break reply;
                }
            };
            assert!(reply.get("result").is_some(), "unexpected error: {reply}");
        }
        writer.shutdown().await.expect("invariant: in memory");
    }

    /// Runs `body` inside a live Collie Run backed by an in-memory [`Engine`],
    /// handing it the Run's [`RunParts`] (identity, charging, state, secrets,
    /// trace, entropy).
    pub(crate) async fn with_live_run<T, F, Fut>(
        environment: BTreeMap<String, String>,
        mut run_start_params: Value,
        body: F,
    ) -> T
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
                Contribution::new("test-model-provider-probe").with_handler(Handler::new(
                    &PROBE,
                    move |params: Value, context: EngineCallContext| {
                        let body_slot = Arc::clone(&body_for_handler);
                        let result_slot = Arc::clone(&result_for_handler);
                        async move {
                            let run_id =
                                RunId::parse(params["run_id"].as_str().unwrap_or("test-run"))
                                    .map_err(|error| {
                                        CallError::protocol(
                                            ProtocolFailure::InternalError,
                                            error.to_string(),
                                        )
                                    })?;
                            let run = context.runs().live(run_id).await.map_err(|error| {
                                CallError::protocol(
                                    ProtocolFailure::InternalError,
                                    error.to_string(),
                                )
                            })?;
                            let func = body_slot.lock().await.take().expect("probe runs once");
                            let value = func(run).await;
                            *result_slot.lock().await = Some(value);
                            Ok::<Value, CallError>(json!({ "ok": true }))
                        }
                    },
                )),
            );

        let identity = Identity {
            product: Product::Collie,
            product_version: goodfetch_test_client::product_version(),
            channel: Channel::CratesIo,
        };
        let engine =
            Engine::new(identity, &composition).expect("invariant: test composition composes");
        let env = TestEnv::new();
        let deps = Dependencies {
            environment: environment
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned()),
            clock: Clock::paused(env.start_time()),
            entropy: Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        };
        let run_id = run_start_params
            .get("run_id")
            .and_then(Value::as_str)
            .unwrap_or("model-provider-test-run")
            .to_owned();
        if let Some(obj) = run_start_params.as_object_mut() {
            obj.entry("run_id").or_insert_with(|| json!(run_id));
        }

        let (network, dialer) = transport::in_memory();
        let (served, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            drive_probe_client(dialer, run_start_params, run_id)
        );
        served.expect("invariant: in-memory engine finished cleanly");
        drop(engine);
        drop(composition);
        result_slot
            .lock()
            .await
            .take()
            .expect("probe stored its result")
    }
}
