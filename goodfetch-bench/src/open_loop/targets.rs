//! Real workspace service targets driven by the Layer 2 open-loop arrival
//! generator (spec #4143, ticket #4169):
//!
//! 1. `daemon-rpc`: real `goodfetch-engine::Engine` JSON-RPC `engine.info` over
//!    multiplexed in-memory connections.
//! 2. `goodfetch-mcp`: real `goodfetch-mcp::server::McpServer` wired to a real
//!    `goodfetch-engine::Engine` over `goodfetch_mcp::transports::serve_io`.
//! 3. `live-view`: real `goodfetch-engine::Engine::run_daemon` with
//!    `LiveViewAt::Address`, `WatchedSessions`, and a real `tokio_tungstenite`
//!    WebSocket viewer receiving `LiveView` `frame` messages and sending
//!    `acknowledge`.
//! 4. `collie-pool`: real `goodfetch-engine::Engine` composed with
//!    `goodfetch_page::contribution_with` and `Launcher::scripted`, exercising
//!    Collie's real browser/session pool (`run.new_session` / `session.new_page`
//!    / `page.close`).
//! 5. `politeness-jitter`: real multi-domain `goodfetch-engine::politeness`
//!    scheduler with `MemoryTables`-persisted delay state measuring
//!    `actual_send - earliest_allowed` delay jitter.
//!
//! Size: one concern, the five real workspace service drivers and lock-free
//! JSON-RPC/actor transport helpers behind `goodfetch-bench open-loop`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::stream::FuturesUnordered;
use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_cdp::Framer;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::daemon::{DaemonOptions, Drain, Holds, LiveViewAt, Succession};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::live_view::{
    FrameSize, FrameSource, SourceFrame, WatchFailure, WatchedSession, WatchedSessions, Watching,
};
use goodfetch_engine::ops::Ops;
use goodfetch_engine::politeness::{
    Ending, Hold, Holder, KeyState, MemoryTables, Permit, PermitRule, Politeness,
    PolitenessOptions, SharedRule, Step, Taken, Verdict,
};
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, DaemonListener, InMemoryDialer, Network};
use goodfetch_engine::{Channel, Composition, Contribution, Dependencies, Engine, Identity};
use goodfetch_mcp::engine::{EngineLink, EngineLinkConfig};
use goodfetch_mcp::profiles::{ProfileName, ResolvedProfile};
use goodfetch_mcp::resources::ResourceStore;
use goodfetch_mcp::server::{McpServer, ServerOptions};
use goodfetch_mcp::transports::serve_io;
use goodfetch_page::blocks::{Block, BlockClassifier};
use goodfetch_page::page_value::{BrowserPages, HandlerPages, Observer, PageValue};
use goodfetch_page::{Launcher, Party, ScriptedBrowsers};
use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::live_view::{CHANNEL_PATH, LiveViewTier};
use goodfetch_protocol::page::{PageId, PageResponse, SessionId};
use goodfetch_protocol::run::RunId;
use rusqlite::Connection as SqliteConnection;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader,
    DuplexStream,
};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::http;

use crate::bricks::build_runtime;
use crate::open_loop::{
    ArrivalSample, ArrivalSchedule, OpenLoopTarget, generate_arrival_offsets_ns,
};
use crate::schema::MicroError;

const LIVE_VIEW_ADDRESS: &str = "127.0.0.1:1861";
const LIVE_VIEW_TOKEN: &str = "open-loop-live-view-token";
const LIVE_VIEW_SESSION: &str = "session-live-bench";
const POLITENESS_DOMAIN_DELAY: Duration = Duration::from_millis(12);

/// Lock-free atomic counter for tracking open-loop queue depth outside loom scope.
#[expect(
    clippy::disallowed_types,
    reason = "tracks benchmark open-loop queue depth outside engine loom scope (ADR 0060)"
)]
#[derive(Default)]
struct InFlightCounter(std::sync::atomic::AtomicU64);

impl InFlightCounter {
    fn enter(&self) -> u64 {
        self.0.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn leave(&self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Creates an isolated temporary home directory for a benchmark engine instance.
fn create_temp_home(context: &str) -> Result<TempDir, MicroError> {
    TempDir::new().map_err(|source| MicroError::Io {
        context: context.to_owned(),
        source,
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "open-loop latency benchmark reads real monotonic time via Instant::now (ADR 0059)"
)]
fn now_instant() -> Instant {
    Instant::now()
}

#[expect(
    clippy::disallowed_methods,
    reason = "politeness delay jitter benchmark compares real SystemTime wakeups against earliest_allowed (ADR 0059)"
)]
fn now_system_time() -> SystemTime {
    SystemTime::now()
}

#[expect(
    clippy::disallowed_methods,
    reason = "in-process benchmark Engine uses deterministic paused Clock (ADR 0059)"
)]
fn paused_epoch_clock() -> Clock {
    Clock::paused(UNIX_EPOCH)
}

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
        OpenLoopTarget::GoodfetchMcp => runtime.block_on(run_mcp_trial(&offsets, concurrency)),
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

#[expect(
    clippy::disallowed_methods,
    reason = "in-process benchmark Engine uses deterministic seeded Entropy (ADR 0059)"
)]
fn bench_engine_dependencies(home: &Path, clock: Clock) -> Dependencies {
    Dependencies {
        environment: BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(home.to_owned()),
        clock,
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

/// Lock-free actor-backed JSON-RPC line client correlating concurrent calls by
/// request ID with zero mutexes held across `.await`.
#[derive(Clone)]
struct JsonRpcClient {
    cmd_tx: mpsc::UnboundedSender<RpcCommand>,
    brick: String,
}

enum RpcCommand {
    Call {
        id: u64,
        line: String,
        reply: oneshot::Sender<String>,
    },
    Notify {
        line: String,
    },
}

impl JsonRpcClient {
    fn spawn<R, W>(reader: R, mut writer: W, brick: &str, tasks: &mut JoinSet<()>) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<RpcCommand>();
        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<String>();

        tasks.spawn(async move {
            while let Some(mut line) = write_rx.recv().await {
                if !line.ends_with('\n') {
                    line.push('\n');
                }
                if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err()
                {
                    break;
                }
            }
            let _ = writer.shutdown().await;
        });

        tasks.spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            let mut pending: BTreeMap<u64, oneshot::Sender<String>> = BTreeMap::new();
            loop {
                tokio::select! {
                    cmd = cmd_rx.recv() => match cmd {
                        Some(RpcCommand::Call { id, line, reply }) => {
                            pending.insert(id, reply);
                            if write_tx.send(line).is_err() {
                                break;
                            }
                        }
                        Some(RpcCommand::Notify { line }) => {
                            if write_tx.send(line).is_err() {
                                break;
                            }
                        }
                        None => break,
                    },
                    next = lines.next_line() => match next {
                        Ok(Some(line)) => {
                            if let Ok(parsed) = serde_json::from_str::<Value>(&line) {
                                let maybe_id = parsed.get("id").and_then(|v| {
                                    v.as_u64()
                                        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                                });
                                if let Some(id) = maybe_id
                                    && let Some(tx) = pending.remove(&id)
                                {
                                    let _ = tx.send(line);
                                }
                            }
                        }
                        Ok(None) | Err(_) => break,
                    },
                }
            }
            drop(write_tx);
        });

        Self {
            cmd_tx,
            brick: brick.to_owned(),
        }
    }

    async fn call_raw(&self, id: u64, line: String) -> Result<String, MicroError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(RpcCommand::Call {
                id,
                line,
                reply: tx,
            })
            .map_err(|_| MicroError::WorkerFailed {
                brick: self.brick.clone(),
                detail: format!("JSON-RPC driver closed before request {id}"),
            })?;
        rx.await.map_err(|_| MicroError::WorkerFailed {
            brick: self.brick.clone(),
            detail: format!("JSON-RPC peer closed before reply {id}"),
        })
    }

    async fn call_method(
        &self,
        id: u64,
        method: &str,
        params: &Value,
    ) -> Result<Value, MicroError> {
        let line = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();
        let raw = self.call_raw(id, line).await?;
        let parsed: Value = serde_json::from_str(&raw).map_err(|source| MicroError::Json {
            context: format!("{}: parsing reply to `{method}`", self.brick),
            source,
        })?;
        if let Some(err) = parsed.get("error") {
            return Err(MicroError::WorkerFailed {
                brick: self.brick.clone(),
                detail: format!("JSON-RPC `{method}` returned error: {err}"),
            });
        }
        Ok(parsed)
    }

    fn notify(&self, line: String) -> Result<(), MicroError> {
        self.cmd_tx
            .send(RpcCommand::Notify { line })
            .map_err(|_| MicroError::WorkerFailed {
                brick: self.brick.clone(),
                detail: "JSON-RPC driver closed before notification".to_owned(),
            })
    }
}

/// Drives real `goodfetch-engine::Engine` JSON-RPC `engine.info` calls under an
/// independent open-loop arrival schedule across a lock-free multiplexed connection.
async fn run_daemon_rpc_trial(
    offsets_ns: &[u64],
    concurrency: usize,
) -> Result<Vec<ArrivalSample>, MicroError> {
    let home = create_temp_home("creating temp home for daemon-rpc open-loop")?;
    let engine = build_bench_engine("open-loop/daemon-rpc")?;
    let (network, dialer) = transport::in_memory();
    let deps = bench_engine_dependencies(home.path(), paused_epoch_clock());

    let mut bg_set = JoinSet::new();
    bg_set.spawn(async move {
        let _ = engine.run_attached(Network::InMemory(network), deps).await;
    });

    let (reader, writer) = dialer
        .connect()
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: "open-loop/daemon-rpc".to_owned(),
            detail: format!("dialing engine failed: {err}"),
        })?
        .split();
    let client = JsonRpcClient::spawn(reader, writer, "open-loop/daemon-rpc", &mut bg_set);
    let _ = client.call_raw(0, hello_json_line()).await?;

    let concurrency_gate = Arc::new(Semaphore::new(concurrency.clamp(1, 32)));
    let origin = now_instant();
    let in_flight = Arc::new(InFlightCounter::default());
    let mut requests_set: JoinSet<Result<ArrivalSample, MicroError>> = JoinSet::new();

    for (index, &scheduled_ns) in offsets_ns.iter().enumerate() {
        let target_instant = origin + Duration::from_nanos(scheduled_ns);
        tokio::time::sleep_until(tokio::time::Instant::from_std(target_instant)).await;

        let depth = in_flight.enter();
        let client_ref = client.clone();
        let gate_ref = Arc::clone(&concurrency_gate);
        let in_flight_ref = Arc::clone(&in_flight);
        let req_id = u64::try_from(index).unwrap_or(0) + 1;

        requests_set.spawn(async move {
            let _permit =
                gate_ref
                    .acquire_owned()
                    .await
                    .map_err(|err| MicroError::WorkerFailed {
                        brick: "open-loop/daemon-rpc".to_owned(),
                        detail: format!("daemon-rpc concurrency semaphore closed: {err}"),
                    })?;
            let started_ns = duration_to_ns(origin.elapsed());
            let line = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{req_id},\"method\":\"engine.info\",\"params\":{{}}}}"
            );
            let reply = client_ref.call_raw(req_id, line).await?;
            let finished_ns = duration_to_ns(origin.elapsed());
            in_flight_ref.leave();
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

    drop(client);
    drop(dialer);
    bg_set.abort_all();
    while bg_set.join_next().await.is_some() {}
    Ok(samples)
}

async fn setup_mcp_client(
    dialer: &InMemoryDialer,
    bg_set: &mut JoinSet<()>,
) -> Result<JsonRpcClient, MicroError> {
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

    let (cli_rx, cli_tx) = tokio::io::split(client_io);
    let client = JsonRpcClient::spawn(cli_rx, cli_tx, "open-loop/goodfetch-mcp", bg_set);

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
    let _ = client.call_raw(0, init_req.to_string()).await?;
    let initialized_notif = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    client.notify(initialized_notif.to_string())?;
    Ok(client)
}

/// Drives real `goodfetch-mcp::server::McpServer` backed by a real
/// `goodfetch-engine::Engine` over `goodfetch_mcp::transports::serve_io` with
/// open-loop MCP `tools/list` arrivals.
async fn run_mcp_trial(
    offsets_ns: &[u64],
    concurrency: usize,
) -> Result<Vec<ArrivalSample>, MicroError> {
    let home = create_temp_home("creating temp home for goodfetch-mcp open-loop")?;
    let engine = build_bench_engine("open-loop/goodfetch-mcp")?;
    let (network, dialer) = transport::in_memory();
    let deps = bench_engine_dependencies(home.path(), paused_epoch_clock());

    let mut bg_set = JoinSet::new();
    bg_set.spawn(async move {
        let _ = engine.run_attached(Network::InMemory(network), deps).await;
    });

    let client = setup_mcp_client(&dialer, &mut bg_set).await?;
    let concurrency_gate = Arc::new(Semaphore::new(concurrency.clamp(1, 32)));
    let origin = now_instant();
    let in_flight = Arc::new(InFlightCounter::default());
    let mut requests_set: JoinSet<Result<ArrivalSample, MicroError>> = JoinSet::new();

    for (index, &scheduled_ns) in offsets_ns.iter().enumerate() {
        let target_instant = origin + Duration::from_nanos(scheduled_ns);
        tokio::time::sleep_until(tokio::time::Instant::from_std(target_instant)).await;

        let depth = in_flight.enter();
        let client_ref = client.clone();
        let gate_ref = Arc::clone(&concurrency_gate);
        let in_flight_ref = Arc::clone(&in_flight);
        let req_id = u64::try_from(index).unwrap_or(0) + 1;

        requests_set.spawn(async move {
            let _permit =
                gate_ref
                    .acquire_owned()
                    .await
                    .map_err(|err| MicroError::WorkerFailed {
                        brick: "open-loop/goodfetch-mcp".to_owned(),
                        detail: format!("goodfetch-mcp concurrency semaphore closed: {err}"),
                    })?;
            let started_ns = duration_to_ns(origin.elapsed());
            let line = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{req_id},\"method\":\"tools/list\",\"params\":{{}}}}"
            );
            let reply = client_ref.call_raw(req_id, line).await?;
            let finished_ns = duration_to_ns(origin.elapsed());
            in_flight_ref.leave();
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

    drop(client);
    drop(dialer);
    bg_set.abort_all();
    while bg_set.join_next().await.is_some() {}
    Ok(samples)
}

struct DaemonPick;

impl Succession for DaemonPick {
    fn is_pick(&self) -> bool {
        true
    }

    fn begin_handover(&self) -> Box<dyn Send> {
        Box::new(())
    }
}

fn in_memory_daemon_listener(path: &str) -> (DaemonListener, InMemoryDialer) {
    let (network, dialer) = transport::in_memory();
    let (listener, _) = Network::InMemory(network)
        .listen(Path::new(path))
        .expect("invariant: in-memory daemon listener binds");
    (listener, dialer)
}

struct LiveViewArrival {
    request_index: u64,
    scheduled_at_ns: u64,
    depth: u64,
}

struct LiveViewInFlight {
    request_index: u64,
    scheduled_at_ns: u64,
    started_at_ns: u64,
    depth: u64,
}

/// Real `goodfetch_engine::live_view::FrameSource` driven by an open-loop
/// arrival queue and paced by viewer acknowledgments so every scheduled frame
/// traverses `goodfetch_engine::live_view::LiveView` and WebSocket delivery.
struct ScheduledLiveViewSource {
    arrivals_rx: mpsc::UnboundedReceiver<LiveViewArrival>,
    in_flight_tx: mpsc::UnboundedSender<LiveViewInFlight>,
    ack_gate: Arc<Semaphore>,
    started_tx: Option<oneshot::Sender<()>>,
    origin: Instant,
    payload: String,
}

impl FrameSource for ScheduledLiveViewSource {
    fn tier(&self) -> LiveViewTier {
        LiveViewTier::Screencast
    }

    fn start<'a>(
        &'a mut self,
        _page: &'a PageId,
        _size: FrameSize,
    ) -> Watching<'a, Result<(), WatchFailure>> {
        if let Some(tx) = self.started_tx.take() {
            let _ = tx.send(());
        }
        Box::pin(async { Ok(()) })
    }

    fn next(&mut self) -> Watching<'_, Result<SourceFrame, WatchFailure>> {
        Box::pin(async move {
            let permit = self
                .ack_gate
                .acquire()
                .await
                .map_err(|_| WatchFailure::ViewerGone)?;
            permit.forget();
            let arrival = self
                .arrivals_rx
                .recv()
                .await
                .ok_or(WatchFailure::ViewerGone)?;
            let started_at_ns = duration_to_ns(self.origin.elapsed());
            let _ = self.in_flight_tx.send(LiveViewInFlight {
                request_index: arrival.request_index,
                scheduled_at_ns: arrival.scheduled_at_ns,
                started_at_ns,
                depth: arrival.depth,
            });
            Ok(SourceFrame {
                width: 1280.0,
                height: 720.0,
                data: self.payload.clone(),
            })
        })
    }

    fn stop(&mut self) -> Watching<'_, ()> {
        Box::pin(async {})
    }
}

struct BenchWatchedSessions {
    session_id: SessionId,
    tabs: watch::Receiver<Vec<PageId>>,
    #[expect(
        clippy::disallowed_types,
        reason = "one-shot synchronous handoff of FrameSource into LiveView::watch outside loom scope"
    )]
    source: std::sync::Mutex<Option<Box<dyn FrameSource>>>,
}

impl WatchedSessions for BenchWatchedSessions {
    fn watch(&self, session: &SessionId) -> Option<WatchedSession> {
        if session != &self.session_id {
            return None;
        }
        let source = self.source.lock().ok()?.take()?;
        Some(WatchedSession {
            tabs: self.tabs.clone(),
            sources: vec![source],
        })
    }
}

type LiveViewSocket = tokio_tungstenite::WebSocketStream<
    tokio::io::Join<transport::ConnectionReader, transport::ConnectionWriter>,
>;

fn spawn_live_view_daemon(
    home: &Path,
    watched: Arc<BenchWatchedSessions>,
    bg_set: &mut JoinSet<()>,
) -> Result<(InMemoryDialer, InMemoryDialer), MicroError> {
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").expect("invariant: valid semver"),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(Contribution::new("bench-live-view").with_watched_sessions(watched));
    let engine = Engine::new(identity, &composition).map_err(|err| MicroError::WorkerFailed {
        brick: "open-loop/live-view".to_owned(),
        detail: format!("failed to compose LiveView bench engine: {err}"),
    })?;

    let (daemon_listener, daemon_dialer) = in_memory_daemon_listener("open-loop-live-view-rpc");
    let (live_view_listener, live_view_dialer) = in_memory_daemon_listener("open-loop-live-view");
    let address: SocketAddr = LIVE_VIEW_ADDRESS
        .parse()
        .expect("invariant: literal loopback socket address");
    let deps = bench_engine_dependencies(home, Clock::system());

    bg_set.spawn(async move {
        let options = DaemonOptions {
            token: LIVE_VIEW_TOKEN.to_owned(),
            endpoint: DaemonEndpoint::Unix("open-loop-live-view-rpc".into()),
            pid: std::process::id(),
            idle_timeout: Duration::from_millis(50),
            keep_alive: false,
            holds: Holds::new(),
            succession: Arc::new(DaemonPick),
            drain: Drain {
                asked: None,
                grace: Duration::from_millis(50),
            },
            install: None,
            ops: Ops::default(),
            websocket: None,
            accounts: None,
            live_view: Some(LiveViewAt::Address(live_view_listener, address)),
            http_listener: None,
        };
        let _ = engine.run_daemon(daemon_listener, deps, options).await;
    });
    Ok((daemon_dialer, live_view_dialer))
}

async fn connect_live_view_viewer(dialer: &InMemoryDialer) -> Result<LiveViewSocket, MicroError> {
    let (reader, writer) = dialer
        .connect()
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: "open-loop/live-view".to_owned(),
            detail: format!("dialing LiveView daemon failed: {err}"),
        })?
        .split();
    let request = http::Request::builder()
        .uri(format!("ws://{LIVE_VIEW_ADDRESS}{CHANNEL_PATH}"))
        .header("Host", LIVE_VIEW_ADDRESS)
        .header("Origin", format!("http://{LIVE_VIEW_ADDRESS}"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key())
        .body(())
        .expect("invariant: literal WebSocket upgrade request");
    let (mut socket, _) = tokio_tungstenite::client_async(request, tokio::io::join(reader, writer))
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: "open-loop/live-view".to_owned(),
            detail: format!("LiveView WebSocket handshake failed: {err}"),
        })?;
    let open = json!({
        "kind": "open",
        "token": LIVE_VIEW_TOKEN,
        "session": LIVE_VIEW_SESSION,
        "screen": { "width": 1280, "height": 720, "device_pixel_ratio": 1.0 },
    });
    socket
        .send(Message::text(open.to_string()))
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: "open-loop/live-view".to_owned(),
            detail: format!("LiveView open send failed: {err}"),
        })?;
    Ok(socket)
}

async fn collect_live_view_frames(
    socket: &mut LiveViewSocket,
    expected: usize,
    origin: Instant,
    in_flight_rx: &mut mpsc::UnboundedReceiver<LiveViewInFlight>,
    in_flight: &InFlightCounter,
    ack_gate: &Semaphore,
) -> Result<Vec<ArrivalSample>, MicroError> {
    let mut samples = Vec::with_capacity(expected);
    while samples.len() < expected {
        let Some(Ok(message)) = socket.next().await else {
            return Err(MicroError::WorkerFailed {
                brick: "open-loop/live-view".to_owned(),
                detail: format!(
                    "LiveView WebSocket closed after {} of {expected} frames",
                    samples.len()
                ),
            });
        };
        let Message::Text(text) = message else {
            continue;
        };
        let parsed: Value =
            serde_json::from_str(text.as_str()).map_err(|source| MicroError::Json {
                context: "parsing LiveView engine message".to_owned(),
                source,
            })?;
        match parsed.get("kind").and_then(Value::as_str) {
            Some("frame") => {
                let finished_ns = duration_to_ns(origin.elapsed());
                let ack = json!({ "kind": "acknowledge", "frame": parsed["frame"] });
                socket
                    .send(Message::text(ack.to_string()))
                    .await
                    .map_err(|err| MicroError::WorkerFailed {
                        brick: "open-loop/live-view".to_owned(),
                        detail: format!("LiveView acknowledge send failed: {err}"),
                    })?;
                let meta = in_flight_rx
                    .recv()
                    .await
                    .ok_or_else(|| MicroError::WorkerFailed {
                        brick: "open-loop/live-view".to_owned(),
                        detail: "missing LiveView in-flight metadata for delivered frame"
                            .to_owned(),
                    })?;
                in_flight.leave();
                ack_gate.add_permits(1);
                std::hint::black_box(parsed["data"].as_str().map_or(0, str::len));
                samples.push(ArrivalSample::from_timestamps(
                    meta.request_index,
                    meta.scheduled_at_ns,
                    meta.started_at_ns,
                    finished_ns,
                    meta.depth,
                    None,
                ));
            }
            Some("error") => {
                return Err(MicroError::WorkerFailed {
                    brick: "open-loop/live-view".to_owned(),
                    detail: format!("LiveView daemon returned error: {parsed}"),
                });
            }
            _ => {}
        }
    }
    Ok(samples)
}

/// Drives open-loop Live view frame arrivals through a real `Engine::run_daemon`
/// with `LiveViewAt::Address`, `WatchedSessions`, and a real `tokio_tungstenite`
/// WebSocket viewer acknowledging each frame.
async fn run_live_view_trial(offsets_ns: &[u64]) -> Result<Vec<ArrivalSample>, MicroError> {
    let home = create_temp_home("creating temp home for live-view open-loop")?;
    let (arrivals_tx, arrivals_rx) = mpsc::unbounded_channel();
    let (in_flight_tx, mut in_flight_rx) = mpsc::unbounded_channel();
    let ack_gate = Arc::new(Semaphore::new(1));
    let (started_tx, started_rx) = oneshot::channel();
    let origin = now_instant();

    let source = ScheduledLiveViewSource {
        arrivals_rx,
        in_flight_tx,
        ack_gate: Arc::clone(&ack_gate),
        started_tx: Some(started_tx),
        origin,
        payload: "A".repeat(24 * 1024),
    };
    let (_tabs_tx, tabs_rx) = watch::channel(vec![PageId("page-live-bench".to_owned())]);
    #[expect(
        clippy::disallowed_types,
        reason = "one-shot synchronous handoff of FrameSource into LiveView::watch outside loom scope"
    )]
    let watched = Arc::new(BenchWatchedSessions {
        session_id: SessionId(LIVE_VIEW_SESSION.to_owned()),
        tabs: tabs_rx,
        source: std::sync::Mutex::new(Some(Box::new(source))),
    });

    let mut bg_set = JoinSet::new();
    let (_daemon_dialer, live_view_dialer) =
        spawn_live_view_daemon(home.path(), watched, &mut bg_set)?;
    let mut socket = connect_live_view_viewer(&live_view_dialer).await?;

    started_rx.await.map_err(|_| MicroError::WorkerFailed {
        brick: "open-loop/live-view".to_owned(),
        detail: "LiveView FrameSource never started".to_owned(),
    })?;

    let in_flight = Arc::new(InFlightCounter::default());
    let schedule_origin = now_instant();
    let offsets_owned = offsets_ns.to_vec();
    let in_flight_sched = Arc::clone(&in_flight);
    let mut sched_set = JoinSet::new();
    sched_set.spawn(async move {
        for (index, scheduled_ns) in offsets_owned.into_iter().enumerate() {
            let target_instant = schedule_origin + Duration::from_nanos(scheduled_ns);
            tokio::time::sleep_until(tokio::time::Instant::from_std(target_instant)).await;
            let depth = in_flight_sched.enter();
            let scheduled_from_origin = duration_to_ns(
                target_instant
                    .checked_duration_since(origin)
                    .unwrap_or_default(),
            );
            if arrivals_tx
                .send(LiveViewArrival {
                    request_index: u64::try_from(index).unwrap_or(0),
                    scheduled_at_ns: scheduled_from_origin,
                    depth,
                })
                .is_err()
            {
                break;
            }
        }
    });

    let mut samples = collect_live_view_frames(
        &mut socket,
        offsets_ns.len(),
        origin,
        &mut in_flight_rx,
        &in_flight,
        &ack_gate,
    )
    .await?;

    let _ = socket.close(None).await;
    while sched_set.join_next().await.is_some() {}
    bg_set.abort_all();
    while bg_set.join_next().await.is_some() {}
    samples.sort_by_key(|s| s.request_index);
    Ok(samples)
}

#[derive(Clone, Default)]
struct BenchPoolPages(Arc<OnceLock<Arc<dyn BrowserPages>>>);

impl HandlerPages for BenchPoolPages {
    fn value(&self, _run: &RunId, _session: &SessionId) -> PageValue {
        PageValue::empty()
    }

    fn observer(&self, _run: &RunId, _session: &SessionId) -> Option<Observer> {
        None
    }

    fn opened(&self, pages: Arc<dyn BrowserPages>) {
        let _ = self.0.set(pages);
    }
}

struct NoBlockClassifier;

impl BlockClassifier for NoBlockClassifier {
    fn classify(&self, _response: &PageResponse, _party: Party, _markup: &str) -> Option<Block> {
        None
    }

    fn markers(&self, _status: u16) -> Vec<&'static str> {
        Vec::new()
    }
}

async fn setup_collie_pool_session(
    home: &Path,
    bg_set: &mut JoinSet<()>,
) -> Result<(JsonRpcClient, InMemoryDialer, String), MicroError> {
    let (launcher, started) = Launcher::scripted(Some(std::process::id()));
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").expect("invariant: valid semver"),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_page::contribution_with(
            (Vec::new(), launcher),
            BenchPoolPages::default(),
            Arc::new(NoBlockClassifier),
        ));
    let engine = Engine::new(identity, &composition).map_err(|err| MicroError::WorkerFailed {
        brick: "open-loop/collie-pool".to_owned(),
        detail: format!("failed to compose Collie pool engine: {err}"),
    })?;

    let (network, dialer) = transport::in_memory();
    let deps = bench_engine_dependencies(home, Clock::system());
    bg_set.spawn(async move {
        let _ = engine.run_attached(Network::InMemory(network), deps).await;
    });
    bg_set.spawn(async move {
        serve_scripted_browsers(started).await;
    });

    let (reader, writer) = dialer
        .connect()
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: "open-loop/collie-pool".to_owned(),
            detail: format!("dialing Collie pool engine failed: {err}"),
        })?
        .split();
    let client = JsonRpcClient::spawn(reader, writer, "open-loop/collie-pool", bg_set);

    let _ = client.call_raw(0, hello_json_line()).await?;
    let _ = client
        .call_method(
            1,
            "run.start",
            &json!({ "run_id": "open-loop-collie-pool", "settings": {} }),
        )
        .await?;
    let session_reply = client
        .call_method(
            2,
            "run.new_session",
            &json!({ "run_id": "open-loop-collie-pool" }),
        )
        .await?;
    let session_id = session_reply["result"]["session_id"]
        .as_str()
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: "open-loop/collie-pool".to_owned(),
            detail: format!("run.new_session missing session_id: {session_reply}"),
        })?
        .to_owned();
    Ok((client, dialer, session_id))
}

/// Drives open-loop arrivals against Collie's real browser/session pool
/// (`goodfetch-engine::Engine` + `goodfetch_page::contribution_with` +
/// `Launcher::scripted`), opening and closing pooled pages via real
/// `run.new_session` -> `session.new_page` -> `page.close` RPCs.
async fn run_collie_pool_trial(
    offsets_ns: &[u64],
    concurrency: usize,
) -> Result<Vec<ArrivalSample>, MicroError> {
    let home = create_temp_home("creating temp home for collie-pool open-loop")?;
    let mut bg_set = JoinSet::new();
    let (client, dialer, session_id) = setup_collie_pool_session(home.path(), &mut bg_set).await?;

    let concurrency_gate = Arc::new(Semaphore::new(concurrency.clamp(1, 8)));
    let origin = now_instant();
    let in_flight = Arc::new(InFlightCounter::default());
    let mut requests_set: JoinSet<Result<ArrivalSample, MicroError>> = JoinSet::new();

    for (index, &scheduled_ns) in offsets_ns.iter().enumerate() {
        let target_instant = origin + Duration::from_nanos(scheduled_ns);
        tokio::time::sleep_until(tokio::time::Instant::from_std(target_instant)).await;

        let depth = in_flight.enter();
        let client_ref = client.clone();
        let session_ref = session_id.clone();
        let gate_ref = Arc::clone(&concurrency_gate);
        let in_flight_ref = Arc::clone(&in_flight);
        let base_id = 10 + u64::try_from(index).unwrap_or(0) * 2;

        requests_set.spawn(async move {
            let _permit =
                gate_ref
                    .acquire_owned()
                    .await
                    .map_err(|err| MicroError::WorkerFailed {
                        brick: "open-loop/collie-pool".to_owned(),
                        detail: format!("collie-pool semaphore closed: {err}"),
                    })?;
            let started_ns = duration_to_ns(origin.elapsed());
            let opened = client_ref
                .call_method(
                    base_id,
                    "session.new_page",
                    &json!({ "session_id": session_ref }),
                )
                .await?;
            let page_id = opened["result"]["page_id"]
                .as_str()
                .ok_or_else(|| MicroError::WorkerFailed {
                    brick: "open-loop/collie-pool".to_owned(),
                    detail: format!("session.new_page missing page_id: {opened}"),
                })?
                .to_owned();
            let closed = client_ref
                .call_method(base_id + 1, "page.close", &json!({ "page_id": page_id }))
                .await?;
            let finished_ns = duration_to_ns(origin.elapsed());
            in_flight_ref.leave();
            std::hint::black_box(closed);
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

    let finish_id = 10 + u64::try_from(offsets_ns.len()).unwrap_or(0) * 2 + 10;
    let _ = client
        .call_method(
            finish_id,
            "run.finish",
            &json!({ "run_id": "open-loop-collie-pool" }),
        )
        .await;
    drop(client);
    drop(dialer);
    bg_set.abort_all();
    while bg_set.join_next().await.is_some() {}
    Ok(samples)
}

async fn serve_scripted_browsers(mut launched: ScriptedBrowsers) {
    let mut browsers = FuturesUnordered::new();
    loop {
        tokio::select! {
            pipe = launched.next() => match pipe {
                Some(pipe) => browsers.push(serve_scripted_browser_pipe(pipe)),
                None => break,
            },
            Some(()) = browsers.next(), if !browsers.is_empty() => {}
        }
    }
    while browsers.next().await.is_some() {}
}

struct ScriptedCdpCounters {
    context: u64,
    target: u64,
    world: u64,
}

impl Default for ScriptedCdpCounters {
    fn default() -> Self {
        Self {
            context: 1,
            target: 1,
            world: 1,
        }
    }
}

fn scripted_cdp_result(method: &str, msg: &Value, counters: &mut ScriptedCdpCounters) -> Value {
    match method {
        "Browser.getVersion" => json!({
            "protocolVersion": "1.3",
            "product": "Scripted/1.0",
            "revision": "0",
            "userAgent": "Scripted",
            "jsVersion": "0",
        }),
        "Target.getBrowserContexts" => json!({
            "browserContextIds": [],
            "defaultBrowserContextId": "context-0",
        }),
        "Target.createBrowserContext" => {
            let cid = format!("context-{}", counters.context);
            counters.context += 1;
            json!({ "browserContextId": cid })
        }
        "Target.createTarget" => {
            let tid = format!("target-{}", counters.target);
            counters.target += 1;
            json!({ "targetId": tid })
        }
        "Target.attachToTarget" => {
            let tid = msg["params"]["targetId"].as_str().unwrap_or("target-1");
            json!({ "sessionId": format!("session-{tid}") })
        }
        "Target.closeTarget" => json!({ "success": true }),
        "Page.getFrameTree" => json!({
            "frameTree": {
                "frame": {
                    "id": "frame-root",
                    "loaderId": "loader-0",
                    "url": "about:blank",
                    "domainAndRegistry": "",
                    "securityOrigin": "null",
                    "mimeType": "text/html",
                    "adFrameStatus": { "adFrameType": "none" },
                    "secureContextType": "InsecureScheme",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": [],
                }
            }
        }),
        "Page.createIsolatedWorld" => {
            let wid = counters.world;
            counters.world += 1;
            json!({ "executionContextId": wid })
        }
        "Page.addScriptToEvaluateOnNewDocument" => json!({ "identifier": "script-1" }),
        "Page.navigate" => {
            let url = msg["params"]["url"].as_str().unwrap_or_default();
            if url.starts_with("chrome://") {
                json!({ "frameId": "frame-root" })
            } else {
                json!({ "frameId": "frame-root", "loaderId": "loader-1" })
            }
        }
        "DOM.getDocument" => json!({
            "root": {
                "nodeId": 1,
                "backendNodeId": 1,
                "nodeType": 9,
                "nodeName": "#document",
                "localName": "",
                "nodeValue": "",
                "documentURL": "about:blank",
                "baseURL": "about:blank",
            }
        }),
        "DOM.getOuterHTML" => json!({ "outerHTML": "<!doctype html><html><body></body></html>" }),
        "Runtime.evaluate" => {
            let expr = msg["params"]["expression"].as_str().unwrap_or_default();
            if expr.contains("navigator.userAgentData") {
                json!({
                    "result": {
                        "type": "object",
                        "value": {
                            "brands": [],
                            "fullVersionList": [],
                            "platform": "Linux",
                            "platformVersion": "",
                            "architecture": "",
                            "model": "",
                            "mobile": false,
                        }
                    }
                })
            } else {
                json!({ "result": { "type": "undefined" } })
            }
        }
        "Runtime.callFunctionOn" => {
            json!({ "result": { "type": "object", "value": { "value": "ok" } } })
        }
        "Network.getCookies" => json!({ "cookies": [] }),
        _ => json!({}),
    }
}

async fn serve_scripted_browser_pipe(mut io: DuplexStream) {
    let mut framer = Framer::default();
    let mut buf = vec![0u8; 64 * 1024];
    let mut counters = ScriptedCdpCounters::default();
    loop {
        while let Some(frame) = framer
            .next_frame()
            .expect("invariant: goodfetch-cdp client writes valid frames")
        {
            let Ok(msg) = serde_json::from_slice::<Value>(&frame) else {
                return;
            };
            let id = msg.get("id").cloned().unwrap_or_else(|| json!(0));
            let session_id = msg.get("sessionId").cloned();
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let result = scripted_cdp_result(method, &msg, &mut counters);
            let mut reply_obj = json!({ "id": id, "result": result });
            if let Some(sid) = session_id.as_ref() {
                reply_obj["sessionId"] = sid.clone();
            }
            let mut reply =
                serde_json::to_vec(&reply_obj).expect("invariant: CDP reply serializes");
            reply.push(0);
            if io.write_all(&reply).await.is_err() {
                return;
            }
            if method == "Page.navigate"
                && let Some(sid) = session_id
            {
                let events = [
                    json!({
                        "method": "Page.lifecycleEvent",
                        "sessionId": sid,
                        "params": {
                            "frameId": "frame-root",
                            "loaderId": "loader-1",
                            "name": "load",
                            "timestamp": 0.0,
                        },
                    }),
                    json!({
                        "method": "Page.loadEventFired",
                        "sessionId": sid,
                        "params": { "timestamp": 0.0 },
                    }),
                ];
                for event in events {
                    let mut encoded =
                        serde_json::to_vec(&event).expect("invariant: CDP event serializes");
                    encoded.push(0);
                    if io.write_all(&encoded).await.is_err() {
                        return;
                    }
                }
            }
        }
        match io.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => framer.push(&buf[..n]),
        }
    }
}

/// Typed `MemoryTables` table storing each domain's `next_allowed` timestamp so
/// `Politeness::own` persists delay state across `take()` calls.
#[derive(Default)]
struct DelayTable(BTreeMap<String, SystemTime>);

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

    fn load_from(tables: &MemoryTables, key: &Self::Key, _reads: Self::Reads) -> Self {
        let next_allowed = tables
            .get::<DelayTable>()
            .and_then(|table| table.0.get(key).copied());
        Self { next_allowed }
    }

    fn save_to(&self, tables: &mut MemoryTables, key: &Self::Key, _writes: &Self::Writes) {
        let table = tables.get_mut::<DelayTable>();
        match self.next_allowed {
            Some(ts) => {
                table.0.insert(key.to_owned(), ts);
            }
            None => {
                table.0.remove(key);
            }
        }
    }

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

enum PolitenessCmd {
    Take {
        domain: String,
        now: SystemTime,
        reply: oneshot::Sender<Taken>,
    },
    GiveBack {
        permit: Permit,
        now: SystemTime,
    },
}

async fn acquire_politeness_permit(
    tx: &mpsc::UnboundedSender<PolitenessCmd>,
    domain: &str,
) -> Result<(Permit, SystemTime, SystemTime), MicroError> {
    let mut earliest_allowed = now_system_time();
    let permit = loop {
        let now = now_system_time();
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(PolitenessCmd::Take {
            domain: domain.to_owned(),
            now,
            reply: reply_tx,
        })
        .map_err(|_| MicroError::WorkerFailed {
            brick: "open-loop/politeness-jitter".to_owned(),
            detail: "politeness actor channel closed".to_owned(),
        })?;
        let outcome = reply_rx.await.map_err(|_| MicroError::WorkerFailed {
            brick: "open-loop/politeness-jitter".to_owned(),
            detail: "politeness actor dropped take reply".to_owned(),
        })?;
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
    let actual_send = now_system_time();
    Ok((permit, earliest_allowed, actual_send))
}

/// Drives real multi-domain `goodfetch_engine::politeness::Politeness::own`
/// with persisted `MemoryTables` delay state under open-loop arrivals, measuring
/// both response time and Politeness delay jitter (`actual_send - earliest_allowed`).
async fn run_politeness_jitter_trial(
    offsets_ns: &[u64],
    concurrency: usize,
) -> Result<Vec<ArrivalSample>, MicroError> {
    let domain_count = concurrency.clamp(2, 4);
    let domains: Vec<String> = (0..domain_count)
        .map(|d| format!("politeness-{d}.l2-openloop.invalid"))
        .collect();

    let (_handle, mut own) = Politeness::own(&PolitenessOptions::default());
    let rule = SharedRule::new(PerDomainDelayRule {
        delay: POLITENESS_DOMAIN_DELAY,
        concurrency: 1,
    });
    let holder = Holder {
        run_id: "l2-openloop-politeness".to_owned(),
        epoch: 1,
        run_folder: PathBuf::from("l2-openloop"),
        delegates: false,
    };

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<PolitenessCmd>();
    let mut actor_set = JoinSet::new();
    actor_set.spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                PolitenessCmd::Take { domain, now, reply } => {
                    let taken = own.take(&domain, &holder, &rule, now);
                    let _ = reply.send(taken);
                }
                PolitenessCmd::GiveBack { permit, now } => {
                    let _ = own.give_back(&permit, &rule, Ending::Done, now);
                }
            }
        }
    });

    let origin = now_instant();
    let in_flight = Arc::new(InFlightCounter::default());
    let mut requests_set: JoinSet<Result<ArrivalSample, MicroError>> = JoinSet::new();

    for (index, &scheduled_ns) in offsets_ns.iter().enumerate() {
        let target_instant = origin + Duration::from_nanos(scheduled_ns);
        tokio::time::sleep_until(tokio::time::Instant::from_std(target_instant)).await;

        let depth = in_flight.enter();
        let domain = domains[index % domains.len()].clone();
        let tx = cmd_tx.clone();
        let in_flight_ref = Arc::clone(&in_flight);

        requests_set.spawn(async move {
            let started_ns = duration_to_ns(origin.elapsed());
            let (permit, earliest_allowed, actual_send) =
                acquire_politeness_permit(&tx, &domain).await?;
            let jitter_ns = actual_send
                .duration_since(earliest_allowed)
                .map_or(0, duration_to_ns);
            let _ = tx.send(PolitenessCmd::GiveBack {
                permit,
                now: actual_send,
            });
            let finished_ns = duration_to_ns(origin.elapsed());
            in_flight_ref.leave();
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
    drop(cmd_tx);
    while actor_set.join_next().await.is_some() {}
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
