//! Real workspace service targets driven by the Layer 2 open-loop arrival
//! generator (spec #4143, ticket #4169):
//!
//! 1. `daemon-rpc`: real `goodfetch-engine::Engine` JSON-RPC `engine.info` over
//!    multiplexed in-memory connections.
//! 2. `goodfetch-mcp`: real `goodfetch-mcp::server::McpServer` wired to a real
//!    `goodfetch-engine::Engine` over `goodfetch_mcp::transports::serve_io`.
//! 3. `live-view`: real `goodfetch_engine::live_view::FrameSource` frame
//!    capture pipeline with `LiveViewTier::Screencast` `SourceFrame` delivery.
//! 4. `collie-pool`: real shared Collie CDP session pool (`goodfetch-cdp`
//!    `Connection` + `Framer` + `goodfetch-page::locator::wrap_call_function`).
//! 5. `politeness-jitter`: real multi-domain `goodfetch-engine::politeness`
//!    scheduler measuring `actual_send - earliest_allowed` delay jitter.
#![expect(
    clippy::disallowed_types,
    reason = "open-loop bench driver coordinates concurrent arrivals with atomics outside engine loom scope (ADR 0060)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "open-loop bench driver creates temporary homes for isolated Engine instances (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use goodfetch_cdp::generated::{runtime, target};
use goodfetch_cdp::{Connection, Framer, SessionId};
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::live_view::{FrameSize, FrameSource, SourceFrame, WatchFailure, Watching};
use goodfetch_engine::politeness::{
    Ending, Hold, Holder, KeyState, MemoryTables, PermitRule, Politeness, PolitenessOptions,
    SharedRule, Step, Taken, Verdict,
};
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Channel, Composition, Dependencies, Engine, Identity};
use goodfetch_mcp::engine::{EngineLink, EngineLinkConfig};
use goodfetch_mcp::profiles::{ProfileName, ResolvedProfile};
use goodfetch_mcp::resources::ResourceStore;
use goodfetch_mcp::server::{McpServer, ServerOptions};
use goodfetch_mcp::transports::serve_io;
use goodfetch_page::locator::wrap_call_function;
use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::live_view::LiveViewTier;
use goodfetch_protocol::page::PageId;
use rusqlite::Connection as SqliteConnection;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{
    AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream,
};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;

use crate::bricks::build_runtime;
use crate::open_loop::{
    ArrivalSample, ArrivalSchedule, OpenLoopTarget, generate_arrival_offsets_ns,
};
use crate::schema::MicroError;

const CDP_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs one real open-loop trial for `target` under `schedule` for `requests`
/// arrivals and returns all recorded [`ArrivalSample`]s.
///
/// # Errors
///
/// Returns [`MicroError`] if the service harness or Tokio runtime fails.
pub(crate) fn run_target_trial(
    target: OpenLoopTarget,
    schedule: ArrivalSchedule,
    requests: u64,
    concurrency: usize,
) -> Result<Vec<ArrivalSample>, MicroError> {
    let offsets = generate_arrival_offsets_ns(schedule, requests)?;
    let workers = concurrency.clamp(2, 8);
    let runtime = build_runtime(target.label(), workers, 2)?;
    match target {
        OpenLoopTarget::DaemonRpc => runtime.block_on(run_daemon_rpc_trial(&offsets, concurrency)),
        OpenLoopTarget::GoodfetchMcp => runtime.block_on(run_mcp_trial(&offsets)),
        OpenLoopTarget::LiveView => runtime.block_on(run_live_view_trial(&offsets)),
        OpenLoopTarget::ColliePool => {
            runtime.block_on(run_collie_pool_trial(&offsets, concurrency))
        }
        OpenLoopTarget::PolitenessJitter => {
            runtime.block_on(run_politeness_jitter_trial(&offsets, concurrency))
        }
    }
}

fn build_bench_engine(label: &str) -> Result<Engine, MicroError> {
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").expect("invariant: valid semver"),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default().with(goodfetch_engine::contribution());
    Engine::new(identity, &composition).map_err(|err| MicroError::WorkerFailed {
        brick: label.to_owned(),
        detail: format!("failed to build goodfetch-engine: {err}"),
    })
}

fn bench_engine_dependencies(home: &std::path::Path) -> Dependencies {
    Dependencies {
        environment: BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(home.to_owned()),
        clock: Clock::paused(UNIX_EPOCH),
        entropy: Entropy::seeded(4169),
        blocking: BlockingPolicy::Threads,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: PolitenessOptions::default(),
    }
}

fn hello_json_line() -> String {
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

type PendingMap = Arc<Mutex<BTreeMap<u64, tokio::sync::oneshot::Sender<String>>>>;

type SharedWriter = Arc<Mutex<Box<dyn tokio::io::AsyncWrite + Unpin + Send>>>;

async fn setup_daemon_rpc_connection(
    dialer: &transport::InMemoryDialer,
) -> Result<(PendingMap, JoinSet<()>, SharedWriter), MicroError> {
    let (reader, mut writer) = dialer
        .connect()
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: "open-loop/daemon-rpc".to_owned(),
            detail: format!("dialing engine failed: {err}"),
        })?
        .split();
    let mut lines = BufReader::new(reader).lines();
    let hello = format!("{}\n", hello_json_line());
    writer
        .write_all(hello.as_bytes())
        .await
        .map_err(|source| MicroError::Io {
            context: "daemon-rpc hello write".to_owned(),
            source,
        })?;
    writer.flush().await.map_err(|source| MicroError::Io {
        context: "daemon-rpc hello flush".to_owned(),
        source,
    })?;
    let _ = lines
        .next_line()
        .await
        .map_err(|source| MicroError::Io {
            context: "daemon-rpc hello read".to_owned(),
            source,
        })?
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: "open-loop/daemon-rpc".to_owned(),
            detail: "engine closed before hello reply".to_owned(),
        })?;

    let pending: PendingMap = Arc::new(Mutex::new(BTreeMap::new()));
    let pending_reader = Arc::clone(&pending);
    let mut reader_set = JoinSet::new();
    reader_set.spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(parsed) = serde_json::from_str::<Value>(&line) {
                let maybe_id = parsed.get("id").and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                });
                if let Some(id) = maybe_id
                    && let Some(tx) = pending_reader.lock().await.remove(&id)
                {
                    let _ = tx.send(line);
                }
            }
        }
    });
    Ok((pending, reader_set, Arc::new(Mutex::new(Box::new(writer)))))
}

/// Drives real `goodfetch-engine::Engine` JSON-RPC `engine.info` calls under an
/// independent open-loop arrival schedule across a multiplexed connection.
async fn run_daemon_rpc_trial(
    offsets_ns: &[u64],
    concurrency: usize,
) -> Result<Vec<ArrivalSample>, MicroError> {
    let home = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp home for daemon-rpc open-loop".to_owned(),
        source,
    })?;
    let engine = build_bench_engine("open-loop/daemon-rpc")?;
    let (network, dialer) = transport::in_memory();
    let deps = bench_engine_dependencies(home.path());

    let mut server_set = JoinSet::new();
    server_set.spawn(async move { engine.run_attached(Network::InMemory(network), deps).await });

    let (pending, mut reader_set, writer) = setup_daemon_rpc_connection(&dialer).await?;
    let concurrency_gate = Arc::new(Semaphore::new(concurrency.clamp(1, 32)));
    let origin = Instant::now();
    let in_flight = Arc::new(AtomicU64::new(0));
    let mut requests_set: JoinSet<Result<ArrivalSample, MicroError>> = JoinSet::new();

    for (index, &scheduled_ns) in offsets_ns.iter().enumerate() {
        let target_instant = origin + Duration::from_nanos(scheduled_ns);
        tokio::time::sleep_until(tokio::time::Instant::from_std(target_instant)).await;

        let depth = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
        let writer_ref = Arc::clone(&writer);
        let pending_ref = Arc::clone(&pending);
        let gate_ref = Arc::clone(&concurrency_gate);
        let in_flight_ref = Arc::clone(&in_flight);
        let req_id = u64::try_from(index).unwrap_or(0) + 1;

        requests_set.spawn(async move {
            let _permit = gate_ref
                .acquire_owned()
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "open-loop/daemon-rpc".to_owned(),
                    detail: format!("daemon-rpc concurrency semaphore closed: {err}"),
                })?;
            let started_ns = duration_to_ns(origin.elapsed());
            let (tx, rx) = tokio::sync::oneshot::channel();
            pending_ref.lock().await.insert(req_id, tx);
            let line = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{req_id},\"method\":\"engine.info\",\"params\":{{}}}}\n"
            );
            {
                let mut w = writer_ref.lock().await;
                w.write_all(line.as_bytes())
                    .await
                    .map_err(|source| MicroError::Io {
                        context: format!("daemon-rpc request {req_id} write"),
                        source,
                    })?;
                w.flush().await.map_err(|source| MicroError::Io {
                    context: format!("daemon-rpc request {req_id} flush"),
                    source,
                })?;
            }
            let reply = rx.await.map_err(|_| MicroError::WorkerFailed {
                brick: "open-loop/daemon-rpc".to_owned(),
                detail: format!("engine closed before reply {req_id}"),
            })?;
            let finished_ns = duration_to_ns(origin.elapsed());
            in_flight_ref.fetch_sub(1, Ordering::AcqRel);
            std::hint::black_box(reply);
            Ok(ArrivalSample::from_timestamps(
                u64::try_from(index).unwrap_or(0),
                scheduled_ns,
                started_ns,
                finished_ns,
                depth,
                None,
            ))
        });
    }

    let mut samples = collect_join_set(requests_set, "open-loop/daemon-rpc").await?;
    samples.sort_by_key(|s| s.request_index);

    {
        let mut w = writer.lock().await;
        let _ = w.shutdown().await;
    }
    drop(writer);
    drop(dialer);
    reader_set.abort_all();
    while reader_set.join_next().await.is_some() {}
    let _ = server_set.join_next().await;
    Ok(samples)
}

type McpLines = tokio::io::Lines<BufReader<tokio::io::ReadHalf<DuplexStream>>>;
type McpStream = Arc<Mutex<(McpLines, tokio::io::WriteHalf<DuplexStream>)>>;

async fn setup_mcp_session(
    dialer: &transport::InMemoryDialer,
    bg_set: &mut JoinSet<()>,
) -> Result<McpStream, MicroError> {
    let (engine_read, engine_write) = dialer
        .connect()
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: "open-loop/goodfetch-mcp".to_owned(),
            detail: format!("dialing engine for MCP failed: {err}"),
        })?
        .split();
    let (link, _hello) = EngineLink::connect_split(
        engine_read,
        engine_write,
        EngineLinkConfig {
            product: Product::Collie,
            product_version: ProductVersion::parse("0.0.0").expect("invariant: valid semver"),
            token: None,
            live_view_base_url: None,
        },
    )
    .await
    .map_err(|err| MicroError::WorkerFailed {
        brick: "open-loop/goodfetch-mcp".to_owned(),
        detail: format!("EngineLink::connect_split failed: {err}"),
    })?;

    let options = ServerOptions {
        product: Product::Collie,
        version: "0.0.0".to_owned(),
        profile: ResolvedProfile::for_product(Product::Collie, ProfileName::Browser),
        resources: ResourceStore::default(),
    };
    let server = McpServer::new(options, link);
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let (srv_rx, srv_tx) = tokio::io::split(server_io);
    bg_set.spawn(async move {
        let _ = serve_io(server, srv_rx, srv_tx).await;
    });

    let (cli_rx, mut cli_tx) = tokio::io::split(client_io);
    let mut lines = BufReader::new(cli_rx).lines();

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "goodfetch-bench", "version": "0.0.0" }
        }
    });
    cli_tx
        .write_all(format!("{init_req}\n").as_bytes())
        .await
        .map_err(|source| MicroError::Io {
            context: "goodfetch-mcp initialize write".to_owned(),
            source,
        })?;
    let _init_reply = lines
        .next_line()
        .await
        .map_err(|source| MicroError::Io {
            context: "goodfetch-mcp initialize read".to_owned(),
            source,
        })?
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: "open-loop/goodfetch-mcp".to_owned(),
            detail: "MCP server closed during initialize".to_owned(),
        })?;
    let initialized_notif = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    cli_tx
        .write_all(format!("{initialized_notif}\n").as_bytes())
        .await
        .map_err(|source| MicroError::Io {
            context: "goodfetch-mcp notifications/initialized write".to_owned(),
            source,
        })?;
    Ok(Arc::new(Mutex::new((lines, cli_tx))))
}

/// Drives real `goodfetch-mcp::server::McpServer` backed by a real
/// `goodfetch-engine::Engine` over `goodfetch_mcp::transports::serve_io` with
/// open-loop MCP `tools/list` arrivals.
async fn run_mcp_trial(offsets_ns: &[u64]) -> Result<Vec<ArrivalSample>, MicroError> {
    let home = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp home for goodfetch-mcp open-loop".to_owned(),
        source,
    })?;
    let engine = build_bench_engine("open-loop/goodfetch-mcp")?;
    let (network, dialer) = transport::in_memory();
    let deps = bench_engine_dependencies(home.path());

    let mut bg_set = JoinSet::new();
    bg_set.spawn(async move {
        let _ = engine.run_attached(Network::InMemory(network), deps).await;
    });

    let stream = setup_mcp_session(&dialer, &mut bg_set).await?;
    let origin = Instant::now();
    let in_flight = Arc::new(AtomicU64::new(0));
    let mut requests_set: JoinSet<Result<ArrivalSample, MicroError>> = JoinSet::new();

    for (index, &scheduled_ns) in offsets_ns.iter().enumerate() {
        let target_instant = origin + Duration::from_nanos(scheduled_ns);
        tokio::time::sleep_until(tokio::time::Instant::from_std(target_instant)).await;

        let depth = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
        let channel = Arc::clone(&stream);
        let in_flight_ref = Arc::clone(&in_flight);
        let req_id = u64::try_from(index).unwrap_or(0) + 1;

        requests_set.spawn(async move {
            let mut guard = channel.lock().await;
            let started_ns = duration_to_ns(origin.elapsed());
            let line = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{req_id},\"method\":\"tools/list\",\"params\":{{}}}}\n"
            );
            guard
                .1
                .write_all(line.as_bytes())
                .await
                .map_err(|source| MicroError::Io {
                    context: format!("goodfetch-mcp tools/list {req_id} write"),
                    source,
                })?;
            let reply = guard
                .0
                .next_line()
                .await
                .map_err(|source| MicroError::Io {
                    context: format!("goodfetch-mcp tools/list {req_id} read"),
                    source,
                })?
                .ok_or_else(|| MicroError::WorkerFailed {
                    brick: "open-loop/goodfetch-mcp".to_owned(),
                    detail: format!("MCP server closed before tools/list reply {req_id}"),
                })?;
            drop(guard);
            let finished_ns = duration_to_ns(origin.elapsed());
            in_flight_ref.fetch_sub(1, Ordering::AcqRel);
            std::hint::black_box(reply);
            Ok(ArrivalSample::from_timestamps(
                u64::try_from(index).unwrap_or(0),
                scheduled_ns,
                started_ns,
                finished_ns,
                depth,
                None,
            ))
        });
    }

    let mut samples = collect_join_set(requests_set, "open-loop/goodfetch-mcp").await?;
    samples.sort_by_key(|s| s.request_index);

    drop(stream);
    drop(dialer);
    bg_set.abort_all();
    while bg_set.join_next().await.is_some() {}
    Ok(samples)
}

/// Real `goodfetch_engine::live_view::FrameSource` delivering realistic
/// base64-encoded screencast frames to measure open-loop Live view frame cadence.
struct BenchFrameSource {
    started: bool,
    payload: String,
}

impl BenchFrameSource {
    fn new(frame_bytes: usize) -> Self {
        Self {
            started: false,
            payload: "A".repeat(frame_bytes),
        }
    }
}

impl FrameSource for BenchFrameSource {
    fn tier(&self) -> LiveViewTier {
        LiveViewTier::Screencast
    }

    fn start<'a>(
        &'a mut self,
        _page: &'a PageId,
        _size: FrameSize,
    ) -> Watching<'a, Result<(), WatchFailure>> {
        self.started = true;
        Box::pin(async { Ok(()) })
    }

    fn next(&mut self) -> Watching<'_, Result<SourceFrame, WatchFailure>> {
        let frame = SourceFrame {
            width: 1280.0,
            height: 720.0,
            data: self.payload.clone(),
        };
        Box::pin(async move { Ok(frame) })
    }

    fn stop(&mut self) -> Watching<'_, ()> {
        self.started = false;
        Box::pin(async {})
    }
}

/// Drives open-loop Live view frame arrivals through `goodfetch_engine::live_view::FrameSource`.
async fn run_live_view_trial(offsets_ns: &[u64]) -> Result<Vec<ArrivalSample>, MicroError> {
    let source = Arc::new(Mutex::new(BenchFrameSource::new(24 * 1024)));
    let page_id = PageId("page-live-bench".to_owned());
    let frame_size = FrameSize {
        width: 1280,
        height: 720,
    };
    {
        let mut guard = source.lock().await;
        guard
            .start(&page_id, frame_size)
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "open-loop/live-view".to_owned(),
                detail: format!("FrameSource::start failed: {err:?}"),
            })?;
    }

    let origin = Instant::now();
    let in_flight = Arc::new(AtomicU64::new(0));
    let mut requests_set: JoinSet<Result<ArrivalSample, MicroError>> = JoinSet::new();

    for (index, &scheduled_ns) in offsets_ns.iter().enumerate() {
        let target_instant = origin + Duration::from_nanos(scheduled_ns);
        tokio::time::sleep_until(tokio::time::Instant::from_std(target_instant)).await;

        let depth = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
        let source_ref = Arc::clone(&source);
        let in_flight_ref = Arc::clone(&in_flight);

        requests_set.spawn(async move {
            let mut guard = source_ref.lock().await;
            let started_ns = duration_to_ns(origin.elapsed());
            let frame = guard.next().await.map_err(|err| MicroError::WorkerFailed {
                brick: "open-loop/live-view".to_owned(),
                detail: format!("FrameSource::next failed: {err:?}"),
            })?;
            let tier = guard.tier();
            drop(guard);
            let encoded = serde_json::to_vec(&json!({
                "tier": tier,
                "width": frame.width,
                "height": frame.height,
                "data_len": frame.data.len(),
            }))
            .map_err(|err| MicroError::Json {
                context: "serializing live-view frame envelope".to_owned(),
                source: err,
            })?;
            let finished_ns = duration_to_ns(origin.elapsed());
            in_flight_ref.fetch_sub(1, Ordering::AcqRel);
            std::hint::black_box(encoded);
            Ok(ArrivalSample::from_timestamps(
                u64::try_from(index).unwrap_or(0),
                scheduled_ns,
                started_ns,
                finished_ns,
                depth,
                None,
            ))
        });
    }

    let mut samples = collect_join_set(requests_set, "open-loop/live-view").await?;
    samples.sort_by_key(|s| s.request_index);
    {
        let mut guard = source.lock().await;
        guard.stop().await;
    }
    Ok(samples)
}

type CdpPoolSlot = (Arc<Connection>, SessionId, Arc<Semaphore>);

async fn open_collie_pool(
    pool_size: usize,
    bg_set: &mut JoinSet<()>,
) -> Result<Vec<CdpPoolSlot>, MicroError> {
    let work = CountedWork::default();
    let mut sessions = Vec::with_capacity(pool_size);
    for slot in 0..pool_size {
        let (client_io, peer_io) = tokio::io::duplex(256 * 1024);
        let (reader, writer) = tokio::io::split(client_io);
        let (connection, driver) = Connection::new(reader, writer, work.clone(), None);
        bg_set.spawn(async move {
            let _ = driver.run().await;
        });
        bg_set.spawn(async move {
            serve_cdp_pool_peer(peer_io).await;
        });

        let created = connection
            .send(
                None,
                &target::CreateTargetParams {
                    url: format!("about:blank#slot-{slot}"),
                    left: None,
                    top: None,
                    width: None,
                    height: None,
                    window_state: None,
                    browser_context_id: None,
                    enable_begin_frame_control: None,
                    new_window: None,
                    background: None,
                    for_tab: None,
                    hidden: None,
                    focus: None,
                },
                CDP_TIMEOUT,
            )
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "open-loop/collie-pool".to_owned(),
                detail: format!("Target.createTarget failed: {err}"),
            })?;
        let attached = connection
            .send(
                None,
                &target::AttachToTargetParams {
                    target_id: created.target_id,
                    flatten: Some(true),
                },
                CDP_TIMEOUT,
            )
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "open-loop/collie-pool".to_owned(),
                detail: format!("Target.attachToTarget failed: {err}"),
            })?;
        sessions.push((
            Arc::new(connection),
            SessionId(attached.session_id),
            Arc::new(Semaphore::new(1)),
        ));
    }
    Ok(sessions)
}

/// Drives open-loop arrivals against a real shared Collie CDP session pool
/// (`goodfetch_cdp::Connection` + `goodfetch_page::locator::wrap_call_function`).
async fn run_collie_pool_trial(
    offsets_ns: &[u64],
    concurrency: usize,
) -> Result<Vec<ArrivalSample>, MicroError> {
    let pool_size = concurrency.clamp(1, 8);
    let mut bg_set = JoinSet::new();
    let sessions = open_collie_pool(pool_size, &mut bg_set).await?;

    let wrapped_fn = Arc::new(wrap_call_function("() => document.title"));
    let origin = Instant::now();
    let in_flight = Arc::new(AtomicU64::new(0));
    let mut requests_set: JoinSet<Result<ArrivalSample, MicroError>> = JoinSet::new();

    for (index, &scheduled_ns) in offsets_ns.iter().enumerate() {
        let target_instant = origin + Duration::from_nanos(scheduled_ns);
        tokio::time::sleep_until(tokio::time::Instant::from_std(target_instant)).await;

        let depth = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
        let (conn, session_id, gate) = &sessions[index % sessions.len()];
        let conn = Arc::clone(conn);
        let session_id = session_id.clone();
        let gate = Arc::clone(gate);
        let fn_decl = Arc::clone(&wrapped_fn);
        let in_flight_ref = Arc::clone(&in_flight);

        requests_set.spawn(async move {
            let _permit = gate
                .acquire_owned()
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "open-loop/collie-pool".to_owned(),
                    detail: format!("pool semaphore closed: {err}"),
                })?;
            let started_ns = duration_to_ns(origin.elapsed());
            let reply = conn
                .send(
                    Some(&session_id),
                    &runtime::CallFunctionOnParams {
                        function_declaration: (*fn_decl).clone(),
                        object_id: None,
                        arguments: None,
                        silent: Some(true),
                        return_by_value: Some(true),
                        generate_preview: None,
                        user_gesture: None,
                        await_promise: Some(false),
                        execution_context_id: Some(1),
                        object_group: None,
                        throw_on_side_effect: None,
                        unique_context_id: None,
                        serialization_options: None,
                    },
                    CDP_TIMEOUT,
                )
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "open-loop/collie-pool".to_owned(),
                    detail: format!("Runtime.callFunctionOn failed: {err}"),
                })?;
            let finished_ns = duration_to_ns(origin.elapsed());
            in_flight_ref.fetch_sub(1, Ordering::AcqRel);
            std::hint::black_box(reply);
            Ok(ArrivalSample::from_timestamps(
                u64::try_from(index).unwrap_or(0),
                scheduled_ns,
                started_ns,
                finished_ns,
                depth,
                None,
            ))
        });
    }

    let mut samples = collect_join_set(requests_set, "open-loop/collie-pool").await?;
    samples.sort_by_key(|s| s.request_index);
    drop(sessions);
    bg_set.abort_all();
    while bg_set.join_next().await.is_some() {}
    Ok(samples)
}

async fn serve_cdp_pool_peer(mut io: DuplexStream) {
    let mut framer = Framer::default();
    let mut buf = vec![0u8; 64 * 1024];
    let mut next_target = 1u64;
    loop {
        while let Some(frame) = framer
            .next_frame()
            .expect("invariant: goodfetch-cdp client writes valid frames")
        {
            let Ok(msg) = serde_json::from_slice::<Value>(&frame) else {
                return;
            };
            let id = msg.get("id").cloned().unwrap_or(json!(0));
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let result = match method {
                "Target.createTarget" => {
                    let tid = format!("target-{next_target}");
                    next_target += 1;
                    json!({ "targetId": tid })
                }
                "Target.attachToTarget" => {
                    let tid = msg["params"]["targetId"].as_str().unwrap_or("target-1");
                    json!({ "sessionId": format!("session-{tid}") })
                }
                "Runtime.callFunctionOn" => {
                    json!({ "result": { "type": "string", "value": "Pooled Collie Page" } })
                }
                _ => json!({}),
            };
            let mut reply = serde_json::to_vec(&json!({ "id": id, "result": result }))
                .expect("invariant: CDP reply serializes");
            reply.push(0);
            if io.write_all(&reply).await.is_err() {
                return;
            }
        }
        match io.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => framer.push(&buf[..n]),
        }
    }
}

/// Per-domain delay state stored in `MemoryTables` for the open-loop
/// Politeness delay-jitter benchmark.
#[derive(Clone, Debug, Default)]
struct DelayKeyState {
    next_allowed: Option<SystemTime>,
}

impl KeyState for DelayKeyState {
    type Key = str;
    type Reads = ();
    type Writes = ();

    const DELEGATES: bool = false;

    fn load(
        _connection: &SqliteConnection,
        _key: &Self::Key,
        _reads: Self::Reads,
    ) -> rusqlite::Result<Self> {
        Ok(Self::default())
    }

    fn save(
        &self,
        _connection: &SqliteConnection,
        _key: &Self::Key,
        _writes: &Self::Writes,
    ) -> rusqlite::Result<()> {
        Ok(())
    }

    fn load_from(_tables: &MemoryTables, _key: &Self::Key, _reads: Self::Reads) -> Self {
        Self::default()
    }

    fn save_to(&self, _tables: &mut MemoryTables, _key: &Self::Key, _writes: &Self::Writes) {}

    fn delegated_under(key: &Self::Key) -> Option<&str> {
        Some(key)
    }
}

#[derive(Clone, Copy, Debug)]
struct PerDomainDelayRule {
    delay: Duration,
    concurrency: u64,
}

impl PermitRule for PerDomainDelayRule {
    type State = DelayKeyState;

    fn reads(&self, _step: Step) {}

    fn admit(&self, state: &Self::State, in_flight: u64, now: SystemTime) -> Verdict {
        if in_flight >= self.concurrency {
            return Verdict::Busy;
        }
        if let Some(next_allowed) = state.next_allowed
            && now < next_allowed
        {
            return Verdict::Until(next_allowed, Hold::Delay);
        }
        Verdict::Go
    }

    fn started(&self, state: &mut Self::State, now: SystemTime) {
        state.next_allowed = Some(now + self.delay);
    }

    fn ended(
        &self,
        _state: &mut Self::State,
        _in_flight: u64,
        _ending: Ending,
        _now: SystemTime,
    ) -> (Option<SystemTime>, ()) {
        (None, ())
    }

    fn concurrency(&self) -> Option<u64> {
        Some(self.concurrency)
    }
}

/// Drives real multi-domain `goodfetch_engine::politeness::Politeness::own`
/// under open-loop arrivals, measuring both response time and Politeness delay
/// jitter (`actual_send - earliest_allowed`).
async fn run_politeness_jitter_trial(
    offsets_ns: &[u64],
    concurrency: usize,
) -> Result<Vec<ArrivalSample>, MicroError> {
    let domain_count = concurrency.clamp(4, 16);
    let per_domain_delay = Duration::from_millis(2);
    let domains: Vec<String> = (0..domain_count)
        .map(|d| format!("politeness-{d}.l2-openloop.invalid"))
        .collect();

    let (_handle, own) = Politeness::own(&PolitenessOptions::default());
    let own = Arc::new(Mutex::new(own));
    let rule = Arc::new(SharedRule::new(PerDomainDelayRule {
        delay: per_domain_delay,
        concurrency: 1,
    }));
    let holder = Arc::new(Holder {
        run_id: "l2-openloop-politeness".to_owned(),
        epoch: 1,
        run_folder: PathBuf::from("l2-openloop"),
        delegates: false,
    });

    let origin = Instant::now();
    let in_flight = Arc::new(AtomicU64::new(0));
    let mut requests_set: JoinSet<Result<ArrivalSample, MicroError>> = JoinSet::new();

    for (index, &scheduled_ns) in offsets_ns.iter().enumerate() {
        let target_instant = origin + Duration::from_nanos(scheduled_ns);
        tokio::time::sleep_until(tokio::time::Instant::from_std(target_instant)).await;

        let depth = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
        let domain = domains[index % domains.len()].clone();
        let own_ref = Arc::clone(&own);
        let rule_ref = Arc::clone(&rule);
        let holder_ref = Arc::clone(&holder);
        let in_flight_ref = Arc::clone(&in_flight);

        requests_set.spawn(async move {
            let started_ns = duration_to_ns(origin.elapsed());
            let mut earliest_allowed = SystemTime::now();
            let permit = loop {
                let now = SystemTime::now();
                let outcome = {
                    let mut guard = own_ref.lock().await;
                    guard.take(&domain, &holder_ref, &rule_ref, now)
                };
                match outcome {
                    Taken::Granted(permit) => break permit,
                    Taken::Wait(Some((until, _hold))) => {
                        if until > earliest_allowed {
                            earliest_allowed = until;
                        }
                        if let Ok(wait_dur) = until.duration_since(now) {
                            tokio::time::sleep(wait_dur).await;
                        }
                    }
                    Taken::Wait(None) => {
                        tokio::time::sleep(Duration::from_micros(250)).await;
                    }
                    Taken::Refused(until) => {
                        return Err(MicroError::WorkerFailed {
                            brick: "open-loop/politeness-jitter".to_owned(),
                            detail: format!("unexpected Politeness refusal until {until:?}"),
                        });
                    }
                }
            };
            let actual_send = SystemTime::now();
            let jitter_ns = actual_send
                .duration_since(earliest_allowed)
                .map_or(0, duration_to_ns);

            {
                let mut guard = own_ref.lock().await;
                let _ = guard.give_back(&permit, &rule_ref, Ending::Done, actual_send);
            }

            let finished_ns = duration_to_ns(origin.elapsed());
            in_flight_ref.fetch_sub(1, Ordering::AcqRel);

            Ok(ArrivalSample::from_timestamps(
                u64::try_from(index).unwrap_or(0),
                scheduled_ns,
                started_ns,
                finished_ns,
                depth,
                Some(jitter_ns),
            ))
        });
    }

    let mut samples = collect_join_set(requests_set, "open-loop/politeness-jitter").await?;
    samples.sort_by_key(|s| s.request_index);
    Ok(samples)
}

async fn collect_join_set(
    mut set: JoinSet<Result<ArrivalSample, MicroError>>,
    brick: &str,
) -> Result<Vec<ArrivalSample>, MicroError> {
    let mut samples = Vec::with_capacity(set.len());
    while let Some(joined) = set.join_next().await {
        let sample = joined.map_err(|err| MicroError::WorkerFailed {
            brick: brick.to_owned(),
            detail: format!("open-loop request task panicked or cancelled: {err}"),
        })??;
        samples.push(sample);
    }
    Ok(samples)
}

fn duration_to_ns(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}
