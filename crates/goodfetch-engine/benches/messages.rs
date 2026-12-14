//! B3's message scenario (ADR 0140's E1), shared by its counts cell
//! (`examples/counts.rs`), its Callgrind and DHAT targets and its test: a
//! Client that says `hello`, subscribes to events and then sends a fixed
//! traffic over the in-memory network, on the tests' paused current-thread
//! runtime, to an engine whose stand-in handlers do only what the protocol
//! asks of them. Each outcome the path has is in it: small params
//! (`engine.info`), large params (a `route.fulfill` body), and a Plugin's
//! messages and events: a call whose handler sends the program a handler
//! request (`plugin_record.handle`), receives a large Record via
//! `plugin_record.push` (shaped as `crawl_request.push`), reads the empty
//! reply to `plugin_record.handle`, publishes an event and logs a line. The
//! Plugin's entries are stand-ins of this file, shaped as a crawl's are: the
//! engine names none of Foxhound's (ADR 0099). A body stored in a Run and read
//! back by
//! `page.body` under the Client's credits sends its `$/chunk`s too, and
//! `run.finish` ends its Run while the Client still reads its events. The
//! scenario runs on either carriage (ADR 0049): an Attached engine's
//! stdio, or a WebSocket to an Exposed Daemon, through the same `rpc`
//! dispatch. Its Valgrind targets' scenarios dispatch [`MESSAGES`]
//! messages each beyond [`NO_MESSAGES`], which `xtask counts` divides by.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::daemon::{DaemonEnd, DaemonOptions, Drain, Holds, Succession};
use goodfetch_engine::endpoint::{Authorities, Exposure, Termination};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::http_listener::HttpListenerOptions;
use goodfetch_engine::log::LogEvents;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::ops::Ops;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::runs::{EndedBy, Start, Started};
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{
    self, ConnectionReader, ConnectionWriter, InMemoryDialer, InMemoryNetwork, Network,
};
use goodfetch_engine::{
    CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine, Guard,
    Handler, Identity, Params,
};
use goodfetch_protocol::catalog::{
    HandlerRequest, Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach,
    Stability, schema_of,
};
use goodfetch_protocol::checkpoint::RUN_CHECKPOINTING;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::http_listener::{
    EVENTS_PATH, HEADER_FORM, HEADER_PRODUCT, HEADER_PROTOCOL, RPC_PATH,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::route::{ROUTE_FULFILL, RouteAnswered, RouteFulfillParams};
use goodfetch_protocol::page::{BodyHandle, CHUNK_BYTES};
use goodfetch_protocol::run::{RunId, RunKind, Tags};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Join, Lines};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::http::Request;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};
use tracing_subscriber::layer::SubscriberExt as _;

/// The bytes of a large params' body and of a large Record's text.
const LARGE_BYTES: usize = 64 * 1024;

/// The bytes of a body a Run stores, which `page.body` sends in
/// [`BODY_CHUNKS`] `$/chunk`s, the last of one byte.
const BODY_BYTES: usize = 2 * CHUNK_BYTES + 1;

/// The `$/chunk`s that carry one stored body.
pub(crate) const BODY_CHUNKS: usize = BODY_BYTES.div_ceil(CHUNK_BYTES);

/// The address an Exposed Daemon's listener names, on the in-memory
/// network.
const ADDRESS: &str = "127.0.0.1:7900";

/// The address the HTTP listener names, on the in-memory network.
const HTTP_ADDRESS: &str = "127.0.0.1:7700";

/// The Daemon's per-launch token, which a `hello` over WebSocket carries.
const TOKEN: &str = "b3-launch-token";

/// The bytes a Valgrind target's plant encodes beside the call's params.
const PLANT_BYTES: usize = 8 * 1024;

/// The messages each of the Valgrind targets' scenarios sends beyond what
/// opens it.
pub(crate) const MESSAGES: usize = 100;

/// The variable the Valgrind targets read a plant from: any value plants.
pub(crate) const PLANT_VARIABLE: &str = "GOODFETCH_COUNTS_PLANT";

/// Only what opens a run.
pub(crate) const NO_MESSAGES: Traffic = Traffic {
    small: 0,
    large: 0,
    plugin: 0,
    bodies: 0,
};

/// [`MESSAGES`] messages of small params.
pub(crate) const SMALL_PARAMS: Traffic = Traffic {
    small: MESSAGES,
    large: 0,
    plugin: 0,
    bodies: 0,
};

/// [`MESSAGES`] messages of large params: calls with a large body and a
/// Plugin's calls, `plugin_record.push` requests carrying a large Record, and
/// empty handler replies (`large + 3 * plugin == MESSAGES`).
pub(crate) const LARGE_PARAMS: Traffic = Traffic {
    small: 0,
    large: MESSAGES - 3 * (MESSAGES / 5),
    plugin: MESSAGES / 5,
    bodies: 0,
};

/// The messages a Client sends behind what opens every run of the scenario.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Traffic {
    /// `engine.info` calls.
    pub(crate) small: usize,
    /// `route.fulfill` calls with a large body.
    pub(crate) large: usize,
    /// Calls that each send a handler request, receive a `plugin_record.push`
    /// carrying a large Record and an empty reply, publish an event and log a
    /// line: three messages in each.
    pub(crate) plugin: usize,
    /// Bodies, each stored in a Run of its own by a call, then read by
    /// `page.body` under one `$/credit` for its [`BODY_CHUNKS`] chunks, and
    /// its Run ended by `run.finish`: four messages in each.
    pub(crate) bodies: usize,
}

impl Traffic {
    /// What opens a run: `hello`, `events.subscribe` and `$/credit`.
    const OPENING: usize = 3;

    /// What ends it: the `$/cancel` of the subscription.
    const CLOSING: usize = 1;

    /// What opens and ends an HTTP RPC run: `run.start` and `run.finish`.
    const HTTP_RPC_FRAMING: usize = 2;

    /// Large-payload calls sent over [`Carriage::HttpRpc`]: `large + 3 * plugin`
    /// so [`LARGE_PARAMS`] sends [`MESSAGES`] calls above [`NO_MESSAGES`],
    /// matching `B3.valgrind.units` and stdio/WebSocket.
    pub(crate) const fn http_rpc_large_calls(self) -> usize {
        self.large + 3 * self.plugin
    }

    /// Total HTTP requests sent for `self` over [`Carriage::HttpRpc`]:
    /// `run.start`, `small`, [`Self::http_rpc_large_calls`] (with one reserved
    /// for the HTTP Records route when non-zero), and `run.finish`.
    pub(crate) const fn http_rpc_requests(self) -> usize {
        Self::HTTP_RPC_FRAMING + self.small + self.http_rpc_large_calls()
    }

    /// The messages the Client sends, what opens and ends the run included.
    pub(crate) const fn incoming(self) -> usize {
        Self::OPENING + self.small + self.large + 3 * self.plugin + 4 * self.bodies + Self::CLOSING
    }

    /// The requests among them: `hello`, `events.subscribe` and each call
    /// (including `plugin_record.push`), every one with params; a `$/credit`
    /// and a reply to a handler request are none.
    pub(crate) const fn requests(self) -> usize {
        2 + self.small + self.large + 2 * self.plugin + 3 * self.bodies
    }

    /// The answers the Client waits for before it ends the subscription:
    /// `hello`'s and each call's; `events.subscribe` answers only once its
    /// subscription ends.
    const fn calls_answered(self) -> usize {
        self.requests() - 1
    }

    /// The ID of the call that stores the first body: the calls before it
    /// count up from `hello`'s 0. Each body's `page.body` call takes the ID
    /// [`Self::bodies`] past its store's.
    const fn first_body(self) -> usize {
        2 + self.small + self.large + self.plugin
    }

    /// The ID of the first `plugin_record.push` call, past all body calls.
    const fn first_push(self) -> usize {
        self.first_body() + 3 * self.bodies
    }
}

/// The carriage a Connection's messages travel on (ADR 0049).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Carriage {
    /// An Attached engine's stdio: one JSON-RPC message a line.
    Stdio,
    /// A WebSocket to an Exposed Daemon: one JSON-RPC message a WebSocket
    /// message, its `hello` carrying the Daemon's token.
    WebSocket,
    /// The Daemon's HTTP JSON-RPC listener (`POST /v1/rpc`, ADR 0027): one
    /// JSON-RPC request per HTTP request, carrying `hello`'s fields in headers.
    HttpRpc,
    /// A local Daemon over its OS Unix domain socket (or loopback TCP on
    /// Windows, ADR 0024): one JSON-RPC message a line over a real socket.
    UnixSocket,
}

/// Whether the Connection asks for log events, the feature on this path that
/// can be switched off: `hello`'s `log_level`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Logs {
    On,
    Off,
}

/// One extra unit of work a call does, given its params.
pub(crate) type Plant = Arc<dyn Fn(Params<'_>) + Send + Sync>;

/// What a Valgrind target's run of the scenario reads, made outside what it
/// measures.
pub(crate) struct Input {
    traffic: Traffic,
    logs: Logs,
    carriage: Carriage,
    plant: Option<Plant>,
    home: TempDir,
}

/// The Valgrind targets' setup: their home, and their plant when
/// [`PLANT_VARIABLE`] asks for it: the call's params copied and encoded and a
/// few KiB encoded, enough to pass the 0.5 % a figure may vary by.
///
/// It first runs what opens every run, on a home of its own, so the work
/// done once per process stays out of what each scenario measures, alike in
/// every scenario, and cancels in the difference `xtask counts` takes:
/// - the sandbox probe's fork (`sandbox_probe`'s `this_host`): the child's
///   profile carries every count the parent made before the fork, which
///   happens later in a run with more messages, so each scenario counted
///   its own share of the run twice (about 11,550 instructions and 18
///   allocations per small message);
/// - where the one-time zeroed buffers land (the Connection's read buffer,
///   the Client's): on pages fresh from the OS the allocator skips their
///   zeroing, and one run of a pair skipping it while the other paid it
///   moved the figure per message by about 330 instructions.
pub(crate) fn input(traffic: Traffic, logs: Logs, carriage: Carriage) -> Input {
    let plant = std::env::var_os(PLANT_VARIABLE).map(|_| {
        let document = json!({ "text": "x".repeat(PLANT_BYTES) });
        Arc::new(move |params: Params<'_>| {
            let copied: Value =
                serde_json::from_str(params.json()).expect("invariant: a call's params are JSON");
            drop(serde_json::to_vec(&copied));
            drop(serde_json::to_vec(&document));
        }) as Plant
    });
    let warming = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    run(
        NO_MESSAGES,
        logs,
        carriage,
        Metrics::none(),
        plant.clone(),
        warming.path(),
    );
    drop(warming);
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    Input {
        traffic,
        logs,
        carriage,
        plant,
        home,
    }
}

/// The Valgrind targets' run: answers how many messages left the engine.
pub(crate) fn dispatched(input: &Input) -> usize {
    run(
        input.traffic,
        input.logs,
        input.carriage,
        Metrics::none(),
        input.plant.clone(),
        input.home.path(),
    )
    .outgoing
}

/// The Valgrind targets' teardown: removes the home.
pub(crate) fn done((outgoing, input): (usize, Input)) -> usize {
    drop(input);
    outgoing
}

impl Sent {
    /// The answers and events among them, each its own encode: every
    /// message but the `$/events` batches, which copy the events they
    /// carry, encoded as they were published (ADR 0140's E1).
    pub(crate) fn answers_and_events(&self) -> usize {
        self.outgoing - self.event_batches + self.events
    }
}

/// How many events the `$/events` batch `line` carries.
fn carried(line: &str) -> usize {
    let batch: Value = serde_json::from_str(line).expect("invariant: the engine sends JSON lines");
    batch["params"]["events"]
        .as_array()
        .expect("invariant: a `$/events` batch carries its events")
        .len()
}

/// What a run of the scenario saw leave the engine.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Sent {
    /// Every message: answers, handler requests, event batches, log events.
    pub(crate) outgoing: usize,
    /// The `$/events` batches among them.
    pub(crate) event_batches: usize,
    /// The events those batches carry.
    pub(crate) events: usize,
    /// The `$/log` lines among them.
    pub(crate) log_lines: usize,
    /// The handler requests among them.
    pub(crate) handler_requests: usize,
    /// The `$/chunk`s among them.
    pub(crate) chunks: usize,
}

/// The Plugin's call, which starts its work as a crawl's start does.
const PLUGIN_CALL: Operation = Operation {
    name: "plugin.call",
    description: "Asks the stand-in Plugin to handle one attempt.",
    class: OperationClass::Effect,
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

/// The handler request the Plugin's call sends the program.
const PLUGIN_HANDLE: HandlerRequest = HandlerRequest {
    name: "plugin_record.handle",
    description: "Asks the program's handler to process one attempt.",
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: PROTOCOL_VERSION,
};

/// The Plugin's push call, shaped as `crawl_request.push` is: takes a
/// large Record in its params.
const PLUGIN_PUSH: Operation = Operation {
    name: "plugin_record.push",
    description: "Accepts pushed Records for an attempt.",
    ..PLUGIN_CALL
};

/// What `plugin_record.push` takes: shaped as `crawl_request.push`'s params.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PushParams {
    #[expect(dead_code, reason = "read off the wire, as a push's run ID is")]
    run_id: String,
    #[expect(dead_code, reason = "read off the wire, as a push's work item ID is")]
    crawl_request_id: String,
    #[expect(dead_code, reason = "read off the wire, as a push's lease epoch is")]
    lease_epoch: u64,
    #[expect(
        dead_code,
        reason = "read off the wire, as a pushed Record's Dataset is"
    )]
    dataset: String,
    records: Vec<Value>,
}

/// What the program's handler answers: empty, or its skip.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Handled {
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "a handler's answer has the field, which no scenario sets"
    )]
    skipped: Option<Value>,
}

/// Accepts pushed Records, as `crawl_request.push` does.
async fn plugin_push(params: PushParams, _context: CallContext) -> Result<Value, CallError> {
    Ok(json!({ "pushed": params.records.len() }))
}

/// A call of a Plugin: its handler request, its event and its log line.
async fn plugin_call(params: Value, context: CallContext) -> Result<Value, CallError> {
    let failed = |error: goodfetch_engine::client::ClientRequestError| {
        CallError::protocol(ProtocolFailure::InternalError, error.to_string())
    };
    let _handled: Handled = context
        .client()
        .send(&PLUGIN_HANDLE, &params)
        .await
        .map_err(failed)?
        .answer()
        .await
        .map_err(failed)?;
    context
        .events()
        .publish(&RUN_CHECKPOINTING, None, &json!({ "records": 1 }))
        .await;
    tracing::info!(records = 1, "a Plugin's call was handled");
    Ok(json!({ "records": 1 }))
}

/// The Plugin's call that keeps a page body, as a crawl's fetch does: it
/// starts a Run and stores the body in it.
const PLUGIN_STORE_BODY: Operation = Operation {
    name: "plugin.store_body",
    description: "Asks the stand-in Plugin to keep one page body in a Run of its own.",
    ..PLUGIN_CALL
};

/// What the call that stores a body takes: the Run it starts.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StoreBody {
    run_id: RunId,
}

/// Starts the Run `run_id` and stores [`BODY_BYTES`] in it, answering the
/// body's handle, which `page.body` reads.
async fn store_body(params: StoreBody, context: CallContext) -> Result<BodyHandle, CallError> {
    let failed = |error: String| CallError::protocol(ProtocolFailure::InternalError, error);
    let started = context
        .runs()
        .start(Start {
            run_id: Some(params.run_id),
            tags: Tags::default(),
            kind: RunKind::Collie,
            needs: Product::Collie,
            inputs: std::collections::BTreeMap::new(),
            ended_by: EndedBy::Finish,
            initialize: None,
            policy_version: None,
            weakened: Vec::new(),
            binding: None,
            clean_up_digest: None,
            checkpoint_interval: None,
            timeout: None,
            settings: None,
            detached: false,
        })
        .await
        .map_err(|error| failed(error.to_string()))?;
    let Started::New(run) = started else {
        return Err(failed("the body's Run began before".to_owned()));
    };
    run.files
        .store_body(vec![b'x'; BODY_BYTES].into())
        .await
        .map_err(|error| failed(error.to_string()))
}

/// `route.fulfill`, its params read and nothing reaching a browser.
async fn fulfill(
    _params: RouteFulfillParams,
    _context: CallContext,
) -> Result<RouteAnswered, CallError> {
    Ok(RouteAnswered {})
}

#[derive(serde::Deserialize)]
struct StandInRecordsParams {
    #[serde(default)]
    after: Option<u64>,
    #[serde(default)]
    through: Option<u64>,
}

async fn stand_in_run_records(
    params: StandInRecordsParams,
    context: CallContext,
) -> Result<Value, CallError> {
    #[derive(serde::Serialize)]
    struct SyntheticRecord<'a> {
        number: u64,
        value: SyntheticValue<'a>,
        request_id: &'a str,
        url: &'a str,
        committed_at: &'a str,
        provenance: SyntheticProvenance<'a>,
    }
    #[derive(serde::Serialize)]
    struct SyntheticValue<'a> {
        sku: u64,
        title: &'a str,
    }
    #[derive(serde::Serialize)]
    struct SyntheticProvenance<'a> {
        request_id: &'a str,
    }

    let stream = context.stream();
    let start = params.after.unwrap_or(0).saturating_add(1);
    let end = params.through.unwrap_or(start);
    let mut count = 0_u64;
    let mut last = params.after.unwrap_or(0);
    for number in start..=end {
        let _ = stream.spend(1).await;
        let record = SyntheticRecord {
            number,
            value: SyntheticValue {
                sku: number,
                title: "b3-item",
            },
            request_id: "req-1",
            url: "https://shop.test/item",
            committed_at: "2026-11-28T00:00:00Z",
            provenance: SyntheticProvenance {
                request_id: "req-1",
            },
        };
        if !stream.notify_record("$/record", number, &record).await {
            break;
        }
        count += 1;
        last = number;
    }
    Ok(json!({ "count": count, "last": last }))
}

const STAND_IN_RUN_RECORDS: Operation = Operation {
    name: "run.records",
    description: "B3 stand-in `run.records` for the HTTP listener Records route.",
    class: OperationClass::Read,
    kind: OperationKind::Sequence,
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

/// The engine's own operations and the stand-ins, each call doing `plant`
/// first.
fn composition(plant: Option<Plant>) -> Composition {
    let stand_ins = Contribution::new("b3-stand-ins")
        .with_handler(Handler::new(&ROUTE_FULFILL, fulfill))
        .with_handler(Handler::new(&PLUGIN_CALL, plugin_call))
        .with_handler(Handler::new(&PLUGIN_PUSH, plugin_push))
        .with_handler(Handler::new(&PLUGIN_STORE_BODY, store_body))
        .with_handler(Handler::new(&STAND_IN_RUN_RECORDS, stand_in_run_records).streaming())
        .with_http_records_operation(&STAND_IN_RUN_RECORDS);
    let engine = goodfetch_engine::contribution();
    match plant {
        None => Composition::default().with(engine).with(stand_ins),
        Some(plant) => {
            let guard: Guard = Arc::new(move |_operation, params, _read, _context| {
                plant(params);
                None
            });
            Composition::default()
                .with(engine.guarded(&guard))
                .with(stand_ins.guarded(&guard))
        }
    }
}

/// The lines a run opens with and those its traffic sends unprompted, the
/// `hello` over WebSocket with the Daemon's token.
fn request_lines(traffic: Traffic, logs: Logs, carriage: Carriage) -> Vec<u8> {
    let log_level = match logs {
        Logs::On => "info",
        Logs::Off => "off",
    };
    let mut hello = json!({ "jsonrpc": "2.0", "id": 0, "method": "hello", "params": {
        "protocol_version": "0.1", "surface": "rust", "needs": "collie",
        "product_version": "0.0.0", "log_level": log_level,
    } });
    match carriage {
        Carriage::Stdio => {}
        Carriage::WebSocket | Carriage::UnixSocket => {
            hello["params"]["token"] = json!(TOKEN);
        }
        Carriage::HttpRpc => {
            unreachable!("HTTP RPC builds its own requests in `send_http_rpc_traffic`")
        }
    }
    let mut lines = format!(
        "{}\n{}\n{}\n",
        hello,
        r#"{"jsonrpc":"2.0","id":1,"method":"events.subscribe","params":{}}"#,
        r#"{"jsonrpc":"2.0","method":"$/credit","params":{"id":1,"credits":100000}}"#,
    )
    .into_bytes();
    let mut id = 1;
    let mut next = || {
        id += 1;
        id
    };
    // Trace context `_meta` carried in `params` so E1 (benchmark B3) measures
    // engine-side `_meta` decoding alongside params decoding (ADR 0132, ADR 0140, issue 3406).
    let trace_meta = r#""_meta":{"traceparent":"00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01","tracestate":"vendor=value"}"#;
    for _ in 0..traffic.small {
        lines.extend_from_slice(
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{},\"method\":\"engine.info\",\"params\":{{{trace_meta}}}}}\n",
                next()
            )
            .as_bytes(),
        );
    }
    let body = "QUJD".repeat(LARGE_BYTES / 4);
    for _ in 0..traffic.large {
        lines.extend_from_slice(
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{},\"method\":\"route.fulfill\",\"params\":{{\"route_id\":\"route-1\",\"status\":200,\"body\":\"{body}\",{trace_meta}}}}}\n",
                next()
            )
            .as_bytes(),
        );
    }
    for _ in 0..traffic.plugin {
        lines.extend_from_slice(
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{},\"method\":\"plugin.call\",\"params\":{{\"attempt\":1,{trace_meta}}}}}\n",
                next()
            )
            .as_bytes(),
        );
    }
    for body in 0..traffic.bodies {
        let id = next();
        assert_eq!(
            id,
            traffic.first_body() + body,
            "invariant: the bodies' calls come last, where `body_lines` looks for their answers"
        );
        lines.extend_from_slice(
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"plugin.store_body\",\"params\":{{\"run_id\":\"body-{body}\"}}}}\n"
            )
            .as_bytes(),
        );
    }
    lines
}

/// What ends a run: the `$/cancel` of the subscription, which answers then.
const CANCEL_SUBSCRIPTION: &str =
    "{\"jsonrpc\":\"2.0\",\"method\":\"$/cancel\",\"params\":{\"id\":1}}\n";

/// What the Client sends once the call `id` answered `result`: when it
/// stored a body, the `page.body` call that reads it and the `$/credit`
/// for its chunks; when it read one, the `run.finish` of the body's Run.
fn body_lines(traffic: Traffic, id: usize, result: &Value) -> Option<Vec<u8>> {
    let first = traffic.first_body();
    let next = id + traffic.bodies;
    if (first..first + traffic.bodies).contains(&id) {
        return Some(
            format!(
                "{}\n{}\n",
                json!({ "jsonrpc": "2.0", "id": next, "method": "page.body", "params": {
                    "run_id": result["run_id"], "body": result["body"],
                } }),
                json!({ "jsonrpc": "2.0", "method": "$/credit", "params": {
                    "id": next, "credits": BODY_CHUNKS,
                } }),
            )
            .into_bytes(),
        );
    }
    let read = first + traffic.bodies;
    (read..read + traffic.bodies).contains(&id).then(|| {
        format!(
            "{}\n",
            json!({ "jsonrpc": "2.0", "id": next, "method": "run.finish", "params": {
                "run_id": format!("body-{}", id - read),
            } }),
        )
        .into_bytes()
    })
}

/// The `plugin_record.push` carrying a large Record followed by the empty
/// reply to the handler request `handle_id`.
fn push_and_handled_lines(push_id: usize, handle_id: usize, text: &str) -> Vec<u8> {
    format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{push_id},\"method\":\"plugin_record.push\",\"params\":{{\"run_id\":\"b3-run\",\"crawl_request_id\":\"req-{handle_id}\",\"lease_epoch\":1,\"dataset\":\"default\",\"records\":[{{\"url\":\"https://example.test/\",\"text\":\"{text}\"}}]}}}}\n{{\"jsonrpc\":\"2.0\",\"id\":{handle_id},\"result\":{{}}}}\n"
    )
    .into_bytes()
}

/// A WebSocket's Client end over the in-memory network.
type ClientSocket = WebSocketStream<Join<ConnectionReader, ConnectionWriter>>;

/// The Client's sending side on its carriage.
enum Sending {
    Lines(ConnectionWriter),
    Messages(SplitSink<ClientSocket, Message>),
}

impl Sending {
    /// Sends `lines`, each ended by a newline: as they are, or each as one
    /// WebSocket message, flushed once all are in.
    async fn send(&mut self, lines: &[u8]) {
        match self {
            Self::Lines(writer) => writer.write_all(lines).await.expect("invariant: in memory"),
            Self::Messages(sink) => {
                for line in lines.split(|byte| *byte == b'\n') {
                    if line.is_empty() {
                        continue;
                    }
                    let text = std::str::from_utf8(line)
                        .expect("invariant: the Client's lines are JSON text");
                    sink.feed(Message::text(text.to_owned()))
                        .await
                        .expect("invariant: in memory");
                }
                sink.flush().await.expect("invariant: in memory");
            }
        }
    }

    /// Shuts the sending side down, or closes the WebSocket.
    async fn close(self) {
        match self {
            Self::Lines(mut writer) => writer.shutdown().await.expect("invariant: in memory"),
            Self::Messages(mut sink) => sink.close().await.expect("invariant: in memory"),
        }
    }
}

/// The Client's receiving side on its carriage.
enum Receiving {
    Lines(Lines<BufReader<ConnectionReader>>),
    Messages(SplitStream<ClientSocket>),
}

/// One message the engine sent, as it arrived.
enum Received {
    Line(String),
    Message(Utf8Bytes),
}

impl Received {
    fn text(&self) -> &str {
        match self {
            Self::Line(line) => line,
            Self::Message(text) => text.as_str(),
        }
    }
}

impl Receiving {
    /// The next message, or none once the engine closed its side.
    async fn next(&mut self) -> Option<Received> {
        match self {
            Self::Lines(lines) => lines.next_line().await.ok().flatten().map(Received::Line),
            Self::Messages(stream) => loop {
                match stream.next().await? {
                    Ok(Message::Text(text)) => return Some(Received::Message(text)),
                    Ok(Message::Close(_)) | Err(_) => return None,
                    Ok(_) => {}
                }
            },
        }
    }
}

/// Opens the Client's Connection on `carriage`: over WebSocket, by a
/// handshake from the Daemon's own origin.
async fn connect(dialer: &InMemoryDialer, carriage: Carriage) -> (Sending, Receiving) {
    let (reader, writer) = dialer
        .connect()
        .await
        .expect("invariant: the engine listens")
        .split();
    match carriage {
        Carriage::Stdio => (
            Sending::Lines(writer),
            Receiving::Lines(BufReader::new(reader).lines()),
        ),
        Carriage::WebSocket => {
            let request = Request::builder()
                .uri(format!("ws://{ADDRESS}/"))
                .header("Host", ADDRESS)
                .header("Origin", format!("http://{ADDRESS}"))
                .header("Connection", "Upgrade")
                .header("Upgrade", "websocket")
                .header("Sec-WebSocket-Version", "13")
                .header("Sec-WebSocket-Key", generate_key())
                .body(())
                .expect("invariant: a literal handshake");
            let (socket, _) =
                tokio_tungstenite::client_async(request, tokio::io::join(reader, writer))
                    .await
                    .expect("invariant: the Daemon accepts its own origin");
            let (sink, stream) = socket.split();
            (Sending::Messages(sink), Receiving::Messages(stream))
        }
        Carriage::HttpRpc => unreachable!("HTTP RPC uses `http_client` directly"),
        Carriage::UnixSocket => unreachable!("Unix socket uses `connect_unix` directly"),
    }
}

/// Connects the Client over a real local Daemon endpoint (Unix domain socket
/// on Unix, loopback TCP on Windows).
async fn connect_unix(endpoint: &DaemonEndpoint) -> (Sending, Receiving) {
    let (reader, writer) = transport::connect_daemon(endpoint)
        .await
        .expect("invariant: the local Daemon socket listens")
        .split();
    (
        Sending::Lines(writer),
        Receiving::Lines(BufReader::new(reader).lines()),
    )
}

/// Sends `run.start`, `traffic.small` + `traffic.large` `POST /v1/rpc` calls
/// and `run.finish` while following that Run over `GET /v1/events` (ADRs 0027
/// and 0140's E1), returning how many answers and SSE events came back.
async fn http_client(dialer: InMemoryDialer, traffic: Traffic) -> Sent {
    use http_body_util::Full;
    use hyper::body::Bytes;

    let (mut sse_sender, sse_conn) = open_http1(&dialer).await;
    let (mut rpc_sender, rpc_conn) = open_http1(&dialer).await;
    let sse_drive = async move {
        let _ = sse_conn.await;
    };
    let rpc_drive = async move {
        let _ = rpc_conn.await;
    };

    let auth = format!("Bearer {TOKEN}");
    let run_traffic = async move {
        let sse_req = hyper::Request::builder()
            .method(hyper::Method::GET)
            .uri(format!("{EVENTS_PATH}?run=b3-http&after=0"))
            .header("Host", HTTP_ADDRESS)
            .header("Authorization", &auth)
            .body(Full::new(Bytes::new()))
            .expect("invariant: literal SSE request");
        let sse_response = sse_sender
            .send_request(sse_req)
            .await
            .expect("invariant: GET /v1/events succeeds");
        assert_eq!(sse_response.status(), hyper::StatusCode::OK);
        let mut sse_body = sse_response.into_body();

        let outgoing = send_http_rpc_traffic(&mut rpc_sender, &auth, traffic).await;
        drop(rpc_sender);

        let events = drain_http_sse_events(&mut sse_body).await;
        drop(sse_body);
        drop(sse_sender);
        Sent {
            outgoing,
            event_batches: 0,
            events,
            log_lines: 0,
            handler_requests: 0,
            chunks: 0,
        }
    };
    tokio::join!(sse_drive, rpc_drive, run_traffic).2
}

async fn open_http1(
    dialer: &InMemoryDialer,
) -> (
    hyper::client::conn::http1::SendRequest<http_body_util::Full<hyper::body::Bytes>>,
    hyper::client::conn::http1::Connection<
        hyper_util::rt::TokioIo<Join<ConnectionReader, ConnectionWriter>>,
        http_body_util::Full<hyper::body::Bytes>,
    >,
) {
    let (reader, writer) = dialer
        .connect()
        .await
        .expect("invariant: the HTTP listener accepts")
        .split();
    let io = hyper_util::rt::TokioIo::new(tokio::io::join(reader, writer));
    hyper::client::conn::http1::handshake(io)
        .await
        .expect("invariant: HTTP/1.1 handshake succeeds")
}

async fn send_http_rpc_traffic(
    sender: &mut hyper::client::conn::http1::SendRequest<http_body_util::Full<hyper::body::Bytes>>,
    auth: &str,
    traffic: Traffic,
) -> usize {
    use http_body_util::{BodyExt as _, Full};
    use hyper::body::Bytes;

    let protocol = PROTOCOL_VERSION.to_string();
    let mut outgoing = 0;
    let large_body = "QUJD".repeat(LARGE_BYTES / 4);
    let large_count = traffic.http_rpc_large_calls();
    // Reserve one of the large calls for a 1,000-Record HTTP Records route
    // answer (`GET /v1/runs/b3-http/datasets/records/records?from=1&to=1000`,
    // ADR 0140's E1, issue 1525) so B3 holds it to the same register figures.
    let records_route_calls = usize::from(large_count > 0);
    let fulfill_count = large_count - records_route_calls;
    let start_id = 1_usize;
    let finish_id = 2 + traffic.small + fulfill_count;
    let bodies = std::iter::once(format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{start_id},\"method\":\"run.start\",\"params\":{{\"run_id\":\"b3-http\"}}}}"
    ))
    .chain((2..=1 + traffic.small).map(|current| {
        format!("{{\"jsonrpc\":\"2.0\",\"id\":{current},\"method\":\"engine.info\",\"params\":{{}}}}")
    }))
    .chain((2 + traffic.small..=1 + traffic.small + fulfill_count).map(|current| {
        format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{current},\"method\":\"route.fulfill\",\"params\":{{\"route_id\":\"route-1\",\"status\":200,\"body\":\"{large_body}\"}}}}"
        )
    }))
    .chain(std::iter::once(format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{finish_id},\"method\":\"run.finish\",\"params\":{{\"run_id\":\"b3-http\"}}}}"
    )));
    for body in bodies {
        let request = hyper::Request::builder()
            .method(hyper::Method::POST)
            .uri(RPC_PATH)
            .header("Host", HTTP_ADDRESS)
            .header("Authorization", auth)
            .header(HEADER_PROTOCOL, &protocol)
            .header(HEADER_PRODUCT, "foxhound")
            .header(HEADER_FORM, "catalog")
            .body(Full::new(Bytes::from(body)))
            .expect("invariant: literal HTTP RPC request");
        let response = sender
            .send_request(request)
            .await
            .expect("invariant: HTTP RPC request succeeds");
        assert_eq!(response.status(), hyper::StatusCode::OK);
        let _ = response
            .into_body()
            .collect()
            .await
            .expect("invariant: HTTP RPC response body reads");
        outgoing += 1;
    }
    if records_route_calls > 0 {
        let request = hyper::Request::builder()
            .method(hyper::Method::GET)
            .uri("/v1/runs/b3-http/datasets/records/records?from=1&to=1000")
            .header("Host", HTTP_ADDRESS)
            .header("Authorization", auth)
            .header(HEADER_PROTOCOL, &protocol)
            .header(HEADER_PRODUCT, "foxhound")
            .header(HEADER_FORM, "catalog")
            .body(Full::new(Bytes::new()))
            .expect("invariant: literal HTTP Records request");
        let response = sender
            .send_request(request)
            .await
            .expect("invariant: HTTP Records request succeeds");
        assert_eq!(response.status(), hyper::StatusCode::OK);
        let _ = response
            .into_body()
            .collect()
            .await
            .expect("invariant: HTTP Records response body reads");
        outgoing += 1;
    }
    outgoing
}

async fn drain_http_sse_events(sse_body: &mut hyper::body::Incoming) -> usize {
    use http_body_util::BodyExt as _;

    let mut buffer = String::new();
    let mut events = 0;
    let mut saw_finished_axes = false;
    let mut saw_finished_progress = false;
    while !(saw_finished_axes && saw_finished_progress) {
        let frame = sse_body
            .frame()
            .await
            .expect("invariant: SSE stream yields every Run lifecycle event")
            .expect("invariant: SSE frame reads");
        if let Some(chunk) = frame.data_ref() {
            buffer.push_str(std::str::from_utf8(chunk).expect("invariant: UTF-8 SSE"));
            while let Some(pos) = buffer.find("\n\n") {
                let event_frame = &buffer[..pos];
                if event_frame.contains("event: run.axes_changed")
                    && event_frame.contains("\"lifecycle\":\"finished\"")
                {
                    saw_finished_axes = true;
                }
                if event_frame.contains("event: run.progress")
                    && event_frame.contains("\"lifecycle\":\"finished\"")
                {
                    saw_finished_progress = true;
                }
                buffer.drain(..pos + 2);
                events += 1;
            }
        }
    }
    events
}

/// The Client: sends `lines` on `carriage`, answers each handler request,
/// reads each stored body and finishes its Run, ends the subscription once
/// each of `traffic`'s calls was answered, closes once that was answered too
/// and reads to the end.
async fn client(
    dialer: InMemoryDialer,
    carriage: Carriage,
    traffic: Traffic,
    lines: &[u8],
) -> Sent {
    let (sending, receiving) = connect(&dialer, carriage).await;
    drive_client(sending, receiving, traffic, lines).await
}

async fn drive_client(
    mut sending: Sending,
    mut receiving: Receiving,
    traffic: Traffic,
    lines: &[u8],
) -> Sent {
    let (replies, mut to_send) = mpsc::unbounded_channel::<Vec<u8>>();
    let writing = async {
        sending.send(lines).await;
        while let Some(line) = to_send.recv().await {
            sending.send(&line).await;
        }
        sending.close().await;
    };
    let receive = async {
        let text = "x".repeat(LARGE_BYTES);
        let mut replies = Some(replies);
        let reply = |replies: &Option<mpsc::UnboundedSender<Vec<u8>>>, line: Vec<u8>| {
            replies
                .as_ref()
                .expect("invariant: a call in flight keeps the Client open")
                .send(line)
                .expect("invariant: the sending side reads until this one ends");
        };
        let (mut answered, mut followed) = (0, 0);
        let mut sent = Sent {
            outgoing: 0,
            event_batches: 0,
            events: 0,
            log_lines: 0,
            handler_requests: 0,
            chunks: 0,
        };
        while let Some(received) = receiving.next().await {
            let line = received.text();
            sent.outgoing += 1;
            let start = line.get(..line.len().min(64)).unwrap_or(line);
            if start.contains(r#""method":"$/events""#) {
                sent.event_batches += 1;
                sent.events += carried(line);
            } else if start.contains(r#""method":"$/log""#) {
                sent.log_lines += 1;
            } else if start.contains(r#""method":"plugin_record.handle""#) {
                let push_id = traffic.first_push() + sent.handler_requests;
                reply(
                    &replies,
                    push_and_handled_lines(push_id, sent.handler_requests, &text),
                );
                sent.handler_requests += 1;
            // Only a run that stores bodies looks for their chunks, so the
            // Valgrind targets' Client does what it did before them.
            } else if traffic.bodies > 0 && start.contains(r#""method":"$/chunk""#) {
                sent.chunks += 1;
            } else {
                // Only a run that stores bodies reads its answers, until
                // each body was stored and read.
                if followed < 2 * traffic.bodies {
                    let answer: Value =
                        serde_json::from_str(line).expect("invariant: the engine sends JSON");
                    let id = answer["id"]
                        .as_u64()
                        .and_then(|id| usize::try_from(id).ok());
                    if let Some(next) = id.and_then(|id| body_lines(traffic, id, &answer["result"]))
                    {
                        followed += 1;
                        reply(&replies, next);
                    }
                }
                answered += 1;
                // Each call answered, the Client ends the subscription and
                // closes once it answered: closed first, a WebSocket would
                // drop that answer, encoded all the same.
                if answered == traffic.calls_answered() {
                    reply(&replies, CANCEL_SUBSCRIPTION.as_bytes().to_vec());
                } else if answered > traffic.calls_answered() {
                    replies = None;
                }
            }
        }
        drop(replies);
        sent
    };
    tokio::join!(writing, receive).1
}

/// Runs `traffic` on an engine counting on `metrics` and answers what left it.
pub(crate) fn run(
    traffic: Traffic,
    logs: Logs,
    carriage: Carriage,
    metrics: Metrics,
    plant: Option<Plant>,
    home: &Path,
) -> Sent {
    let identity = Identity {
        product: match carriage {
            Carriage::HttpRpc => Product::Foxhound,
            Carriage::Stdio | Carriage::WebSocket | Carriage::UnixSocket => Product::Collie,
        },
        product_version: ProductVersion::parse("0.0.0").expect("invariant: a literal version"),
        channel: Channel::CratesIo,
    };
    let log_events = LogEvents::new();
    let subscriber = tracing_subscriber::registry().with(log_events.layer());
    let engine = Engine::new(identity, &composition(plant))
        .expect("invariant: one handler each")
        .with_metrics(metrics)
        .with_log_events(log_events);
    tracing::subscriber::with_default(subscriber, || {
        goodfetch_test_support::runtime().block_on(async {
            let dependencies = Dependencies {
                environment: std::collections::BTreeMap::new(),
                keychain: goodfetch_engine::secrets::Keychain::absent(),
                home: Home::new(home.to_owned()),
                clock: Clock::paused(std::time::UNIX_EPOCH),
                entropy: Entropy::seeded(0),
                blocking: BlockingPolicy::Inline,
                run_state_location: RunStateLocation::PerMajor,
                run_state: RunStateOptions::default(),
                politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
            };
            match carriage {
                Carriage::HttpRpc => {
                    let (network, dialer) = transport::in_memory();
                    let (http_network, http_dialer) = transport::in_memory();
                    tokio::join!(
                        serve_http(&engine, network, http_network, dependencies),
                        async move {
                            let sent = http_client(http_dialer, traffic).await;
                            drop(dialer);
                            sent
                        }
                    )
                    .1
                }
                Carriage::UnixSocket => {
                    let lines = request_lines(traffic, logs, carriage);
                    let socket_dir = transport::socket_folder("b3-", "b3.sock")
                        .expect("invariant: OS gives a short temporary socket folder");
                    let socket_path = socket_dir.path().join("b3.sock");
                    let (listener, endpoint) = Network::Os
                        .listen(&socket_path)
                        .expect("invariant: a temporary folder takes a Unix socket");
                    let holds = Holds::new();
                    let client_hold = holds.hold();
                    let sent = tokio::join!(
                        serve_unix(&engine, listener, endpoint.clone(), dependencies, holds),
                        async {
                            // Hold Tokio's paused clock still while waiting on real OS
                            // Unix-socket I/O (docs/testing/injection-and-determinism.md)
                            // so Valgrind slowdown or host load cannot auto-advance
                            // `idle_timeout` or `timeout.hello` early.
                            let (release, released) = std::sync::mpsc::channel::<()>();
                            #[expect(
                                clippy::disallowed_methods,
                                reason = "holding the paused clock still during real OS UDS I/O follows docs/testing/injection-and-determinism.md"
                            )]
                            let clock_hold =
                                tokio::task::spawn_blocking(move || released.recv().is_err());
                            let (sending, receiving) = connect_unix(&endpoint).await;
                            let sent = drive_client(sending, receiving, traffic, &lines).await;
                            drop(release);
                            let _ = clock_hold.await;
                            drop(client_hold);
                            sent
                        }
                    )
                    .1;
                    drop(socket_dir);
                    sent
                }
                Carriage::Stdio | Carriage::WebSocket => {
                    let lines = request_lines(traffic, logs, carriage);
                    let (network, dialer) = transport::in_memory();
                    tokio::join!(
                        serve(&engine, carriage, network, dependencies),
                        client(dialer, carriage, traffic, &lines)
                    )
                    .1
                }
            }
        })
    })
}

/// The Daemon's Succession: it is its major's pick, so it never hands over.
struct Pick;

impl Succession for Pick {
    fn is_pick(&self) -> bool {
        true
    }

    fn begin_handover(&self) -> Box<dyn Send> {
        Box::new(())
    }
}

/// Serves the Client's one Connection on `carriage`: as an Attached engine
/// over stdio, or as an Exposed Daemon at [`ADDRESS`], which stops idle a
/// second after the Client left.
async fn serve(
    engine: &Engine,
    carriage: Carriage,
    network: InMemoryNetwork,
    dependencies: Dependencies,
) {
    let network = Network::InMemory(network);
    match carriage {
        Carriage::Stdio => engine
            .run_attached(network, dependencies)
            .await
            .expect("invariant: the engine got its Connection"),
        Carriage::WebSocket => {
            let address: SocketAddr = ADDRESS.parse().expect("invariant: a literal address");
            let (listener, _) = network
                .listen(Path::new("b3.sock"))
                .expect("invariant: an in-memory listener");
            let options = DaemonOptions {
                token: TOKEN.to_owned(),
                endpoint: DaemonEndpoint::Tcp(address),
                pid: 1,
                idle_timeout: Duration::from_secs(1),
                keep_alive: false,
                holds: Holds::new(),
                succession: Arc::new(Pick),
                drain: Drain {
                    asked: None,
                    grace: Duration::from_secs(1),
                },
                install: None,
                ops: Ops::default(),
                websocket: Some(Authorities::loopback(address).into()),
                accounts: None,
                live_view: None,
                http_listener: None,
            };
            let end = engine.run_daemon(listener, dependencies, options).await;
            assert!(
                matches!(end, DaemonEnd::Idle),
                "the Daemon stopped idle, not {end:?}"
            );
        }
        Carriage::HttpRpc => unreachable!("HTTP RPC uses `serve_http` directly"),
        Carriage::UnixSocket => unreachable!("Unix socket uses `serve_unix` directly"),
    }
}

/// Serves a local Daemon over its OS Unix domain socket (or loopback TCP on
/// Windows), stopping idle once the Client disconnects.
async fn serve_unix(
    engine: &Engine,
    listener: transport::DaemonListener,
    endpoint: DaemonEndpoint,
    dependencies: Dependencies,
    holds: Holds,
) {
    let options = DaemonOptions {
        token: TOKEN.to_owned(),
        endpoint,
        pid: 1,
        idle_timeout: Duration::from_secs(1),
        keep_alive: false,
        holds,
        succession: Arc::new(Pick),
        drain: Drain {
            asked: None,
            grace: Duration::from_secs(1),
        },
        install: None,
        ops: Ops::default(),
        websocket: None,
        accounts: None,
        live_view: None,
        http_listener: None,
    };
    let end = engine.run_daemon(listener, dependencies, options).await;
    assert!(
        matches!(end, DaemonEnd::Idle),
        "the Daemon stopped idle, not {end:?}"
    );
}

/// Serves a Daemon with `http_listener` enabled on `http_network`, stopping
/// idle once the HTTP client finishes and closes.
async fn serve_http(
    engine: &Engine,
    network: InMemoryNetwork,
    http_network: InMemoryNetwork,
    dependencies: Dependencies,
) {
    let address: SocketAddr = ADDRESS.parse().expect("invariant: a literal address");
    let http_address: SocketAddr = HTTP_ADDRESS.parse().expect("invariant: a literal address");
    let (listener, _) = Network::InMemory(network)
        .listen(Path::new("b3.sock"))
        .expect("invariant: an in-memory listener");
    let (http_listener, _) = Network::InMemory(http_network)
        .listen(Path::new("b3-http.sock"))
        .expect("invariant: an in-memory HTTP listener");
    let options = DaemonOptions {
        token: TOKEN.to_owned(),
        endpoint: DaemonEndpoint::Tcp(address),
        pid: 1,
        idle_timeout: Duration::from_secs(1),
        keep_alive: false,
        holds: Holds::new(),
        succession: Arc::new(Pick),
        drain: Drain {
            asked: None,
            grace: Duration::from_secs(1),
        },
        install: None,
        ops: Ops::default(),
        websocket: None,
        accounts: None,
        live_view: None,
        http_listener: Some(HttpListenerOptions {
            listener: http_listener,
            bound: http_address,
            token: secrecy::SecretString::from(TOKEN.to_owned()),
            exposure: Exposure {
                authorities: Authorities::loopback(http_address),
                termination: Termination::Plain,
            },
        }),
    };
    let end = engine.run_daemon(listener, dependencies, options).await;
    assert!(
        matches!(end, DaemonEnd::Idle),
        "the Daemon stopped idle, not {end:?}"
    );
}
