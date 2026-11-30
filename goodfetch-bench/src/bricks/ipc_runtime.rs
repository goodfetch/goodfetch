//! Layer 1 `ipc-runtime` atomic microbenchmark brick family (#4166):
//! JSON-RPC transports (`stdio`, `WebSocket`, Rust `Linked` in-process),
//! typed framing/encode/decode on small and large payloads (`goodfetch-protocol`),
//! Tokio analysis/blocking pool hand-offs, and `Run state` actor round-trip
//! contention.
#![expect(
    clippy::disallowed_types,
    reason = "goodfetch-bench IPC WebSocket loopback transport binds 127.0.0.1:0 and tracks blocking queue depth with atomics (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_counted_work::CountedWork;
use goodfetch_protocol::jsonrpc::{Request, RequestId, Response, Version};
use goodfetch_runtime::{Threads, named};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::bricks::{BrickRunOptions, BrickSpec};
use crate::schema::{CountingVfsMetrics, MicroError, TrialMode, WorkerOutput};
use crate::telemetry::{TokioMetricsSnapshot, snapshot_counted_work};
use crate::workloads::generate_dev_html_specimen;

const ENGINE_BENCH_TARGET: &str = "goodfetch-engine/benches/instructions";
const ENGINE_COUNTS_TARGET: &str = "goodfetch-engine/examples/counts";

/// Registered `ipc-runtime` atomic brick cases.
pub const BRICKS: [BrickSpec; 7] = [
    BrickSpec {
        family: "ipc-runtime",
        case: "transport-stdio",
        description: "Newline-delimited JSON-RPC round-trips over duplex stdio pipes",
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
        description: "JSON-RPC round-trips over loopback WebSocket (tokio-tungstenite)",
        unit_label: "messages",
        default_scale: 500,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(ENGINE_COUNTS_TARGET),
        run: run_transport_websocket,
    },
    BrickSpec {
        family: "ipc-runtime",
        case: "transport-linked",
        description: "Rust Linked in-process JSON-RPC round-trips over bounded mpsc channels",
        unit_label: "messages",
        default_scale: 5_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(ENGINE_BENCH_TARGET),
        run: run_transport_linked,
    },
    BrickSpec {
        family: "ipc-runtime",
        case: "framing-small",
        description: "Typed JSON-RPC encode/decode framing on small (~128 B) control messages",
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
        description: "Typed JSON-RPC encode/decode framing on large (~64 KiB) extracted page payloads",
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
        description: "Tokio async worker to analysis/blocking pool hand-off latency and queue depth",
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
        description: "Run state single-owner actor round-trip contention across 8 concurrent callers",
        unit_label: "round_trips",
        default_scale: 4_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(ENGINE_BENCH_TARGET),
        run: run_state_actor,
    },
];

fn scaled(options: &BrickRunOptions, counted_default: u64, wall_default: u64) -> u64 {
    options.scale_override.unwrap_or(match options.mode {
        TrialMode::Counted => counted_default,
        TrialMode::Wall => wall_default,
    })
}

fn build_runtime(
    workers: usize,
    blocking: usize,
) -> Result<goodfetch_runtime::Runtime, MicroError> {
    named(Threads {
        workers: NonZeroUsize::new(workers.max(1)),
        blocking: NonZeroUsize::new(blocking.max(1)).expect("invariant: blocking >= 1"),
    })
    .map_err(|source| MicroError::Io {
        context: "creating Tokio runtime for ipc-runtime brick".to_owned(),
        source,
    })
}

fn sample_request(id: i64) -> Request {
    Request {
        jsonrpc: Version,
        id: RequestId::Number(id),
        method: "engine.info".to_owned(),
        params: Some(serde_json::json!({})),
    }
}

fn sample_response(id: RequestId, payload: serde_json::Value) -> Response {
    Response {
        jsonrpc: Version,
        id,
        result: payload,
    }
}

fn run_transport_stdio(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let count = scaled(options, 100, 1_000);
    let runtime = build_runtime(2, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let bytes_exchanged = runtime.block_on(async move {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, mut server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);

        let mut set = JoinSet::new();
        set.spawn(async move {
            let mut reader = BufReader::new(server_read);
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                let req: Request = serde_json::from_str(line.trim()).map_err(|e| e.to_string())?;
                let resp = sample_response(req.id, serde_json::json!({"ok": true}));
                let mut encoded = serde_json::to_string(&resp).map_err(|e| e.to_string())?;
                encoded.push('\n');
                server_write
                    .write_all(encoded.as_bytes())
                    .await
                    .map_err(|e| e.to_string())?;
                line.clear();
            }
            Ok::<(), String>(())
        });

        let mut client_reader = BufReader::new(client_read);
        let mut resp_line = String::new();
        let mut total_bytes = 0u64;
        for id in 1..=i64::try_from(count).unwrap_or(i64::MAX) {
            let mut encoded =
                serde_json::to_string(&sample_request(id)).map_err(|source| MicroError::Json {
                    context: "encoding stdio JSON-RPC request".to_owned(),
                    source,
                })?;
            encoded.push('\n');
            total_bytes = total_bytes.saturating_add(u64::try_from(encoded.len()).unwrap_or(0));
            client_write
                .write_all(encoded.as_bytes())
                .await
                .map_err(|source| MicroError::Io {
                    context: "writing stdio JSON-RPC request".to_owned(),
                    source,
                })?;
            resp_line.clear();
            let n = client_reader
                .read_line(&mut resp_line)
                .await
                .map_err(|source| MicroError::Io {
                    context: "reading stdio JSON-RPC response".to_owned(),
                    source,
                })?;
            total_bytes = total_bytes.saturating_add(u64::try_from(n).unwrap_or(0));
            let resp: Response =
                serde_json::from_str(resp_line.trim()).map_err(|source| MicroError::Json {
                    context: "decoding stdio JSON-RPC response".to_owned(),
                    source,
                })?;
            std::hint::black_box(resp);
        }
        drop(client_write);
        while let Some(res) = set.join_next().await {
            res.map_err(|e| MicroError::WorkerFailed {
                brick: "ipc-runtime/transport-stdio".to_owned(),
                detail: e.to_string(),
            })?
            .map_err(|detail| MicroError::WorkerFailed {
                brick: "ipc-runtime/transport-stdio".to_owned(),
                detail,
            })?;
        }
        Ok::<u64, MicroError>(total_bytes)
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("transport".to_owned(), serde_json::json!("stdio"));
    extra.insert(
        "bytes_exchanged".to_owned(),
        serde_json::json!(bytes_exchanged),
    );

    Ok(WorkerOutput {
        family: "ipc-runtime".to_owned(),
        case: "transport-stdio".to_owned(),
        units_completed: count,
        unit_label: "messages".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

async fn serve_ws_echo(listener: TcpListener) -> Result<(), String> {
    let (stream, _) = listener.accept().await.map_err(|e| e.to_string())?;
    let mut ws = tokio_tungstenite::accept_async(stream)
        .await
        .map_err(|e| e.to_string())?;
    while let Some(msg) = ws.next().await {
        match msg.map_err(|e| e.to_string())? {
            WsMessage::Text(text) => {
                let req: Request =
                    serde_json::from_str(text.as_str()).map_err(|e| e.to_string())?;
                let resp = sample_response(req.id, serde_json::json!({"ok": true}));
                let encoded = serde_json::to_string(&resp).map_err(|e| e.to_string())?;
                ws.send(WsMessage::Text(encoded.into()))
                    .await
                    .map_err(|e| e.to_string())?;
            }
            WsMessage::Close(_) => break,
            _ => {}
        }
    }
    Ok(())
}

fn run_transport_websocket(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let count = scaled(options, 40, 500);
    let runtime = build_runtime(2, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let bytes_exchanged = runtime.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|source| MicroError::Io {
                context: "binding WebSocket loopback listener".to_owned(),
                source,
            })?;
        let addr = listener.local_addr().map_err(|source| MicroError::Io {
            context: "reading WebSocket listener address".to_owned(),
            source,
        })?;

        let mut set = JoinSet::new();
        set.spawn(serve_ws_echo(listener));

        let stream = TcpStream::connect(addr)
            .await
            .map_err(|source| MicroError::Io {
                context: "connecting WebSocket loopback client".to_owned(),
                source,
            })?;
        let url = format!("ws://{addr}/rpc");
        let (mut ws, _) = tokio_tungstenite::client_async(url, stream)
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "ipc-runtime/transport-websocket".to_owned(),
                detail: format!("WebSocket handshake failed: {err}"),
            })?;

        let mut total_bytes = 0u64;
        for id in 1..=i64::try_from(count).unwrap_or(i64::MAX) {
            let encoded =
                serde_json::to_string(&sample_request(id)).map_err(|source| MicroError::Json {
                    context: "encoding WebSocket JSON-RPC request".to_owned(),
                    source,
                })?;
            total_bytes = total_bytes.saturating_add(u64::try_from(encoded.len()).unwrap_or(0));
            ws.send(WsMessage::Text(encoded.into()))
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "ipc-runtime/transport-websocket".to_owned(),
                    detail: err.to_string(),
                })?;
            if let Some(Ok(WsMessage::Text(reply))) = ws.next().await {
                total_bytes = total_bytes.saturating_add(u64::try_from(reply.len()).unwrap_or(0));
                let resp: Response =
                    serde_json::from_str(reply.as_str()).map_err(|source| MicroError::Json {
                        context: "decoding WebSocket JSON-RPC response".to_owned(),
                        source,
                    })?;
                std::hint::black_box(resp);
            }
        }
        let _ = ws.close(None).await;
        while let Some(res) = set.join_next().await {
            res.map_err(|e| MicroError::WorkerFailed {
                brick: "ipc-runtime/transport-websocket".to_owned(),
                detail: e.to_string(),
            })?
            .map_err(|detail| MicroError::WorkerFailed {
                brick: "ipc-runtime/transport-websocket".to_owned(),
                detail,
            })?;
        }
        Ok::<u64, MicroError>(total_bytes)
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("transport".to_owned(), serde_json::json!("websocket"));
    extra.insert(
        "bytes_exchanged".to_owned(),
        serde_json::json!(bytes_exchanged),
    );

    Ok(WorkerOutput {
        family: "ipc-runtime".to_owned(),
        case: "transport-websocket".to_owned(),
        units_completed: count,
        unit_label: "messages".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn run_transport_linked(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let count = scaled(options, 500, 5_000);
    let runtime = build_runtime(2, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let completed = runtime.block_on(async move {
        let (tx, mut rx) = mpsc::channel::<(Request, oneshot::Sender<Response>)>(64);
        let mut set = JoinSet::new();
        set.spawn(async move {
            while let Some((req, reply)) = rx.recv().await {
                let _ = reply.send(sample_response(req.id, serde_json::json!({"ok": true})));
            }
        });

        let mut done = 0u64;
        for id in 1..=i64::try_from(count).unwrap_or(i64::MAX) {
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx.send((sample_request(id), reply_tx)).await.is_ok()
                && let Ok(resp) = reply_rx.await
            {
                std::hint::black_box(resp);
                done = done.saturating_add(1);
            }
        }
        drop(tx);
        while set.join_next().await.is_some() {}
        done
    });

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert(
        "transport".to_owned(),
        serde_json::json!("linked-in-process"),
    );

    Ok(WorkerOutput {
        family: "ipc-runtime".to_owned(),
        case: "transport-linked".to_owned(),
        units_completed: completed,
        unit_label: "messages".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn run_framing_small(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let count = scaled(options, 1_000, 10_000);
    run_framing_payload(
        "framing-small",
        count,
        &serde_json::json!({"status": "ready", "version": "0.1"}),
    )
}

fn run_framing_large(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let count = scaled(options, 16, 200);
    let specimen = generate_dev_html_specimen("ipc-runtime", "framing-large", 280, true);
    run_framing_payload(
        "framing-large",
        count,
        &serde_json::json!({"html": specimen}),
    )
}

fn run_framing_payload(
    case: &'static str,
    count: u64,
    payload: &serde_json::Value,
) -> Result<WorkerOutput, MicroError> {
    let mut total_bytes = 0u64;
    for id in 1..=i64::try_from(count).unwrap_or(i64::MAX) {
        let resp = sample_response(RequestId::Number(id), payload.clone());
        let encoded = serde_json::to_vec(&resp).map_err(|source| MicroError::Json {
            context: format!("encoding {case} JSON-RPC frame"),
            source,
        })?;
        total_bytes = total_bytes.saturating_add(u64::try_from(encoded.len()).unwrap_or(0));
        let decoded: Response =
            serde_json::from_slice(&encoded).map_err(|source| MicroError::Json {
                context: format!("decoding {case} JSON-RPC frame"),
                source,
            })?;
        std::hint::black_box(decoded);
    }

    let mut extra = BTreeMap::new();
    extra.insert("framed_bytes".to_owned(), serde_json::json!(total_bytes));

    Ok(WorkerOutput {
        family: "ipc-runtime".to_owned(),
        case: case.to_owned(),
        units_completed: count,
        unit_label: "messages".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

fn run_tokio_pool_handoff(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let handoffs = scaled(options, 64, 512);
    let runtime = build_runtime(2, 4)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak_depth = Arc::new(AtomicUsize::new(0));
    let peak_ref = Arc::clone(&peak_depth);

    let completed = runtime.block_on(async move {
        let mut set = JoinSet::new();
        let mut done = 0u64;
        for seq in 0..handoffs {
            let cur = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
            peak_ref.fetch_max(cur, Ordering::AcqRel);
            let counter = Arc::clone(&in_flight);
            set.spawn_blocking(move || {
                let mut acc = seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                for step in 0..512u64 {
                    acc = acc.wrapping_add(step).rotate_left(7);
                }
                counter.fetch_sub(1, Ordering::AcqRel);
                std::hint::black_box(acc)
            });
            if set.len() >= 16 && set.join_next().await.is_some() {
                done = done.saturating_add(1);
            }
        }
        while set.join_next().await.is_some() {
            done = done.saturating_add(1);
        }
        done
    });

    let after = TokioMetricsSnapshot::capture(handle);
    let mut tokio_metrics = before.delta_to(after);
    let observed_peak = peak_depth.load(Ordering::Acquire);
    tokio_metrics.blocking_queue_depth = observed_peak;

    let mut extra = BTreeMap::new();
    extra.insert(
        "peak_blocking_queue_depth".to_owned(),
        serde_json::json!(observed_peak),
    );

    Ok(WorkerOutput {
        family: "ipc-runtime".to_owned(),
        case: "tokio-pool-handoff".to_owned(),
        units_completed: completed,
        unit_label: "handoffs".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(tokio_metrics),
        extra,
    })
}

enum ActorCmd {
    RecordVisit {
        url_id: u64,
        reply: oneshot::Sender<u64>,
    },
}

fn run_state_actor(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let total_ops = scaled(options, 400, 4_000);
    let callers = 8usize;
    let runtime = build_runtime(4, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let completed = runtime.block_on(async move {
        let (tx, mut rx) = mpsc::channel::<ActorCmd>(128);
        let mut actor_set = JoinSet::new();
        actor_set.spawn(async move {
            let mut visited_count = 0u64;
            let mut last_id = 0u64;
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    ActorCmd::RecordVisit { url_id, reply } => {
                        visited_count = visited_count.saturating_add(1);
                        last_id ^= url_id;
                        let _ = reply.send(visited_count ^ (last_id & 1));
                    }
                }
            }
        });

        let per_caller = (total_ops / u64::try_from(callers).unwrap_or(1)).max(1);
        let mut caller_set = JoinSet::new();
        for caller in 0..callers {
            let actor_tx = tx.clone();
            caller_set.spawn(async move {
                let mut local = 0u64;
                for seq in 0..per_caller {
                    let (reply_tx, reply_rx) = oneshot::channel();
                    let url_id = u64::try_from(caller).unwrap_or(0) * 1_000_000 + seq;
                    if actor_tx
                        .send(ActorCmd::RecordVisit {
                            url_id,
                            reply: reply_tx,
                        })
                        .await
                        .is_ok()
                        && let Ok(ack) = reply_rx.await
                    {
                        std::hint::black_box(ack);
                        local = local.saturating_add(1);
                    }
                }
                local
            });
        }
        drop(tx);

        let mut total = 0u64;
        while let Some(res) = caller_set.join_next().await {
            if let Ok(n) = res {
                total = total.saturating_add(n);
            }
        }
        while actor_set.join_next().await.is_some() {}
        total
    });

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("concurrent_callers".to_owned(), serde_json::json!(callers));
    extra.insert("channel_bound".to_owned(), serde_json::json!(128));

    Ok(WorkerOutput {
        family: "ipc-runtime".to_owned(),
        case: "run-state-actor".to_owned(),
        units_completed: completed,
        unit_label: "round_trips".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}
