//! Shared in-memory engine, peer link, and guard harnesses for Browser host
//! unit tests.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::runs::{EndedBy, Ending, RunParts, Start, Started};
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, Connection, Network};
use goodfetch_engine::{
    Answered, CallContext, CallError, Channel, Composition, Dependencies, Engine, Guard, Handler,
    Identity, wire,
};
use goodfetch_protocol::catalog::{Operation, OperationKind, Product};
use goodfetch_protocol::connection::{CANCEL, ProductVersion};
use goodfetch_protocol::governor::{
    AllowanceSource, Concurrency, CpuReading, GovernorLevel, KindConcurrency, MemoryReading,
    PressureSource, SystemInfo,
};
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::route::ROUTE_HANDLE;
use goodfetch_protocol::run::{RUN_START, RunId, RunKind, Tags};
use goodfetch_test_support::TestEnv;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::mpsc;

use crate::sync::Mutex as StdMutex;

use super::super::calls::{EnqueuedCall, Outbound, TransportGeneration};
use super::super::offline::HostKind;
use super::super::reader::LinkReader;
use super::super::{BrowserHostLink, RemoteSessions};

impl BrowserHostLink {
    /// Test convenience wrapper for [`Self::enqueue_call_for_generation`] with
    /// no generation pin or caller form override.
    pub(super) fn enqueue_call(
        self: &Arc<Self>,
        method: &'static str,
        params: Value,
        with_trace: bool,
        handler: Option<(RequestId, goodfetch_engine::client::Client)>,
        streaming: bool,
    ) -> Result<EnqueuedCall, CallError> {
        self.enqueue_call_for_generation(method, params, with_trace, handler, streaming, None, None)
    }
}

/// Runs `body` inside an in-process Engine call with a live Run and `CallContext`.
pub(super) fn run_with_context<F, Fut>(body: F)
where
    F: FnOnce(RunParts, CallContext) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    run_with_cancellable_context(false, |run, context, _cancel, _resume_reads| {
        body(run, context)
    });
}

pub(super) async fn drive_unit_test_client(
    dialer: transport::InMemoryDialer,
    op_name: &'static str,
    streaming: bool,
    trigger_cancel: Arc<tokio::sync::Notify>,
    resume_reads: Arc<tokio::sync::Notify>,
) {
    let (reader, mut writer) = dialer.connect().await.unwrap().split();
    let mut lines = BufReader::new(reader).lines();
    let send = async |writer: &mut transport::ConnectionWriter, msg: Value| {
        let mut bytes = serde_json::to_vec(&msg).unwrap();
        bytes.push(b'\n');
        writer.write_all(&bytes).await.unwrap();
        writer.flush().await.unwrap();
    };
    send(
        &mut writer,
        json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "hello",
            "params": {
                "protocol_version": goodfetch_protocol::catalog::PROTOCOL_VERSION.to_string(),
                "surface": "rust",
                "needs": "collie",
                "product_version": "1.4.0",
            }
        }),
    )
    .await;
    let _ = lines.next_line().await.unwrap().unwrap();
    send(
        &mut writer,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": op_name,
            "params": {}
        }),
    )
    .await;
    let reply = if streaming {
        trigger_cancel.notified().await;
        send(
            &mut writer,
            json!({
                "jsonrpc": "2.0",
                "method": CANCEL,
                "params": { "id": 1 }
            }),
        )
        .await;
        resume_reads.notified().await;
        loop {
            let line = lines.next_line().await.unwrap().unwrap();
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg["id"] == json!(1) {
                break msg;
            }
        }
    } else {
        let mut cancel_sent = false;
        loop {
            let next_line = tokio::select! {
                biased;
                () = trigger_cancel.notified(), if !cancel_sent => {
                    cancel_sent = true;
                    send(
                        &mut writer,
                        json!({
                            "jsonrpc": "2.0",
                            "method": CANCEL,
                            "params": { "id": 1 }
                        }),
                    )
                    .await;
                    continue;
                }
                line = lines.next_line() => line.unwrap().unwrap(),
            };
            let msg: Value = serde_json::from_str(&next_line).unwrap();
            if msg.get("method").is_none() && msg["id"] == json!(1) {
                break msg;
            }
            if msg["method"] == json!(ROUTE_HANDLE.name)
                && msg["params"]["auto_reply"] == json!(true)
            {
                send(
                    &mut writer,
                    json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": {}
                    }),
                )
                .await;
            }
        }
    };
    assert_eq!(reply["error"], Value::Null, "test op failed: {reply}");
    writer.shutdown().await.unwrap();
}

pub(super) async fn start_unit_test_run(context: &CallContext) -> Result<RunParts, CallError> {
    start_unit_test_run_with_tags(context, "bh-unit-run", Tags::default()).await
}

pub(super) async fn start_unit_test_run_with_tags(
    context: &CallContext,
    run_id: &str,
    tags: Tags,
) -> Result<RunParts, CallError> {
    let run_id = RunId::parse(run_id).expect("invariant: run id");
    let started = context
        .runs()
        .start(Start {
            run_id: Some(run_id),
            tags,
            kind: RunKind::Collie,
            needs: Product::Collie,
            inputs: BTreeMap::new(),
            ended_by: EndedBy::Driver,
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
        .map_err(goodfetch_engine::run::start_error)?;
    let Started::New(run) = started else {
        panic!("expected new run");
    };
    Ok(run)
}

pub(super) fn unit_test_engine(extra: goodfetch_engine::Contribution) -> Engine {
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(extra);
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("1.4.0").expect("invariant: version"),
        channel: Channel::CratesIo,
    };
    Engine::new(identity, &composition)
        .expect("invariant: composition")
        .with_metrics(Metrics::none())
}

#[expect(
    clippy::disallowed_methods,
    reason = "unit tests run on the paused test Clock and seeded Entropy (ADR 0059)"
)]
pub(super) fn unit_test_deps(env: &TestEnv) -> Dependencies {
    Dependencies {
        environment: BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(env.home().to_owned()),
        clock: Clock::paused(env.start_time()),
        entropy: Entropy::seeded(env.seed()),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    }
}

/// Runs `body` inside a cancellable, settling-guard in-process Engine call
/// so unit tests can trigger `$/cancel` on `context` (and optionally stall
/// the Client reader until `resume_reads` fires) under `CancelMode::Settle`.
pub(super) fn run_with_cancellable_context<F, Fut>(streaming: bool, body: F)
where
    F: FnOnce(RunParts, CallContext, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) -> Fut
        + Send
        + Sync
        + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    const TEST_OP: Operation = Operation {
        name: "test.browser_host_unit",
        description: "In-process unit test operation for BrowserHostLink internals.",
        cancellable: true,
        ..RUN_START
    };
    const TEST_STREAM_OP: Operation = Operation {
        name: "test.browser_host_stream_unit",
        description: "In-process streaming unit test operation for BrowserHostLink internals.",
        kind: OperationKind::Event,
        cancellable: true,
        ..RUN_START
    };
    let op = if streaming { &TEST_STREAM_OP } else { &TEST_OP };
    let env = TestEnv::new();
    let trigger_cancel = Arc::new(tokio::sync::Notify::new());
    let resume_reads = Arc::new(tokio::sync::Notify::new());
    let body = Arc::new(StdMutex::new(Some(body)));
    let cancel_for_guard = Arc::clone(&trigger_cancel);
    let resume_for_guard = Arc::clone(&resume_reads);
    let guard: Guard = Arc::new(move |operation, _params, _read, context| {
        if operation.name != op.name {
            return None;
        }
        let body = Arc::clone(&body);
        let cancel = Arc::clone(&cancel_for_guard);
        let resume = Arc::clone(&resume_for_guard);
        let context = context.clone();
        Some(Box::pin(async move {
            let run = start_unit_test_run(&context).await?;
            let run_end = run.end.clone();
            let f = body
                .lock()
                .take()
                .expect("invariant: unit test body runs once");
            f(run, context.clone(), cancel, resume).await;
            run_end.end(Ending::Finished(Vec::new())).await;
            Answered::encode(&context, &json!({}))
        }))
    });
    let handler = if streaming {
        Handler::new(op, |_params: Value, _context: CallContext| async {
            Ok(json!({}))
        })
        .streaming()
    } else {
        Handler::new(op, |_params: Value, _context: CallContext| async {
            Ok(json!({}))
        })
    };
    let engine = unit_test_engine(
        goodfetch_engine::Contribution::new("test")
            .with_handler(handler)
            .guarded_settling_cancellation(&guard),
    );

    goodfetch_test_support::runtime().block_on(async {
        let deps = unit_test_deps(&env);
        let (network, dialer) = transport::in_memory();
        let (served, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            drive_unit_test_client(dialer, op.name, streaming, trigger_cancel, resume_reads)
        );
        served.unwrap();
    });
}

pub(super) fn test_link(
    kind: HostKind,
    run: &RunParts,
    context: &CallContext,
) -> (Arc<RemoteSessions>, Arc<BrowserHostLink>) {
    let remote = Arc::new(RemoteSessions::default());
    let link = BrowserHostLink::construct(
        1,
        kind,
        run,
        Map::new(),
        context.events().clone(),
        context.engine().clone(),
        Arc::downgrade(&remote),
        None,
    );
    (remote, link)
}

pub(super) fn test_link_with_channel(
    run: &RunParts,
    context: &CallContext,
    capacity: usize,
) -> (
    Arc<RemoteSessions>,
    Arc<BrowserHostLink>,
    mpsc::Sender<Outbound>,
    mpsc::Receiver<Outbound>,
) {
    let (remote, link) = test_link(HostKind::Hosted, run, context);
    let (outgoing, outgoing_rx) = mpsc::channel::<Outbound>(capacity);
    let (generation, _) = link
        .calls
        .lock()
        .attach_transport(outgoing.clone(), link.shutdown.child_token());
    let _ = link.mark_generation_ready(generation);
    (remote, link, outgoing, outgoing_rx)
}

pub(super) async fn test_link_with_in_memory_peer(
    kind: HostKind,
    run: &RunParts,
    context: &CallContext,
) -> (Arc<RemoteSessions>, Arc<BrowserHostLink>, Connection) {
    let (remote, link) = test_link(kind, run, context);
    let (peer_conn, link_conn) = in_memory_pair().await;
    if let (Some(generation), _) = link.attach_connection(link_conn, Arc::clone(&remote)) {
        let _ = link.mark_generation_ready(generation);
    }
    (remote, link, peer_conn)
}

pub(super) async fn in_memory_pair() -> (Connection, Connection) {
    let (net, dialer) = transport::in_memory();
    let (mut listener, _) = Network::InMemory(net)
        .listen_at("127.0.0.1:0".parse().expect("invariant: loopback addr"))
        .await
        .expect("invariant: in-memory listener");
    let (peer_conn, link_conn) = tokio::join!(dialer.connect(), listener.accept());
    (
        peer_conn.expect("invariant: peer conn"),
        link_conn.expect("invariant: link conn"),
    )
}

pub(super) fn test_link_reader(
    link: &Arc<BrowserHostLink>,
    remote: &Arc<RemoteSessions>,
    generation: TransportGeneration,
    outgoing: mpsc::Sender<Outbound>,
) -> LinkReader {
    LinkReader {
        link_id: link.link_id,
        generation,
        run_identity: link.run_identity.clone(),
        calls: Arc::clone(&link.calls),
        reverse_cancels: Arc::clone(&link.reverse_cancels),
        outgoing,
        remote: Arc::clone(remote),
        link: Arc::downgrade(link),
        link_shutdown: link.shutdown.clone(),
        tasks: link.owner.clone(),
        run_trace: link.run_trace.clone(),
        known_certificates: link.known_certificates.clone(),
        audit: link.audit.clone(),
        warnings: link.warnings.clone(),
        engine: link.engine.clone(),
        clock: link.clock,
    }
}

pub(super) fn route_handle_frame(req_id: i64, remote_call_id: i64, auto_reply: bool) -> Vec<u8> {
    wire::request_line(
        &RequestId::Number(req_id),
        ROUTE_HANDLE.name,
        &json!({ "id": remote_call_id, "auto_reply": auto_reply }),
    )
    .expect("encode route.handle")
}

pub(super) fn register_two_generation_handler_calls(
    link: &BrowserHostLink,
    context: &CallContext,
) -> (TransportGeneration, TransportGeneration) {
    let gen1 = TransportGeneration(1);
    let gen2 = TransportGeneration(2);
    let mut calls = link.calls.lock();
    calls.handler_calls.insert(
        RequestId::Number(101),
        (gen1, RequestId::Number(101), context.client().clone()),
    );
    calls.handler_calls.insert(
        RequestId::Number(102),
        (gen2, RequestId::Number(102), context.client().clone()),
    );
    (gen1, gen2)
}

pub(super) fn pressure_system_info(browser_page_target: u32) -> SystemInfo {
    let kind = |target| KindConcurrency {
        floor: 1,
        ceiling: 8,
        target,
        in_use: 0,
    };
    SystemInfo {
        level: GovernorLevel::Pressure,
        pressure_source: Some(PressureSource::Memory),
        last_resort: false,
        memory: MemoryReading {
            allowance: 4_294_967_296,
            allowance_source: AllowanceSource::Physical,
            used: 3_800_000_000,
            browsers: 2_000_000_000,
            host: GovernorLevel::Pressure,
        },
        cpu: CpuReading {
            parallelism: 4,
            busy: 20,
            tokio_busy: 15,
        },
        concurrency: Concurrency {
            http: kind(4),
            browser_page: kind(browser_page_target),
            model_call: kind(4),
        },
    }
}

pub(super) async fn capture_remote_run_start(
    host_link: &Arc<BrowserHostLink>,
    peer: Connection,
) -> Value {
    let (peer_reader, mut peer_writer) = peer.split();
    let mut peer_lines = BufReader::new(peer_reader).lines();
    let start_fut = host_link.start_remote_run(TransportGeneration(1));
    let peer_fut = async {
        let line = peer_lines
            .next_line()
            .await
            .expect("read run.start")
            .expect("run.start line");
        let msg: Value = serde_json::from_str(&line).expect("json");
        let mut reply = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": msg["id"],
            "result": {}
        }))
        .expect("encode reply");
        reply.push(b'\n');
        peer_writer.write_all(&reply).await.expect("write reply");
        peer_writer.flush().await.expect("flush reply");
        msg
    };
    let (started, req) = tokio::join!(start_fut, peer_fut);
    started.expect("start_remote_run succeeds");
    req
}

pub(super) type PeerSlot = Arc<StdMutex<Option<(Arc<BrowserHostLink>, Connection)>>>;
pub(super) type RunEndSlot = Arc<StdMutex<Option<goodfetch_engine::runs::RunEnd>>>;

pub(super) async fn drive_guard_file_goto_client(
    dialer: transport::InMemoryDialer,
    setup_op: &str,
    hello_params: Value,
    peer_holder: &PeerSlot,
    run_end_holder: &RunEndSlot,
    label: &str,
) {
    let (reader, mut writer) = dialer.connect().await.unwrap().split();
    let mut lines = BufReader::new(reader).lines();
    let mut rpc = async |id: i64, method: &str, params: Value| -> Value {
        let mut bytes = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .unwrap();
        bytes.push(b'\n');
        writer.write_all(&bytes).await.unwrap();
        writer.flush().await.unwrap();
        let line = lines.next_line().await.unwrap().unwrap();
        serde_json::from_str(&line).unwrap()
    };
    let hello = rpc(0, "hello", hello_params).await;
    assert!(hello.get("result").is_some(), "{label}: hello={hello}");
    let setup = rpc(1, setup_op, json!({})).await;
    assert!(setup.get("result").is_some(), "{label}: setup={setup}");

    let goto = tokio::time::timeout(
        Duration::from_secs(2),
        rpc(
            2,
            goodfetch_protocol::page::PAGE_GOTO.name,
            json!({ "page_id": "bh-page-1", "url": "file:///etc/passwd" }),
        ),
    )
    .await
    .unwrap_or_else(|_| {
        panic!("{label}: guard forwarded file: goto to peer instead of refusing immediately")
    });
    assert_eq!(
        goto["error"]["data"]["code"],
        json!("egress_refused"),
        "{label}: expected egress_refused, got {goto}"
    );
    assert_eq!(
        goto["error"]["data"]["rule"],
        json!("scheme"),
        "{label}: expected rule=scheme, got {goto}"
    );

    // Shut down link and prove zero bytes were sent to the Browser host peer.
    let (link, peer_conn) = peer_holder.lock().take().expect("peer");
    link.shutdown().await;
    let (mut peer_reader, _peer_writer) = peer_conn.split();
    let mut written = Vec::new();
    peer_reader
        .read_to_end(&mut written)
        .await
        .expect("read peer");
    assert!(
        written.is_empty(),
        "{label}: refused page.goto must not send over link, got: {}",
        String::from_utf8_lossy(&written)
    );

    if let Some(run_end) = run_end_holder.lock().take() {
        run_end.end(Ending::Finished(Vec::new())).await;
    }
    writer.shutdown().await.unwrap();
}

pub(super) fn assert_guard_refuses_file_goto_without_wire_send(
    hello_params: Value,
    tags: Tags,
    label: &str,
) {
    static SETUP_OP: Operation = Operation {
        name: "test.bh_guard_setup",
        description: "Sets up a remote page on RemoteSessions for guard unit testing.",
        cancellable: false,
        ..RUN_START
    };
    let env = TestEnv::new();
    let remote = Arc::new(RemoteSessions::default());
    let remote_for_setup = Arc::clone(&remote);
    let peer_holder: PeerSlot = Arc::new(StdMutex::new(None));
    let peer_for_setup = Arc::clone(&peer_holder);
    let run_end_holder: RunEndSlot = Arc::new(StdMutex::new(None));
    let run_end_for_setup = Arc::clone(&run_end_holder);

    let setup_handler = Handler::new(&SETUP_OP, move |_params: Value, context: CallContext| {
        let remote = Arc::clone(&remote_for_setup);
        let peer_holder = Arc::clone(&peer_for_setup);
        let run_end_holder = Arc::clone(&run_end_for_setup);
        let tags = tags.clone();
        async move {
            let run = start_unit_test_run_with_tags(&context, "bh-guard-run", tags).await?;
            let link = BrowserHostLink::construct(
                1,
                HostKind::Hosted,
                &run,
                Map::new(),
                context.events().clone(),
                context.engine().clone(),
                Arc::downgrade(&remote),
                None,
            );
            let (peer_conn, link_conn) = in_memory_pair().await;
            if let (Some(generation), _) = link.attach_connection(link_conn, Arc::clone(&remote)) {
                let _ = link.mark_generation_ready(generation);
            }
            remote.lock_state().pages.insert(
                PageId("bh-page-1".to_owned()),
                (Arc::clone(&link), PageId("remote-page-1".to_owned())),
            );
            *peer_holder.lock() = Some((link, peer_conn));
            *run_end_holder.lock() = Some(run.end);
            Ok(json!({}))
        }
    });
    let dummy_goto = Handler::new::<Value, Value, _, _>(
        &goodfetch_protocol::page::PAGE_GOTO,
        |_params: Value, _context: CallContext| async {
            panic!("guard must handle remote page.goto without falling through")
        },
    );
    let guard = remote.guard();
    let engine = unit_test_engine(
        goodfetch_engine::Contribution::new("test")
            .with_handler(setup_handler)
            .with_handler(dummy_goto)
            .guarded_settling_cancellation(&guard),
    );

    goodfetch_test_support::runtime().block_on(async {
        let deps = unit_test_deps(&env);
        let (network, dialer) = transport::in_memory();
        let (served, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            drive_guard_file_goto_client(
                dialer,
                SETUP_OP.name,
                hello_params,
                &peer_holder,
                &run_end_holder,
                label,
            )
        );
        served.unwrap();
    });
}
