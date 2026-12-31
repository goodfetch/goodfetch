use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::audit::Listener;
use goodfetch_protocol::catalog::{
    HandlerRequest, Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::connection::{Form, ProductVersion, Surface};
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, oneshot};

use super::{Access, Dispatch, ForwardedCall, Line, Session, local_dispatcher, open_context};
use crate::client::{Client, ClientRequestError};
use crate::clock::Clock;
use crate::composition::{CallContext, Composition, Contribution, DaemonDispatch, Handler};
use crate::engine::{Dependencies, Engine};
use crate::entropy::Entropy;
use crate::home::{Home, RunStateLocation};
use crate::log::ConnectionLog;
use crate::mask::Masks;
use crate::metrics::Metrics;
use crate::politeness::PolitenessOptions;
use crate::product::{Channel, Identity};
use crate::run_state::RunStateOptions;
use crate::secrets::Keychain;
use crate::sync::Mutex;
use crate::tasks::{BlockingPolicy, TaskOwner};
use crate::transport::{self, Network};

const GRAB_CLIENT: Operation = Operation {
    name: "test.grab_client",
    description: "Hands out the Connection's Client handle.",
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
    arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
};

static LATE_REQUEST: HandlerRequest = HandlerRequest {
    name: "test.late",
    description: "test handler request",
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    stability: Stability::Stable,
    deprecated: None,
    arrived_in: goodfetch_protocol::catalog::ProtocolVersion { major: 0, minor: 1 },
};

/// Issue 2594: a send permit reserved on `Client`'s outgoing requests
/// channel before `serve_carried` drops `Session` still resolves its reply
/// oneshot when sent while a `Client` handle remains alive.
#[test]
fn serve_carried_drains_a_client_request_permit_reserved_before_end() {
    let env = TestEnv::new();
    let resolved = goodfetch_test_support::runtime().block_on(async {
        let identity = Identity {
            product: Product::Collie,
            product_version: ProductVersion::parse("0.1.0").unwrap(),
            channel: Channel::CratesIo,
        };
        let SessionParts {
            client,
            engine_owner,
            lines,
            writer,
            ..
        } = start_session_parts(&env, &identity).await;

        let pending = client.send::<Value>(&LATE_REQUEST, &json!({})).await;
        drop(lines);
        drop(writer);
        let outcome = match pending {
            Ok(mut pending) => tokio::time::timeout(Duration::from_secs(1), pending.answer()).await,
            Err(_) => Ok(Err(ClientRequestError::Gone)),
        };
        drop(client);
        engine_owner.wait().await;
        outcome
    });

    assert!(
        matches!(resolved, Ok(Err(_))),
        "in-flight client request after Session ended must resolve with Gone, got {resolved:?}"
    );
}

struct SessionParts {
    client: Client,
    runs: crate::runs::Runs,
    events: crate::events::Events,
    engine_ctx: crate::engine_context::EngineContext,
    engine_owner: TaskOwner,
    lines: tokio::io::Lines<BufReader<transport::ConnectionReader>>,
    writer: transport::ConnectionWriter,
}

/// Starts a minimal attached engine and extracts `(Client, Runs, Events, EngineContext)`
/// through a round-trip handler call for testing `Session` directly.
async fn start_session_parts(env: &TestEnv, identity: &Identity) -> SessionParts {
    start_session_with(env, identity, Composition::default()).await
}

async fn start_session_with(
    env: &TestEnv,
    identity: &Identity,
    test_contributions: Composition,
) -> SessionParts {
    start_session_with_governor(env, identity, test_contributions, None).await
}

#[expect(
    clippy::disallowed_methods,
    reason = "test runs on the paused Clock and seeded Entropy (ADR 0059)"
)]
async fn start_session_with_governor(
    env: &TestEnv,
    identity: &Identity,
    test_contributions: Composition,
    governor_system: Option<crate::governor::System>,
) -> SessionParts {
    let slot = Arc::new(Mutex::new(None));
    let (tx, rx) = oneshot::channel();
    *slot.lock() = Some(tx);
    let slot_handler = Arc::clone(&slot);
    let composition = test_contributions.with(crate::contribution()).with(
        Contribution::new("test").with_handler(Handler::new(
            &GRAB_CLIENT,
            move |_: Value, context: CallContext| {
                let slot = Arc::clone(&slot_handler);
                async move {
                    if let Some(tx) = slot.lock().take() {
                        let _ = tx.send((
                            context.client().clone(),
                            context.runs().clone(),
                            context.events().clone(),
                            context.engine().clone(),
                        ));
                    }
                    Ok(json!({}))
                }
            },
        )),
    );
    let mut engine = Engine::new(identity.clone(), &composition).unwrap();
    if let Some(system) = governor_system {
        engine = engine.with_governor(system);
    }
    let deps = Dependencies {
        home: Home::new(env.home().to_owned()),
        clock: Clock::paused(env.start_time()),
        entropy: Entropy::seeded(env.seed()),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: PolitenessOptions::default(),
        environment: BTreeMap::new(),
        keychain: Keychain::absent(),
    };
    let (network, dialer) = transport::in_memory();
    let engine_owner = TaskOwner::root(BlockingPolicy::Inline);
    engine_owner.spawn(async move {
        let _ = engine.run_attached(Network::InMemory(network), deps).await;
    });

    let conn = dialer.connect().await.unwrap();
    let (reader, mut writer) = conn.split();
    let mut lines = BufReader::new(reader).lines();
    for request in [
        json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "hello",
            "params": {
                "protocol_version": "0.1",
                "surface": "cli",
                "needs": "collie",
                "product_version": "0.1.0",
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "test.grab_client",
            "params": {}
        }),
    ] {
        writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let _ = lines.next_line().await.unwrap();
    }
    let (client, runs, events, engine_ctx) = rx.await.unwrap();
    SessionParts {
        client,
        runs,
        events,
        engine_ctx,
        engine_owner,
        lines,
        writer,
    }
}

/// Dropping `Session` must release `opened_client` (Daemon client count
/// and presence) before dropping `outgoing`, so the peer never sees writer
/// EOF while the Daemon still counts the Connection as open.
#[test]
fn session_drops_opened_client_before_outgoing_closes() {
    struct DropOrderProbe {
        outgoing_rx: Arc<Mutex<mpsc::Receiver<Line>>>,
        outgoing_closed_on_drop: Arc<Mutex<bool>>,
    }

    impl Drop for DropOrderProbe {
        fn drop(&mut self) {
            *self.outgoing_closed_on_drop.lock() = self.outgoing_rx.lock().is_closed();
        }
    }

    let env = TestEnv::new();
    let (outgoing_closed_on_drop, outgoing_closed_after_session_drop) =
        goodfetch_test_support::runtime().block_on(async {
            let identity = Identity {
                product: Product::Collie,
                product_version: ProductVersion::parse("0.1.0").unwrap(),
                channel: Channel::CratesIo,
            };
            let SessionParts {
                client: _,
                runs,
                events,
                engine_ctx,
                engine_owner,
                lines,
                writer,
            } = start_session_parts(&env, &identity).await;

            let dispatch = Arc::new(Dispatch {
                identity: Arc::new(identity),
                handlers: Composition::default().handlers().unwrap(),
                drivers: Arc::new(BTreeMap::new()),
                log_events: None,
                masks: Masks::new(),
                metrics: Metrics::default(),
                runs_of_calls: Arc::from([]),
                watched_sessions: Arc::from([]),
                attempt_stagings: Arc::from([]),
                http_records_operation: None,
            });
            let (client, requests) = Client::new();
            let access = Access::Attached(None);
            let (connection, state) = open_context(
                &dispatch,
                client,
                runs,
                events,
                engine_ctx,
                None,
                &access,
                ConnectionLog::none(),
            );
            let (outgoing, outgoing_rx) = mpsc::channel(1);
            let outgoing_rx = Arc::new(Mutex::new(outgoing_rx));
            let outgoing_closed_on_drop = Arc::new(Mutex::new(false));
            let (completed, completions) = mpsc::channel(1);
            let session_owner = TaskOwner::root(BlockingPolicy::Inline);
            let session = Session {
                dispatch,
                owner: &session_owner,
                outgoing,
                completed,
                completions,
                own_task_panicked: false,
                in_flight: BTreeMap::new(),
                state,
                connection,
                requests,
                pending: BTreeMap::new(),
                opened_client: Some(Box::new(DropOrderProbe {
                    outgoing_rx: Arc::clone(&outgoing_rx),
                    outgoing_closed_on_drop: Arc::clone(&outgoing_closed_on_drop),
                })),
                access,
                listener: Listener::Stdio,
                opening: None,
                closing: None,
                fallback_trace: None,
                single_request: false,
                setup_only: false,
                named_token: None,
            };

            drop(session);
            let closed_on_drop = *outgoing_closed_on_drop.lock();
            let closed_after = outgoing_rx.lock().is_closed();

            drop(lines);
            drop(writer);
            engine_owner.wait().await;
            (closed_on_drop, closed_after)
        });

    assert!(
        !outgoing_closed_on_drop,
        "opened_client must drop before outgoing closes (EOF)"
    );
    assert!(
        outgoing_closed_after_session_drop,
        "outgoing must be closed once Session finishes dropping"
    );
}

static FORWARDED_CRAWL_START: Operation = Operation {
    name: "crawl.start",
    description: "test stub for crawl.start",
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
    arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
};

static FORWARDED_DATASET_QUERY: Operation = Operation {
    name: "dataset.query",
    description: "test stub for dataset.query",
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
    arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
};

/// A Daemon-group forwarded call arriving at `RpcLocalDispatcher::dispatch`
/// on a Foxhound Group member that owns a live Collie-named Recipe Run must
/// enforce `check_collie_recipe_operation` for both `"run_id"` and `"runs"`
/// params, refusing Foxhound-only operations with recipe-worded
fn forwarded_test_dispatch(identity: Identity) -> Arc<Dispatch> {
    let composition = Composition::default().with(crate::contribution()).with(
        Contribution::new("test-foxhound-fwd")
            .with_handler(Handler::new(
                &FORWARDED_CRAWL_START,
                |_: Value, _: CallContext| async move { Ok(json!({ "ok": true })) },
            ))
            .with_handler(Handler::new(
                &FORWARDED_DATASET_QUERY,
                |_: Value, _: CallContext| async move { Ok(json!({ "rows": [] })) },
            )),
    );
    test_dispatch(identity, &composition)
}

fn test_dispatch(identity: Identity, composition: &Composition) -> Arc<Dispatch> {
    Arc::new(Dispatch {
        identity: Arc::new(identity),
        handlers: composition.handlers().unwrap(),
        drivers: Arc::new(BTreeMap::new()),
        log_events: None,
        masks: Masks::new(),
        metrics: Metrics::default(),
        runs_of_calls: Arc::from([]),
        watched_sessions: Arc::from([]),
        attempt_stagings: Arc::from([]),
        http_records_operation: composition.http_records_operation(),
    })
}

fn forwarded_call(id: i64, method: &str, params_raw: &str) -> ForwardedCall {
    ForwardedCall {
        id: RequestId::Number(id),
        method: method.to_owned(),
        params_raw: Some(params_raw.to_owned()),
        surface: Surface::Cli,
        form: Form::Cli,
        behind_gateway: false,
        answers_as_a_person: true,
        acting_for_model: false,
    }
}

/// `not_in_product` while still allowing non-recipe Runs (ADR 0096).
#[test]
fn forwarded_call_refuses_foxhound_operation_on_collie_recipe_run() {
    let env = TestEnv::new();
    let (crawl_reply, query_reply, normal_reply) =
        goodfetch_test_support::runtime().block_on(async {
            let identity = Identity {
                product: Product::Foxhound,
                product_version: ProductVersion::parse("0.1.0").unwrap(),
                channel: Channel::CratesIo,
            };
            let SessionParts {
                client: _,
                runs,
                events,
                engine_ctx,
                engine_owner,
                mut lines,
                mut writer,
            } = start_session_parts(&env, &identity).await;

            for request in [
                json!({
                    "jsonrpc": "2.0", "id": 10, "method": "run.start",
                    "params": {
                        "run_id": "r-collie-fwd",
                        "recipe": {
                            "version": "0.1", "name": "prices", "product": "collie",
                            "entry": { "program": "index.js" },
                            "runtime": { "language": "node", "version": "24" },
                        }
                    }
                }),
                json!({ "jsonrpc": "2.0", "id": 11, "method": "run.start", "params": { "run_id": "r-normal-fwd" } }),
            ] {
                writer.write_all(format!("{request}\n").as_bytes()).await.unwrap();
                writer.flush().await.unwrap();
                let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert!(reply.get("result").is_some(), "expected ok start: {reply}");
            }

            let dispatcher = local_dispatcher(
                forwarded_test_dispatch(identity),
                runs,
                events,
                engine_ctx,
                super::DaemonDispatchSlot::default(),
            );
            let crawl_bytes = dispatcher.dispatch(forwarded_call(100, "crawl.start", r#"{"run_id":"r-collie-fwd"}"#)).await;
            let query_bytes = dispatcher.dispatch(forwarded_call(101, "dataset.query", r#"{"sql":"SELECT 1","runs":["r-collie-fwd"]}"#)).await;
            let normal_bytes = dispatcher.dispatch(forwarded_call(102, "crawl.start", r#"{"run_id":"r-normal-fwd"}"#)).await;

            for (id, run_id) in [(12, "r-collie-fwd"), (13, "r-normal-fwd")] {
                let finish = json!({ "jsonrpc": "2.0", "id": id, "method": "run.finish", "params": { "run_id": run_id } });
                writer.write_all(format!("{finish}\n").as_bytes()).await.unwrap();
                writer.flush().await.unwrap();
                let _ = lines.next_line().await.unwrap();
            }

            drop(dispatcher);
            drop(lines);
            drop(writer);
            engine_owner.wait().await;
            (
                serde_json::from_slice::<Value>(&crawl_bytes).unwrap(),
                serde_json::from_slice::<Value>(&query_bytes).unwrap(),
                serde_json::from_slice::<Value>(&normal_bytes).unwrap(),
            )
        });

    for (label, reply, expected_op) in [
        ("crawl.start", &crawl_reply, "crawl.start"),
        ("dataset.query", &query_reply, "dataset.query"),
    ] {
        let data = &reply["error"]["data"];
        assert_eq!(data["code"], json!("not_in_product"), "{label}: {reply}");
        assert_eq!(data["product"], json!("collie"), "{label}: {reply}");
        assert_eq!(data["needs"], json!("foxhound"), "{label}: {reply}");
        assert_eq!(data["recipe"], json!("prices"), "{label}: {reply}");
        assert_eq!(data["requested"], json!(expected_op), "{label}: {reply}");
    }
    assert_eq!(
        normal_reply["result"],
        json!({ "ok": true }),
        "non-recipe run must not be refused: {normal_reply}"
    );
}

struct StubDaemonSide {
    token: String,
    accounts: bool,
    closing: super::Closing,
    reject_open: bool,
}

impl super::DaemonSide for StubDaemonSide {
    fn token(&self) -> &str {
        &self.token
    }

    fn authenticates(
        &self,
        _token: &str,
        _exposed: bool,
    ) -> crate::composition::Answering<'_, super::TokenAcceptance> {
        Box::pin(async { super::TokenAcceptance::Program })
    }

    fn requires_setup(&self) -> bool {
        false
    }

    fn complete_setup(
        &self,
        _code: String,
        _surface: Surface,
    ) -> crate::composition::Answering<
        '_,
        Result<goodfetch_protocol::daemon::DaemonSetupResult, super::CallError>,
    > {
        Box::pin(async {
            Err(super::CallError::protocol(
                super::ProtocolFailure::InvalidParams,
                "stub",
            ))
        })
    }

    fn closing(&self) -> &super::Closing {
        &self.closing
    }

    fn opened(
        &self,
        _surface: Surface,
        _holding: crate::composition::Holding,
    ) -> Box<dyn Send + Sync> {
        if self.reject_open {
            self.closing.close(super::CallError::new(
                &goodfetch_protocol::connection::CALL_CANCELLED,
                "the Daemon stopped before `hello` could complete",
                &goodfetch_protocol::connection::CallCancelledDetails {
                    by: goodfetch_protocol::connection::CancelledBy::Client,
                    closed: Some(goodfetch_protocol::connection::ClosedValue::Connection),
                    person: None,
                },
            ));
        }
        Box::new(())
    }

    fn refusing(&self) -> crate::composition::Answering<'_, bool> {
        Box::pin(async { false })
    }

    fn status(&self) -> crate::composition::Answering<'_, goodfetch_protocol::daemon::DaemonState> {
        Box::pin(async { unreachable!("stub daemon status unused") })
    }

    fn health(
        &self,
    ) -> crate::composition::Answering<'_, goodfetch_protocol::daemon::DaemonHealth> {
        Box::pin(async { unreachable!("stub daemon health unused") })
    }

    fn stop(
        &self,
        _closing: super::CallError,
    ) -> crate::composition::Answering<'_, goodfetch_protocol::daemon::DaemonStopping> {
        Box::pin(async { unreachable!("stub daemon stop unused") })
    }

    fn live_view(&self) -> crate::live_view::LiveView {
        unreachable!("stub daemon live_view unused")
    }

    fn serves_accounts(&self) -> bool {
        self.accounts
    }
}

static INSPECT_CONTEXT: Operation = Operation {
    name: "test.inspect_context",
    description: "test stub inspecting forwarded CallContext",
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
    arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
};

fn stub_daemon_dispatch(accounts: bool, exposed: bool) -> Arc<DaemonDispatch> {
    Arc::new(DaemonDispatch {
        side: Arc::new(StubDaemonSide {
            token: String::from("stub-token"),
            accounts,
            closing: super::Closing::default(),
            reject_open: false,
        }),
        exposed,
    })
}

#[derive(Clone, Copy)]
enum RequestPath {
    Attached,
    GroupLocal,
    Forwarded,
    Records,
}

impl SessionParts {
    async fn request(&mut self, method: &str, params: &Value) -> Value {
        let request = json!({"jsonrpc": "2.0", "id": 42, "method": method, "params": params});
        self.writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
        let line = self.lines.next_line().await.unwrap().unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], 42);
        assert!(reply.get("result").is_some(), "{reply}");
        reply["result"].clone()
    }
}

fn inspected(params: &Value, context: &CallContext) -> Value {
    json!({
        "id": context.id(), "surface": context.surface(), "run": params["run_id"],
        "raw": crate::trace::in_raw_call(), "has_meta": params.get("_meta").is_some(),
    })
}

async fn inspect_records(identity: Identity, session: &SessionParts) -> Value {
    const RECORDS: Operation = Operation {
        name: "run.records",
        kind: OperationKind::Sequence,
        cancellable: true,
        ..GRAB_CLIENT
    };
    let handler = Handler::new(&RECORDS, |params: Value, context: CallContext| async move {
        let stream = context.stream();
        let _ = stream.spend(1).await;
        let record = inspected(&params, &context);
        let _ = stream.notify_record("$/record", 1, &record).await;
        Ok(Value::Null)
    });
    let composition = Composition::default().with(
        Contribution::new("records")
            .with_http_records_operation(&RECORDS)
            .with_handler(handler.streaming()),
    );
    let context = super::super::http::HttpContext {
        dispatch: test_dispatch(identity, &composition),
        runs: session.runs.clone(),
        events: session.events.clone(),
        daemon: Arc::clone(&stub_daemon_dispatch(false, false).side),
        exposed: false,
        engine: session.engine_ctx.clone(),
    };
    let request = super::super::http::HttpRecordsRequest {
        hello: None,
        run_id: super::RunId::parse("dispatch").unwrap(),
        dataset: "prices".into(),
        from: 1,
        to: Some(1),
        fallback_trace: None,
    };
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let answer = super::super::http::serve_http_records(context, request, &owner).await;
    owner.stop().await;
    assert_eq!(answer.status, super::super::http::HttpStatus::Ok);
    let body: Value = serde_json::from_slice(&answer.body.unwrap()).unwrap();
    body["records"][0].clone()
}

#[rstest::rstest]
#[case::attached(RequestPath::Attached, 42, "cli", true)]
#[case::group_local(RequestPath::GroupLocal, 42, "cli", false)]
#[case::forwarded(RequestPath::Forwarded, 42, "cli", false)]
#[case::records(RequestPath::Records, 1, "http_listener", false)]
fn handlers_receive_the_call_context_of_their_request(
    #[case] path: RequestPath,
    #[case] id: i64,
    #[case] surface: &str,
    #[case] raw: bool,
) {
    let env = TestEnv::new();
    let actual = goodfetch_test_support::runtime().block_on(async {
        let identity = Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("0.1.0").unwrap(),
            channel: Channel::CratesIo,
        };
        let handler = Handler::new(
            &INSPECT_CONTEXT,
            |params: Value, context: CallContext| async move { Ok(inspected(&params, &context)) },
        );
        let composition = Composition::default()
            .with(crate::group::contribution())
            .with(Contribution::new("inspect").with_handler(handler));
        let mut session = start_session_with(&env, &identity, composition).await;
        if matches!(path, RequestPath::GroupLocal) {
            session
                .request(
                    "group.init",
                    &json!({"name":"lead","peer_address":"127.0.0.1:0"}),
                )
                .await;
        }
        let params = json!({"run_id":"dispatch", "_meta":{"raw":true}});
        let observed = match path {
            RequestPath::Attached | RequestPath::GroupLocal => {
                session.request(INSPECT_CONTEXT.name, &params).await
            }
            RequestPath::Forwarded => {
                let dispatcher = session.engine_ctx.local_dispatcher().unwrap();
                let call = forwarded_call(42, INSPECT_CONTEXT.name, &params.to_string());
                let reply: Value =
                    serde_json::from_slice(&dispatcher.dispatch(call).await).unwrap();
                assert_eq!(reply["id"], 42);
                reply["result"].clone()
            }
            RequestPath::Records => inspect_records(identity, &session).await,
        };
        let SessionParts {
            client,
            runs,
            events,
            engine_ctx,
            engine_owner,
            lines,
            writer,
        } = session;
        drop((client, runs, events, engine_ctx, lines, writer));
        engine_owner.wait().await;
        observed
    });
    assert_eq!(
        actual,
        json!({
            "id": id, "surface": surface, "run": "dispatch", "raw": raw, "has_meta": false,
        })
    );
}

/// Forwarded group calls dispatched through [`RpcLocalDispatcher`] must
/// inherit the owning Daemon's `DaemonSide` (`serves_accounts`) and
/// `exposed` state rather than dropping them to `None` / `false` (#2365).
#[test]
fn forwarded_call_propagates_daemon_accounts_and_exposed_state() {
    let env = TestEnv::new();
    let (attached, pre_serve, accounts_on, accounts_off) = goodfetch_test_support::runtime()
        .block_on(async {
            let identity = Identity {
                product: Product::Collie,
                product_version: ProductVersion::parse("0.1.0").unwrap(),
                channel: Channel::CratesIo,
            };
            let SessionParts {
                client: _,
                runs,
                events,
                engine_ctx,
                engine_owner,
                lines,
                writer,
            } = start_session_parts(&env, &identity).await;

            let composition = Composition::default().with(crate::contribution()).with(
                Contribution::new("test-fwd-daemon-ctx").with_handler(Handler::new(
                    &INSPECT_CONTEXT,
                    |_: Value, context: CallContext| async move {
                        Ok(json!({
                            "is_daemon": context.is_daemon(),
                            "serves_accounts": context.serves_accounts(),
                            "exposed": context.exposed(),
                        }))
                    },
                )),
            );
            let dispatch = Arc::new(Dispatch {
                identity: Arc::new(identity),
                handlers: composition.handlers().unwrap(),
                drivers: Arc::new(BTreeMap::new()),
                log_events: None,
                masks: Masks::new(),
                metrics: Metrics::default(),
                runs_of_calls: Arc::from([]),
                watched_sessions: Arc::from([]),
                attempt_stagings: Arc::from([]),
                http_records_operation: None,
            });
            let daemon_dispatch = super::DaemonDispatchSlot::default();
            let dispatcher = local_dispatcher(
                dispatch,
                runs,
                events,
                engine_ctx.clone(),
                daemon_dispatch.clone(),
            );

            let inspect = |id| {
                let dispatcher = Arc::clone(&dispatcher);
                async move {
                    let bytes = dispatcher
                        .dispatch(forwarded_call(id, "test.inspect_context", "{}"))
                        .await;
                    serde_json::from_slice::<Value>(&bytes).unwrap()["result"].clone()
                }
            };

            let attached = inspect(1).await;

            // Before daemon::serve installs DaemonSide, pre-wired daemon flags still protect calls.
            engine_ctx.set_daemon_flags(true, true);
            let pre_serve = inspect(2).await;

            // Once daemon::serve installs DaemonSide + exposed, forwarded calls inherit both.
            engine_ctx.set_daemon_flags(false, false);
            daemon_dispatch.set(Some(stub_daemon_dispatch(true, true)));
            let accounts_on = inspect(3).await;

            daemon_dispatch.set(Some(stub_daemon_dispatch(false, false)));
            let accounts_off = inspect(4).await;

            daemon_dispatch.clear();
            engine_ctx.clear_runtime_handles();
            drop(dispatcher);
            drop(lines);
            drop(writer);
            engine_owner.wait().await;
            (attached, pre_serve, accounts_on, accounts_off)
        });

    assert_eq!(
        attached,
        json!({ "is_daemon": false, "serves_accounts": false, "exposed": false })
    );
    assert_eq!(
        pre_serve,
        json!({ "is_daemon": false, "serves_accounts": true, "exposed": true })
    );
    assert_eq!(
        accounts_on,
        json!({ "is_daemon": true, "serves_accounts": true, "exposed": true })
    );
    assert_eq!(
        accounts_off,
        json!({ "is_daemon": true, "serves_accounts": false, "exposed": false })
    );
}

/// A locally-coordinated Run ID (such as a Partitioned crawl ID held in
/// `CrawlRegistry` rather than `run_index`) must short-circuit
/// `Session::call_group_routed` locally on `run.resume` and `run.report`
/// even when a non-Lead Group member has strictly higher headroom, never
/// placing it remotely, never poisoning `route_cache`, and never answering
/// `run_moved` (ADRs 0054, 0055 and 0087).
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test writes temporary operator policy and synthetic /proc files before engine startup"
)]
fn locally_coordinated_run_resume_and_report_stay_local_when_worker_has_higher_headroom() {
    #[derive(Debug)]
    struct AmpleDisk;

    impl crate::governor::FilesystemSource for AmpleDisk {
        fn identify(&self, _folder: &std::path::Path) -> Option<u64> {
            Some(1)
        }

        fn read(&self, _folder: &std::path::Path) -> Option<crate::governor::FilesystemReading> {
            Some(crate::governor::FilesystemReading {
                size: 1 << 40,
                free: 1 << 39,
                inodes: None,
            })
        }
    }

    let env_lead = TestEnv::new();
    let env_worker = TestEnv::new();
    let proc = tempfile::TempDir::new().unwrap();
    let cgroup = proc.path().join("cgroup");
    for (rel, body) in [
        (
            "proc/meminfo",
            "MemTotal: 8388608 kB\nMemAvailable: 6291456 kB\n".to_owned(),
        ),
        ("proc/self/smaps_rollup", "Pss: 32768 kB\n".to_owned()),
        (
            "proc/self/stat",
            "1 (engine) S 1 1 1 0 -1 0 0 0 0 0 0 0\n".to_owned(),
        ),
        ("proc/self/cgroup", "0::/pod.scope\n".to_owned()),
        (
            "proc/self/mountinfo",
            format!(
                "48 22 0:30 / {} rw - cgroup2 cgroup2 rw\n",
                cgroup.display()
            ),
        ),
        (
            "cgroup/pod.scope/memory.max",
            format!("{}\n", 256_u64 << 20),
        ),
    ] {
        let path = proc.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("0.1.0").unwrap(),
        channel: Channel::CratesIo,
    };
    for env in [&env_lead, &env_worker] {
        let files = crate::settings::SettingsFiles::of(
            &Home::new(env.home().to_owned()),
            &identity.product_version,
        );
        std::fs::create_dir_all(files.operator_policy().parent().unwrap()).unwrap();
        std::fs::write(
            files.operator_policy(),
            "version = \"0.1\"\n\n[settings.politeness]\nsharing = \"per_daemon\"\n",
        )
        .unwrap();
    }
    goodfetch_test_support::runtime().block_on(async {
        let make_guard = |member: &'static str| -> crate::composition::Guard {
            Arc::new(move |op, _params, typed, context| {
                let run_id = match op.name {
                    "run.resume" => typed
                        .get::<goodfetch_protocol::checkpoint::RunResumeParams>()
                        .map(|p| p.run_id.as_str().to_owned()),
                    "run.report" => typed
                        .get::<goodfetch_protocol::run::RunParams>()
                        .map(|p| p.run_id.as_str().to_owned()),
                    _ => None,
                }?;
                let method = op.name;
                let context = context.clone();
                Some(Box::pin(async move {
                    let payload = json!({
                        "run_id": run_id,
                        "method": method,
                        "served_by": member,
                    });
                    crate::composition::Answered::encode(&context, &payload)
                }))
            })
        };

        let lead_composition = Composition::default()
            .with(crate::group::contribution())
            .with(
                Contribution::new("coordinated-lead")
                    .with_local_run_coordinator(Arc::new(|run_id| {
                        run_id.as_str() == "pc-coordinated"
                    }))
                    .with_operation_guard(
                        &["run.resume", "run.report"],
                        make_guard("a-lead"),
                        || None::<std::future::Ready<Result<(), crate::call_error::CallError>>>,
                    ),
            );
        let worker_composition = Composition::default()
            .with(crate::group::contribution())
            .with(
                Contribution::new("coordinated-worker")
                    .with_local_run_coordinator(Arc::new(|run_id| {
                        run_id.as_str() == "pc-coordinated"
                    }))
                    .with_operation_guard(
                        &["run.resume", "run.report"],
                        make_guard("z-worker"),
                        || None::<std::future::Ready<Result<(), crate::call_error::CallError>>>,
                    ),
            );

        let mut lead = start_session_with(&env_lead, &identity, lead_composition).await;
        let worker_system = crate::governor::System::linux_files(proc.path().join("proc"))
            .with_filesystems(Arc::new(AmpleDisk));
        let mut worker = start_session_with_governor(
            &env_worker,
            &identity,
            worker_composition,
            Some(worker_system),
        )
        .await;

        // Ensure the worker's governor has sampled positive synthetic headroom
        // before joining so its initial push_headroom report gives it
        // strictly higher headroom than the unsampled Lead (headroom 0).
        let mut worker_info = worker.engine_ctx.governor().system_info();
        let _ = worker_info.wait_for(Option::is_some).await;

        let formed = lead
            .request(
                "group.init",
                &json!({"name": "a-lead", "peer_address": "127.0.0.1:0"}),
            )
            .await;
        let lead_addr = formed["peer_address"].as_str().unwrap().to_owned();
        let authority_key = formed["authority_key"].as_str().unwrap().to_owned();
        let minted = lead.request("group.token", &json!({})).await;
        let token = minted["token"].as_str().unwrap().to_owned();
        let _joined = worker
            .request(
                "group.join",
                &json!({
                    "name": "z-worker",
                    "lead": lead_addr,
                    "authority_key": authority_key,
                    "peer_address": "127.0.0.1:0",
                    "token": token,
                }),
            )
            .await;

        // Wait until Lead's directory ranks `z-worker` strictly ahead of
        // `a-lead` (since `"a-lead" < "z-worker"`, this only holds once
        // `z-worker`'s strictly higher headroom report has landed).
        let lead_peer = lead.engine_ctx.group_peer().unwrap();
        let mut directory_changes = lead_peer.directory_changes().unwrap();
        let worker_leads = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let _ = *directory_changes.borrow_and_update();
                let eligible = lead_peer
                    .eligible_members(goodfetch_protocol::group::PlacementRequest::default())
                    .await
                    .unwrap();
                if eligible.first().map(|m| m.member.as_str()) == Some("z-worker") {
                    return true;
                }
                if directory_changes.changed().await.is_err() {
                    return false;
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            worker_leads,
            "z-worker must rank ahead of a-lead by strictly higher headroom"
        );

        // Non-coordinated Run ID still places on the higher-headroom worker.
        let single_resumed = lead
            .request("run.resume", &json!({"run_id": "single-run"}))
            .await;
        assert_eq!(single_resumed["served_by"], "z-worker", "{single_resumed}");

        // Locally-coordinated Run ID must stay local on Lead for both
        // `run.resume` and `run.report`, never poisoning route_cache or
        // returning `run_moved`.
        let resumed = lead
            .request("run.resume", &json!({"run_id": "pc-coordinated"}))
            .await;
        assert_eq!(resumed["served_by"], "a-lead", "{resumed}");
        let reported = lead
            .request("run.report", &json!({"run_id": "pc-coordinated"}))
            .await;
        assert_eq!(reported["served_by"], "a-lead", "{reported}");

        let drop_session = |session: SessionParts| async move {
            let SessionParts {
                client,
                runs,
                events,
                engine_ctx,
                engine_owner,
                lines,
                writer,
            } = session;
            drop((client, runs, events, engine_ctx, lines, writer));
            engine_owner.wait().await;
        };
        drop(lead_peer);
        drop_session(worker).await;
        drop_session(lead).await;
    });
}

fn stopping_http_context(
    dispatch: Arc<Dispatch>,
    session: &SessionParts,
) -> super::super::http::HttpContext {
    super::super::http::HttpContext {
        dispatch,
        runs: session.runs.clone(),
        events: session.events.clone(),
        daemon: Arc::new(StubDaemonSide {
            token: String::from("stub-token"),
            accounts: false,
            closing: super::Closing::default(),
            reject_open: true,
        }),
        exposed: false,
        engine: session.engine_ctx.clone(),
    }
}

fn stopping_http_composition(
    rpc_op: &'static Operation,
    records_op: &'static Operation,
    rpc_executed: &Arc<crate::sync::AtomicBool>,
    records_executed: &Arc<crate::sync::AtomicBool>,
) -> Composition {
    let rpc_flag = Arc::clone(rpc_executed);
    let records_flag = Arc::clone(records_executed);
    Composition::default().with(
        Contribution::new("http-stopping")
            .with_http_records_operation(records_op)
            .with_handler(Handler::new(rpc_op, move |_: Value, _: CallContext| {
                let rpc_flag = Arc::clone(&rpc_flag);
                async move {
                    rpc_flag.store(true, crate::sync::Ordering::SeqCst);
                    Ok(json!({ "ran": true }))
                }
            }))
            .with_handler(
                Handler::new(records_op, move |_: Value, _: CallContext| {
                    let records_flag = Arc::clone(&records_flag);
                    async move {
                        records_flag.store(true, crate::sync::Ordering::SeqCst);
                        Ok(Value::Null)
                    }
                })
                .streaming(),
            ),
    )
}

/// Both HTTP listener callers of `DaemonSide::opened()` (`POST /v1/rpc`
/// and `GET /v1/runs/.../records`) must check `closing().error()` and
/// return `503 Service Unavailable` with `call_cancelled` without
/// dispatching the handler when `idle_stopping` / `Stopping` already
/// committed.
#[test]
fn http_rpc_and_records_reject_without_dispatching_when_daemon_is_stopping() {
    const NON_CANCELLABLE_OP: Operation = Operation {
        name: "test.must_not_run_when_stopping",
        cancellable: false,
        ..GRAB_CLIENT
    };
    const RECORDS_OP: Operation = Operation {
        name: "run.records",
        kind: OperationKind::Sequence,
        cancellable: true,
        ..GRAB_CLIENT
    };

    let env = TestEnv::new();
    let rpc_executed = Arc::new(crate::sync::AtomicBool::new(false));
    let records_executed = Arc::new(crate::sync::AtomicBool::new(false));
    let (rpc_answer, records_answer) = goodfetch_test_support::runtime().block_on(async {
        let identity = Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("0.1.0").unwrap(),
            channel: Channel::CratesIo,
        };
        let composition = stopping_http_composition(
            &NON_CANCELLABLE_OP,
            &RECORDS_OP,
            &rpc_executed,
            &records_executed,
        );
        let session = start_session_parts(&env, &identity).await;
        let dispatch = test_dispatch(identity.clone(), &composition);

        let rpc_request = super::super::http::HttpRequest {
            hello: goodfetch_protocol::connection::HelloParams {
                protocol_version: goodfetch_protocol::catalog::PROTOCOL_VERSION,
                surface: Surface::HttpListener,
                client_surface: None,
                needs: Some(Product::Foxhound),
                product_version: identity.product_version.clone(),
                token: None,
                form: Some(Form::Catalog),
                log_level: None,
                settings: serde_json::Map::new(),
                handlers: BTreeMap::new(),
                keep_daemon_alive: false,
            },
            body: json!({
                "jsonrpc": "2.0", "id": 1,
                "method": NON_CANCELLABLE_OP.name, "params": {}
            })
            .to_string()
            .into_bytes(),
            fallback_trace: None,
        };
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let rpc_answer = super::super::http::serve_http_request(
            stopping_http_context(Arc::clone(&dispatch), &session),
            rpc_request,
            &owner,
        )
        .await;
        let records_answer = super::super::http::serve_http_records(
            stopping_http_context(dispatch, &session),
            super::super::http::HttpRecordsRequest {
                hello: None,
                run_id: super::RunId::parse("stopping-run").unwrap(),
                dataset: "prices".into(),
                from: 1,
                to: Some(10),
                fallback_trace: None,
            },
            &owner,
        )
        .await;
        owner.stop().await;

        let SessionParts {
            client,
            runs,
            events,
            engine_ctx,
            engine_owner,
            lines,
            writer,
        } = session;
        drop((client, runs, events, engine_ctx, lines, writer));
        engine_owner.wait().await;
        (rpc_answer, records_answer)
    });

    assert!(!rpc_executed.load(crate::sync::Ordering::SeqCst));
    assert!(!records_executed.load(crate::sync::Ordering::SeqCst));
    let assert_rejected = |answer: super::super::http::HttpAnswer| {
        assert_eq!(
            answer.status,
            super::super::http::HttpStatus::ServiceUnavailable
        );
        let body: Value = serde_json::from_slice(&answer.body.unwrap()).unwrap();
        assert_eq!(
            body["error"]["data"]["code"],
            json!("call_cancelled"),
            "{body}"
        );
    };
    assert_rejected(rpc_answer);
    assert_rejected(records_answer);
}

/// On a Group member, Run-scoped streaming operations carrying top-level
/// `run_id` or `export_id` (`run.records`, `export.stream`, `export.save_as`,
/// `static_export.save_as`, `page.body`, `checkpoint.stream`,
/// `trace.stream`, `key_value_store.keys`) answer
/// `run_moved { run_id, owner, advertise_url }` before starting
/// local execution, while locally coordinated Runs and `session_id`/`page_id`
/// streaming operations without `run_id` execute locally (ADR 0055).
#[test]
fn run_scoped_streaming_calls_answer_run_moved_before_local_execution_while_unscoped_streams_run_locally()
 {
    use std::pin::Pin;

    use goodfetch_protocol::catalog::OperationKind;
    use goodfetch_protocol::jsonrpc::ProtocolFailure;
    use goodfetch_protocol::run::RunId;

    use crate::call_error::CallError;

    const RUN_RECORDS_OP: Operation = Operation {
        name: "run.records",
        kind: OperationKind::Sequence,
        cancellable: true,
        ..GRAB_CLIENT
    };
    const EXPORT_STREAM_OP: Operation = Operation {
        name: "export.stream",
        kind: OperationKind::Sequence,
        cancellable: true,
        ..GRAB_CLIENT
    };
    const EXPORT_SAVE_AS_OP: Operation = Operation {
        name: "export.save_as",
        kind: OperationKind::Sequence,
        cancellable: true,
        ..GRAB_CLIENT
    };
    const STATIC_EXPORT_SAVE_AS_OP: Operation = Operation {
        name: "static_export.save_as",
        kind: OperationKind::Sequence,
        cancellable: true,
        ..GRAB_CLIENT
    };
    const PAGE_ON_OP: Operation = Operation {
        name: "page.on",
        kind: OperationKind::Event,
        cancellable: true,
        ..GRAB_CLIENT
    };
    const UNSCOPED_SAVE_AS_OP: Operation = Operation {
        name: "test.save_as",
        kind: OperationKind::Sequence,
        cancellable: true,
        ..GRAB_CLIENT
    };

    struct StubExportRunLookup;
    impl super::RunOfCall for StubExportRunLookup {
        fn page_run<'a>(
            &'a self,
            _page_id: &'a str,
        ) -> Pin<Box<dyn Future<Output = Option<RunId>> + Send + 'a>> {
            Box::pin(std::future::ready(None))
        }

        fn session_run(&self, _session_id: &str) -> Option<RunId> {
            None
        }

        fn export_run(&self, export_id: &str) -> Option<RunId> {
            let (run, _) = export_id.rsplit_once(".export-")?;
            RunId::parse(run).ok()
        }
    }

    struct StubStreamRouter {
        remote_run: RunId,
        advertise_url: Option<String>,
    }

    impl crate::engine_context::GroupRouter for StubStreamRouter {
        fn route_unary(
            &self,
            _call: crate::engine_context::ForwardedCall,
            _run_id: Option<RunId>,
            _placement: Option<goodfetch_protocol::group::PlacementRequest>,
        ) -> Pin<
            Box<dyn Future<Output = Result<crate::engine_context::RoutedCall, CallError>> + Send>,
        > {
            Box::pin(async { Ok(crate::engine_context::RoutedCall::Local) })
        }

        fn verify_streaming_run_ownership(
            &self,
            run_id: RunId,
        ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send>> {
            let remote_run = self.remote_run.clone();
            let advertise_url = self.advertise_url.clone();
            Box::pin(async move {
                if run_id == remote_run {
                    Err(CallError::new(
                        &goodfetch_protocol::group::RUN_MOVED,
                        format!("Run `{run_id}` moved to Group member `worker-b`."),
                        &goodfetch_protocol::group::RunMovedDetails {
                            run_id,
                            owner: Some("worker-b".to_owned()),
                            advertise_url,
                        },
                    ))
                } else {
                    Ok(())
                }
            })
        }

        fn route_events(
            &self,
            _run_id: RunId,
        ) -> Pin<
            Box<dyn Future<Output = Result<crate::engine_context::EventsRoute, CallError>> + Send>,
        > {
            Box::pin(async { Ok(crate::engine_context::EventsRoute::Local) })
        }

        fn forward_events(
            &self,
            _owner: String,
            _peer_address: String,
            _params: goodfetch_protocol::events::EventsSubscribeParams,
            _for_model: bool,
        ) -> crate::engine_context::ForwardedEventsFuture {
            Box::pin(async {
                Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "unused",
                ))
            })
        }

        fn route_live_view(
            &self,
            _session: goodfetch_protocol::page::SessionId,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<crate::engine_context::LiveViewRoute, CallError>> + Send,
            >,
        > {
            Box::pin(async {
                Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "unused",
                ))
            })
        }

        fn open_live_view_relay(
            &self,
            _owner: String,
            _peer_address: String,
            _session: goodfetch_protocol::page::SessionId,
            _screen: goodfetch_protocol::live_view::LiveViewScreen,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<crate::engine_context::LiveViewRelay, CallError>> + Send,
            >,
        > {
            Box::pin(async {
                Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "unused",
                ))
            })
        }

        fn verify_live_view_token(
            &self,
            _session: &goodfetch_protocol::page::SessionId,
            _token: &str,
        ) -> bool {
            false
        }

        fn handoff_after_drain(
            &self,
            _deadline: tokio::time::Instant,
        ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            Box::pin(async {})
        }

        #[expect(
            clippy::unnecessary_literal_bound,
            reason = "GroupRouter::member_name trait signature returns &str"
        )]
        fn member_name(&self) -> &str {
            "lead-a"
        }
    }

    let env = TestEnv::new();
    let executed = Arc::new(crate::sync::AtomicUsize::new(0));
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("0.1.0").unwrap(),
        channel: Channel::CratesIo,
    };
    goodfetch_test_support::runtime().block_on(async {
        let mut contribution = Contribution::new("streaming-guard-test")
            .with_run_of_call(Arc::new(StubExportRunLookup))
            .with_local_run_coordinator(Arc::new(|run_id| {
                run_id.as_str() == "run-coordinated-local"
            }));
        for op in [
            &RUN_RECORDS_OP,
            &EXPORT_STREAM_OP,
            &EXPORT_SAVE_AS_OP,
            &STATIC_EXPORT_SAVE_AS_OP,
            &PAGE_ON_OP,
            &UNSCOPED_SAVE_AS_OP,
        ] {
            let count = Arc::clone(&executed);
            contribution = contribution.with_handler(
                Handler::new(op, move |_: Value, _: CallContext| {
                    let count = Arc::clone(&count);
                    async move {
                        count.fetch_add(1, crate::sync::Ordering::SeqCst);
                        Ok(json!({ "local": true }))
                    }
                })
                .streaming(),
            );
        }
        let composition = Composition::default().with(contribution);
        let mut session = start_session_with(&env, &identity, composition).await;
        session
            .engine_ctx
            .set_group_router(Some(Arc::new(StubStreamRouter {
                remote_run: RunId::parse("run-remote-b").unwrap(),
                advertise_url: Some("ws://127.0.0.1:9443".to_owned()),
            })));

        let remote_export_id = format!("run-remote-b.export-1-{}", "a".repeat(64));
        let guarded_cases = [
            ("run.records", json!({ "run_id": "run-remote-b" })),
            ("export.stream", json!({ "export_id": remote_export_id })),
            ("export.save_as", json!({ "export_id": remote_export_id })),
            (
                "static_export.save_as",
                json!({ "export_id": remote_export_id }),
            ),
            ("page.body", json!({ "run_id": "run-remote-b" })),
            ("checkpoint.stream", json!({ "run_id": "run-remote-b" })),
            ("trace.stream", json!({ "run_id": "run-remote-b" })),
            ("key_value_store.keys", json!({ "run_id": "run-remote-b" })),
        ];
        for (idx, (method, params)) in guarded_cases.into_iter().enumerate() {
            let req = json!({
                "jsonrpc": "2.0",
                "id": 100 + idx,
                "method": method,
                "params": params,
            });
            session
                .writer
                .write_all(format!("{req}\n").as_bytes())
                .await
                .unwrap();
            session.writer.flush().await.unwrap();
            let line = session.lines.next_line().await.unwrap().unwrap();
            let reply: Value = serde_json::from_str(&line).unwrap();
            let err = &reply["error"];
            assert_eq!(err["data"]["code"], json!("run_moved"), "{method}: {reply}");
            assert_eq!(err["data"]["owner"], json!("worker-b"), "{method}: {reply}");
            assert_eq!(
                err["data"]["advertise_url"],
                json!("ws://127.0.0.1:9443"),
                "{method}: {reply}"
            );
        }
        assert_eq!(
            executed.load(crate::sync::Ordering::SeqCst),
            0,
            "local streaming handlers must never execute for remote-owned Runs"
        );

        // Locally coordinated Run bypasses the router and executes locally.
        let local_coord = session
            .request("run.records", &json!({ "run_id": "run-coordinated-local" }))
            .await;
        assert_eq!(local_coord, json!({ "local": true }));

        // Streaming ops without top-level `run_id` stay unaffected.
        let page_on = session
            .request("page.on", &json!({ "page_id": "p-1" }))
            .await;
        assert_eq!(page_on, json!({ "local": true }));
        let dl_unscoped = session
            .request("test.save_as", &json!({ "download_id": "d-1" }))
            .await;
        assert_eq!(dl_unscoped, json!({ "local": true }));
        assert_eq!(executed.load(crate::sync::Ordering::SeqCst), 3);

        let SessionParts {
            client,
            runs,
            events,
            engine_ctx,
            engine_owner,
            lines,
            writer,
        } = session;
        drop((client, runs, events, engine_ctx, lines, writer));
        engine_owner.wait().await;
    });
}

#[test]
fn extract_run_id_or_session_fast_resolves_run_id_and_falls_back_to_session_id() {
    use std::pin::Pin;

    use goodfetch_protocol::run::RunId;

    use super::{RunOfCall, extract_run_id_or_session_fast, extract_streaming_run_id_fast};

    struct StubSessionLookup;
    impl RunOfCall for StubSessionLookup {
        fn page_run<'a>(
            &'a self,
            _page_id: &'a str,
        ) -> Pin<Box<dyn Future<Output = Option<RunId>> + Send + 'a>> {
            Box::pin(std::future::ready(None))
        }

        fn session_run(&self, session_id: &str) -> Option<RunId> {
            session_id
                .split_once('.')
                .and_then(|(run, _)| RunId::parse(run).ok())
        }

        fn export_run(&self, export_id: &str) -> Option<RunId> {
            export_id
                .rsplit_once(".export-")
                .and_then(|(run, _)| RunId::parse(run).ok())
        }
    }

    let resolvers: Vec<Arc<dyn RunOfCall>> = vec![Arc::new(StubSessionLookup)];

    assert_eq!(
        extract_run_id_or_session_fast(
            Some(r#"{"run_id":"run-direct-1","session_id":"run-other.session-1"}"#),
            &resolvers,
        ),
        Some(RunId::parse("run-direct-1").unwrap()),
    );
    assert_eq!(
        extract_run_id_or_session_fast(
            Some(r#"{"session_id":"run-from-session-2.session-7","events":["page"]}"#),
            &resolvers,
        ),
        Some(RunId::parse("run-from-session-2").unwrap()),
    );
    assert_eq!(
        extract_run_id_or_session_fast(
            Some(r#"{"session_id":{"nested":[1,true,null]},"run_id":"run-after-non-string"}"#),
            &resolvers,
        ),
        Some(RunId::parse("run-after-non-string").unwrap()),
    );
    assert_eq!(
        extract_run_id_or_session_fast(
            Some(r#"{"run_id":42,"session_id":"run-after-bad-run.session-3"}"#),
            &resolvers,
        ),
        Some(RunId::parse("run-after-bad-run").unwrap()),
    );
    assert_eq!(
        extract_streaming_run_id_fast(
            Some(r#"{"run_id":null,"export_id":"run-from-export-9.export-1-abc"}"#),
            &resolvers,
        ),
        Some(RunId::parse("run-from-export-9").unwrap()),
    );
    assert_eq!(
        extract_run_id_or_session_fast(Some(r#"{"page_id":"page-1"}"#), &resolvers),
        None,
    );
    assert_eq!(extract_run_id_or_session_fast(None, &resolvers), None);
}

#[test]
fn inject_trace_meta_leaves_malformed_non_object_meta_intact() {
    let context = goodfetch_protocol::jsonrpc::TraceContext {
        traceparent: Some("00-0123456789abcdef0123456789abcdef-0123456789abcdef-01".to_owned()),
        tracestate: None,
    };
    let forwarded =
        super::group_routing::inject_trace_meta(Some(r#"{"_meta":"bad","run_id":"r1"}"#), &context);
    let parsed: Value = serde_json::from_str(&forwarded).unwrap();
    assert_eq!(parsed["_meta"], json!("bad"));
    assert_eq!(parsed["run_id"], json!("r1"));

    let valid = super::group_routing::inject_trace_meta(
        Some(r#"{"_meta":{"form":"tool","acting_for_model":true},"run_id":"r1"}"#),
        &context,
    );
    let valid_parsed: Value = serde_json::from_str(&valid).unwrap();
    assert_eq!(valid_parsed["_meta"]["form"], json!("tool"));
    assert_eq!(valid_parsed["_meta"]["acting_for_model"], json!(true));
    assert_eq!(
        valid_parsed["_meta"]["traceparent"],
        json!("00-0123456789abcdef0123456789abcdef-0123456789abcdef-01")
    );
}
