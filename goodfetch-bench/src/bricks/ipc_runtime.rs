//! Layer 1 `ipc-runtime` atomic microbenchmark brick family (#4166):
//! real `goodfetch-engine` JSON-RPC dispatch over stdio/in-memory pipe,
//! loopback WebSocket bridged into `Engine`, Rust `Linked` in-process engine
//! dispatch, real `goodfetch-engine::framing::{Framer, decode}` on small and
//! large payloads, Tokio blocking pool hand-off queued-before-start depth,
//! and real `goodfetch-engine::run_state::RunState` single-owner actor
//! contention across 8 concurrent callers.
#![expect(
    clippy::disallowed_types,
    reason = "goodfetch-bench IPC WebSocket loopback binds 127.0.0.1:0 and tracks blocking queue depth with atomics outside loom scope (ADR 0060)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench IPC bricks configure temporary Goodfetch homes and RunState SQLite files synchronously (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::framing::{Frame, Framer, MAX_MESSAGE_BYTES, decode};
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::{Durability, RunState, RunStateOptions, RunStateTables};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Channel, Composition, Dependencies, Engine, Identity};
use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::jsonrpc::{Request, RequestId, Version};
use goodfetch_test_support::CountingVfs;
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::bricks::{BrickRunOptions, BrickSpec, build_runtime};
use crate::schema::{CountingVfsMetrics, MicroError, WorkerOutput};
use crate::telemetry::{TokioMetricsSnapshot, snapshot_counted_work, unmeasured_counted_work};
use crate::types::Metric;
use crate::workloads::generate_dev_html_specimen;

const ENGINE_BENCH_TARGET: &str = "goodfetch-engine/benches/instructions";
const ENGINE_COUNTS_TARGET: &str = "goodfetch-engine/examples/counts-engine";

const ACTOR_TABLES: RunStateTables = RunStateTables {
    name: "bench_ipc_actor",
    statements: &["CREATE TABLE IF NOT EXISTS actor_events (
            seq INTEGER NOT NULL PRIMARY KEY,
            caller INTEGER NOT NULL
        ) STRICT"],
};

/// Registered `ipc-runtime` atomic brick cases.
pub const BRICKS: [BrickSpec; 7] = [
    BrickSpec {
        family: "ipc-runtime",
        case: "transport-stdio",
        description: "Real goodfetch-engine Attached newline-delimited JSON-RPC dispatch over stream pipe",
        unit_label: "messages",
        default_scale: 1_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(ENGINE_COUNTS_TARGET),
        run: run_transport_stdio,
    },
    BrickSpec {
        family: "ipc-runtime",
        case: "transport-websocket",
        description: "Real goodfetch-engine JSON-RPC round-trips over loopback WebSocket (tokio-tungstenite)",
        unit_label: "messages",
        default_scale: 400,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(ENGINE_COUNTS_TARGET),
        run: run_transport_websocket,
    },
    BrickSpec {
        family: "ipc-runtime",
        case: "transport-linked",
        description: "Real goodfetch-engine in-process Linked dispatch (Engine::run_attached on Network::InMemory)",
        unit_label: "messages",
        default_scale: 1_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(ENGINE_BENCH_TARGET),
        run: run_transport_linked,
    },
    BrickSpec {
        family: "ipc-runtime",
        case: "framing-small",
        description: "Real goodfetch-engine::framing Framer + decode on small (~128 B) JSON-RPC control lines",
        unit_label: "messages",
        default_scale: 10_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(ENGINE_BENCH_TARGET),
        run: run_framing_small,
    },
    BrickSpec {
        family: "ipc-runtime",
        case: "framing-large",
        description: "Real goodfetch-engine::framing Framer + decode on large (~64 KiB) extracted page lines",
        unit_label: "messages",
        default_scale: 200,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(ENGINE_BENCH_TARGET),
        run: run_framing_large,
    },
    BrickSpec {
        family: "ipc-runtime",
        case: "tokio-pool-handoff",
        description: "Tokio async worker to blocking pool hand-off latency and queued-before-start depth",
        unit_label: "handoffs",
        default_scale: 512,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(ENGINE_BENCH_TARGET),
        run: run_tokio_pool_handoff,
    },
    BrickSpec {
        family: "ipc-runtime",
        case: "run-state-actor",
        description: "Real goodfetch-engine::run_state::RunState single-owner actor contention across 8 concurrent callers",
        unit_label: "round_trips",
        default_scale: 512,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(ENGINE_BENCH_TARGET),
        run: run_state_actor,
    },
];

fn build_engine(brick: &str) -> Result<Engine, MicroError> {
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default().with(goodfetch_engine::contribution());
    Engine::new(identity, &composition).map_err(|err| MicroError::WorkerFailed {
        brick: brick.to_owned(),
        detail: format!("Engine::new failed: {err}"),
    })
}

fn engine_dependencies(home: &std::path::Path, blocking: BlockingPolicy) -> Dependencies {
    Dependencies {
        environment: BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(home.to_owned()),
        clock: Clock::paused(UNIX_EPOCH),
        entropy: Entropy::seeded(0),
        blocking,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: PolitenessOptions::default(),
    }
}

/// The `hello` a benchmark opens its engine connection with, for the Collie
/// Product, without the line end a stream transport adds.
pub(crate) fn hello_json_line() -> String {
    json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "hello",
        "params": {
            "protocol_version": PROTOCOL_VERSION.to_string(),
            "surface": "rust",
            "needs": "collie",
            "product_version": "0.0.0",
        }
    })
    .to_string()
}

async fn drive_pipe_client(
    dialer: transport::InMemoryDialer,
    brick_ref: &str,
    messages: u64,
    pipelined: bool,
) -> Result<(u64, u64), MicroError> {
    let (reader, mut writer) = dialer
        .connect()
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: brick_ref.to_owned(),
            detail: format!("dialing engine failed: {err}"),
        })?
        .split();
    let mut lines = BufReader::new(reader).lines();
    let hello = format!("{}\n", hello_json_line());
    writer
        .write_all(hello.as_bytes())
        .await
        .map_err(|source| MicroError::Io {
            context: format!("{brick_ref}: sending hello"),
            source,
        })?;
    let _hello_reply = lines
        .next_line()
        .await
        .map_err(|source| MicroError::Io {
            context: format!("{brick_ref}: reading hello reply"),
            source,
        })?
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: brick_ref.to_owned(),
            detail: "engine closed before hello reply".to_owned(),
        })?;

    if pipelined {
        let send_task = async {
            let mut batch = Vec::with_capacity(usize::try_from(messages).unwrap_or(64) * 64);
            for id in 1..=messages {
                batch.extend_from_slice(
                    format!(
                        r#"{{"jsonrpc":"2.0","id":{id},"method":"engine.info","params":{{}}}}"#
                    )
                    .as_bytes(),
                );
                batch.push(b'\n');
            }
            writer.write_all(&batch).await?;
            writer.shutdown().await?;
            Ok::<(), std::io::Error>(())
        };
        let recv_task = async {
            let mut count = 0u64;
            let mut byte_sum = 0u64;
            while let Some(line) = lines.next_line().await? {
                byte_sum = byte_sum.saturating_add(line.len() as u64);
                count = count.saturating_add(1);
            }
            Ok::<(u64, u64), std::io::Error>((count, byte_sum))
        };
        let (sent, got) = tokio::join!(send_task, recv_task);
        sent.map_err(|source| MicroError::Io {
            context: format!("{brick_ref}: sending pipelined engine.info"),
            source,
        })?;
        return got.map_err(|source| MicroError::Io {
            context: format!("{brick_ref}: reading pipelined replies"),
            source,
        });
    }

    let mut received = 0u64;
    let mut bytes = 0u64;
    for id in 1..=messages {
        let line = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"engine.info\",\"params\":{{}}}}\n"
        );
        writer
            .write_all(line.as_bytes())
            .await
            .map_err(|source| MicroError::Io {
                context: format!("{brick_ref}: sending request {id}"),
                source,
            })?;
        let reply = lines
            .next_line()
            .await
            .map_err(|source| MicroError::Io {
                context: format!("{brick_ref}: reading reply {id}"),
                source,
            })?
            .ok_or_else(|| MicroError::WorkerFailed {
                brick: brick_ref.to_owned(),
                detail: format!("engine closed before reply {id}"),
            })?;
        bytes = bytes.saturating_add(reply.len() as u64);
        received = received.saturating_add(1);
    }
    let _ = writer.shutdown().await;
    Ok((received, bytes))
}

fn run_engine_pipe_transport(
    case: &str,
    transport_label: &str,
    blocking: BlockingPolicy,
    messages: u64,
    pipelined: bool,
) -> Result<WorkerOutput, MicroError> {
    let brick = format!("ipc-runtime/{case}");
    let home = TempDir::new().map_err(|source| MicroError::Io {
        context: format!("creating temp home for {brick}"),
        source,
    })?;
    let engine = build_engine(&brick)?;
    let runtime = build_runtime(&brick, 2, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let (replies, total_bytes) = runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let deps = engine_dependencies(home.path(), blocking);
        let (served, res) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            drive_pipe_client(dialer, &brick, messages, pipelined)
        );
        served.map_err(|err| MicroError::WorkerFailed {
            brick: brick.clone(),
            detail: format!("Engine::run_attached failed: {err}"),
        })?;
        res
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("transport".to_owned(), serde_json::json!(transport_label));
    extra.insert("pipelined".to_owned(), serde_json::json!(pipelined));
    extra.insert("reply_bytes".to_owned(), serde_json::json!(total_bytes));

    Ok(WorkerOutput {
        family: "ipc-runtime".to_owned(),
        case: case.to_owned(),
        units_completed: replies,
        unit_label: "messages".to_owned(),
        counted_work: unmeasured_counted_work(),
        counting_vfs: Metric::NotApplicable,
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn run_transport_stdio(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let messages = options.scale(100, 1_000);
    run_engine_pipe_transport(
        "transport-stdio",
        "stdio_attached_engine",
        BlockingPolicy::Threads,
        messages,
        false,
    )
}

fn run_transport_linked(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let messages = options.scale(200, 1_000);
    run_engine_pipe_transport(
        "transport-linked",
        "linked_in_process_engine",
        BlockingPolicy::Inline,
        messages,
        true,
    )
}

async fn drive_websocket_client(
    addr: std::net::SocketAddr,
    messages: u64,
) -> Result<(u64, u64), MicroError> {
    let tcp = TcpStream::connect(addr)
        .await
        .map_err(|source| MicroError::Io {
            context: "connecting loopback WebSocket client".to_owned(),
            source,
        })?;
    let _ = tcp.set_nodelay(true);
    let url = format!("ws://{addr}/rpc");
    let (ws, _) = tokio_tungstenite::client_async(url, tcp)
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: "ipc-runtime/transport-websocket".to_owned(),
            detail: format!("WebSocket handshake failed: {err}"),
        })?;
    let (mut ws_tx, mut ws_rx) = ws.split();

    ws_tx
        .send(WsMessage::Text(hello_json_line().into()))
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: "ipc-runtime/transport-websocket".to_owned(),
            detail: format!("sending WebSocket hello failed: {err}"),
        })?;
    let _ = ws_rx.next().await;

    let mut received = 0u64;
    let mut bytes = 0u64;
    for id in 1..=messages {
        let req = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"engine.info","params":{{}}}}"#);
        ws_tx
            .send(WsMessage::Text(req.into()))
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "ipc-runtime/transport-websocket".to_owned(),
                detail: format!("sending WebSocket frame {id} failed: {err}"),
            })?;
        let Some(Ok(WsMessage::Text(reply))) = ws_rx.next().await else {
            return Err(MicroError::WorkerFailed {
                brick: "ipc-runtime/transport-websocket".to_owned(),
                detail: format!("missing WebSocket reply {id}"),
            });
        };
        bytes = bytes.saturating_add(reply.len() as u64);
        received = received.saturating_add(1);
    }
    let _ = ws_tx.send(WsMessage::Close(None)).await;
    Ok((received, bytes))
}

fn run_transport_websocket(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let messages = options.scale(48, 400);
    let home = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp home for ipc-runtime/transport-websocket".to_owned(),
        source,
    })?;
    let engine = build_engine("ipc-runtime/transport-websocket")?;
    let runtime = build_runtime("ipc-runtime/transport-websocket", 2, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let (replies, total_bytes) = runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let deps = engine_dependencies(home.path(), BlockingPolicy::Inline);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|source| MicroError::Io {
                context: "binding loopback WebSocket listener".to_owned(),
                source,
            })?;
        let addr = listener.local_addr().map_err(|source| MicroError::Io {
            context: "reading loopback WebSocket addr".to_owned(),
            source,
        })?;
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

        let bridge_task = tokio::spawn(async move {
            tokio::select! {
                _ = &mut stop_rx => {}
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { return; };
                    let _ = stream.set_nodelay(true);
                    let Ok(ws) = tokio_tungstenite::accept_async(stream).await else { return; };
                    let Ok(conn) = dialer.connect().await else { return; };
                    let (mut ws_tx, mut ws_rx) = ws.split();
                    let (eng_reader, mut eng_writer) = conn.split();
                    let mut eng_lines = BufReader::new(eng_reader).lines();

                    while let Some(Ok(frame)) = ws_rx.next().await {
                        let text = match frame {
                            WsMessage::Text(t) => t,
                            WsMessage::Close(_) => break,
                            _ => continue,
                        };
                        if eng_writer.write_all(text.as_bytes()).await.is_err()
                            || eng_writer.write_all(b"\n").await.is_err()
                        {
                            break;
                        }
                        if let Ok(Some(reply_line)) = eng_lines.next_line().await {
                            if ws_tx.send(WsMessage::Text(reply_line.into())).await.is_err() {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                    let _ = eng_writer.shutdown().await;
                }
            }
        });

        let client_task = async {
            let res = drive_websocket_client(addr, messages).await;
            let _ = stop_tx.send(());
            let _ = bridge_task.await;
            res
        };

        let (served, res) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            client_task
        );
        served.map_err(|err| MicroError::WorkerFailed {
            brick: "ipc-runtime/transport-websocket".to_owned(),
            detail: format!("Engine::run_attached failed: {err}"),
        })?;
        res
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert(
        "transport".to_owned(),
        serde_json::json!("websocket_engine"),
    );
    extra.insert("reply_bytes".to_owned(), serde_json::json!(total_bytes));

    Ok(WorkerOutput {
        family: "ipc-runtime".to_owned(),
        case: "transport-websocket".to_owned(),
        units_completed: replies,
        unit_label: "messages".to_owned(),
        counted_work: unmeasured_counted_work(),
        counting_vfs: Metric::NotApplicable,
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn run_framing_payload(
    case: &str,
    messages: u64,
    payload: serde_json::Value,
) -> Result<WorkerOutput, MicroError> {
    let brick = format!("ipc-runtime/{case}");
    let request = Request {
        jsonrpc: Version,
        id: RequestId::Number(1),
        method: "engine.info".to_owned(),
        params: Some(payload),
    };
    let mut encoded = serde_json::to_vec(&request).map_err(|source| MicroError::Json {
        context: format!("encoding sample frame for {brick}"),
        source,
    })?;
    encoded.push(b'\n');

    let mut framer = Framer::new(MAX_MESSAGE_BYTES);
    let mut parsed_batch = Vec::with_capacity(1);
    let mut decoded_count = 0u64;
    let mut total_bytes = 0u64;

    for _ in 0..messages {
        parsed_batch.clear();
        framer.feed(&encoded, &mut parsed_batch);
        for frame in parsed_batch.drain(..) {
            match frame {
                Frame::Line(line) => {
                    let line_len = line.len() as u64;
                    let msg = decode(line).map_err(|err| MicroError::WorkerFailed {
                        brick: brick.clone(),
                        detail: format!("goodfetch_engine::framing::decode failed: {err}"),
                    })?;
                    std::hint::black_box(&msg);
                    total_bytes = total_bytes.saturating_add(line_len);
                    decoded_count = decoded_count.saturating_add(1);
                }
                Frame::TooLarge => {
                    return Err(MicroError::WorkerFailed {
                        brick,
                        detail: "frame exceeded MAX_MESSAGE_BYTES".to_owned(),
                    });
                }
            }
        }
    }

    let mut extra = BTreeMap::new();
    extra.insert("frame_bytes".to_owned(), serde_json::json!(encoded.len()));
    extra.insert("total_bytes".to_owned(), serde_json::json!(total_bytes));

    Ok(WorkerOutput {
        family: "ipc-runtime".to_owned(),
        case: case.to_owned(),
        units_completed: decoded_count,
        unit_label: "messages".to_owned(),
        counted_work: unmeasured_counted_work(),
        counting_vfs: Metric::NotApplicable,
        tokio_runtime: None,
        extra,
    })
}

fn run_framing_small(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let messages = options.scale(1_000, 10_000);
    run_framing_payload(
        "framing-small",
        messages,
        json!({ "status": "ok", "seq": 42, "surface": "rust" }),
    )
}

fn run_framing_large(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let messages = options.scale(24, 200);
    let html = generate_dev_html_specimen("ipc-runtime", "framing-large", 160, true);
    run_framing_payload(
        "framing-large",
        messages,
        json!({ "html": html, "status": 200 }),
    )
}

fn run_tokio_pool_handoff(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let handoffs = options.scale(64, 512);
    let max_concurrent: usize = 16;
    let runtime = build_runtime("ipc-runtime/tokio-pool-handoff", 2, 4)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let (completed, peak_queued, peak_in_flight) = runtime.block_on(async move {
        let pending_queue = Arc::new(AtomicUsize::new(0));
        let peak_pending = Arc::new(AtomicUsize::new(0));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak_active = Arc::new(AtomicUsize::new(0));
        let mut set = JoinSet::new();
        let mut launched = 0u64;
        let mut done = 0u64;

        while launched < handoffs || !set.is_empty() {
            while launched < handoffs && set.len() < max_concurrent {
                let seq = launched;
                launched += 1;
                let pq = Arc::clone(&pending_queue);
                let pp = Arc::clone(&peak_pending);
                let inf = Arc::clone(&in_flight);
                let pa = Arc::clone(&peak_active);

                // Increment pending BEFORE enqueuing on the blocking pool, and decrement
                // IMMEDIATELY upon entry inside the blocking closure so `peak_pending`
                // measures true queued-before-start depth (not total running + queued).
                let cur_pending = pq.fetch_add(1, Ordering::AcqRel) + 1;
                pp.fetch_max(cur_pending, Ordering::AcqRel);
                let cur_active = inf.fetch_add(1, Ordering::AcqRel) + 1;
                pa.fetch_max(cur_active, Ordering::AcqRel);

                set.spawn(async move {
                    let res = tokio::task::spawn_blocking(move || {
                        pq.fetch_sub(1, Ordering::AcqRel);
                        let mut acc = seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                        for step in 0..4_096u64 {
                            acc = acc.wrapping_add(step ^ 0x55AA).rotate_left(7);
                        }
                        std::hint::black_box(acc)
                    })
                    .await;
                    inf.fetch_sub(1, Ordering::AcqRel);
                    res
                });
            }
            if let Some(joined) = set.join_next().await {
                let _ = joined
                    .map_err(|err| MicroError::WorkerFailed {
                        brick: "ipc-runtime/tokio-pool-handoff".to_owned(),
                        detail: format!("outer handoff task panicked: {err}"),
                    })?
                    .map_err(|err| MicroError::WorkerFailed {
                        brick: "ipc-runtime/tokio-pool-handoff".to_owned(),
                        detail: format!("blocking task panicked: {err}"),
                    })?;
                done = done.saturating_add(1);
            }
        }
        Ok::<(u64, usize, usize), MicroError>((
            done,
            peak_pending.load(Ordering::Acquire),
            peak_active.load(Ordering::Acquire),
        ))
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut tokio_metrics = before.delta_to(after);
    tokio_metrics.blocking_queue_depth = Some(peak_queued);

    let mut extra = BTreeMap::new();
    extra.insert("blocking_threads".to_owned(), serde_json::json!(4));
    extra.insert(
        "max_concurrent".to_owned(),
        serde_json::json!(max_concurrent),
    );
    extra.insert(
        "peak_blocking_queue_depth".to_owned(),
        serde_json::json!(peak_queued),
    );
    extra.insert(
        "peak_in_flight".to_owned(),
        serde_json::json!(peak_in_flight),
    );

    Ok(WorkerOutput {
        family: "ipc-runtime".to_owned(),
        case: "tokio-pool-handoff".to_owned(),
        units_completed: completed,
        unit_label: "handoffs".to_owned(),
        counted_work: unmeasured_counted_work(),
        counting_vfs: Metric::NotApplicable,
        tokio_runtime: Some(tokio_metrics),
        extra,
    })
}

fn run_state_actor(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let total_calls = options.scale(64, 512);
    let callers: usize = 8;
    let base_per_caller = total_calls / u64::try_from(callers).unwrap_or(1);
    let remainder = total_calls % u64::try_from(callers).unwrap_or(1);

    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp dir for ipc-runtime/run-state-actor".to_owned(),
        source,
    })?;
    let vfs = CountingVfs::register();
    let work = CountedWork::default();
    let db_path = tmp.path().join("actor-run-state.sqlite");
    let runtime = build_runtime("ipc-runtime/run-state-actor", 4, 2)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let (completed, commit_gen) = runtime.block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let opts = RunStateOptions {
            vfs: Some(vfs.name().to_owned()),
            durability: Durability::FAST,
            work: work.clone(),
            clock: Clock::system(),
            ..RunStateOptions::default()
        };
        let state = RunState::open(db_path.clone(), &opts, vec![ACTOR_TABLES], 1, &owner)
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "ipc-runtime/run-state-actor".to_owned(),
                detail: format!("RunState::open failed: {err}"),
            })?;

        let mut set = JoinSet::new();
        for caller_id in 0..callers {
            let calls = base_per_caller
                + u64::from(u64::try_from(caller_id).unwrap_or(u64::MAX) < remainder);
            let state = state.clone();
            set.spawn(async move {
                let mut done = 0u64;
                for local_seq in 0..calls {
                    let seq = i64::try_from(caller_id).unwrap_or(0) * 1_000_000
                        + i64::try_from(local_seq).unwrap_or(0);
                    let caller_i64 = i64::try_from(caller_id).unwrap_or(0);
                    state
                        .write(move |conn| {
                            conn.execute(
                                "INSERT INTO actor_events (seq, caller) VALUES (?1, ?2)",
                                (seq, caller_i64),
                            )
                        })
                        .await
                        .map_err(|err| err.to_string())?;
                    done = done.saturating_add(1);
                }
                Ok::<u64, String>(done)
            });
        }

        let mut total_done = 0u64;
        while let Some(joined) = set.join_next().await {
            let n = joined
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "ipc-runtime/run-state-actor".to_owned(),
                    detail: format!("RunState actor caller panicked: {err}"),
                })?
                .map_err(|detail| MicroError::WorkerFailed {
                    brick: "ipc-runtime/run-state-actor".to_owned(),
                    detail,
                })?;
            total_done = total_done.saturating_add(n);
        }

        let commits = *state.commits().borrow();
        drop(state);
        owner.wait().await;
        Ok::<(u64, u64), MicroError>((total_done, commits))
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("concurrent_callers".to_owned(), serde_json::json!(callers));
    extra.insert(
        "commit_generation".to_owned(),
        serde_json::json!(commit_gen),
    );

    Ok(WorkerOutput {
        family: "ipc-runtime".to_owned(),
        case: "run-state-actor".to_owned(),
        units_completed: completed,
        unit_label: "round_trips".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: Metric::Measured(CountingVfsMetrics {
            syncs: vfs.syncs(),
            opens: vfs.opens(),
        }),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}
