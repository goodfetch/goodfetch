//! Real workspace service targets driven by the isolated Layer 2 open-loop
//! arrival generator (specs #4143 and #4661, tickets #4169 and #4692):
//!
//! 1. `daemon-rpc`: real `goodfetch-engine::Engine` JSON-RPC `engine.info` over
//!    multiplexed in-memory connections with every reply checked for JSON-RPC
//!    `"error"` payloads.
//! 2. `goodfetch-mcp`: real `goodfetch-mcp::server::McpServer` wired to a real
//!    `goodfetch-engine::Engine` over `goodfetch_mcp::transports::serve_io`.
//! 3. `live-view`: real `goodfetch-engine::Engine::run_daemon` with
//!    `LiveViewAt::Address`, `WatchedSessions`, parameterized `ack_gate` window
//!    concurrency, and a real `tokio_tungstenite` WebSocket viewer.
//! 4. `collie-pool`: real `goodfetch-engine::Engine` composed with
//!    `goodfetch_page::contribution_with` and `Launcher::cdp_endpoint` backed
//!    by `CertifiedFakeCdp`, exercising Collie's real browser/session pool.
//! 5. `politeness-jitter`: real multi-domain `goodfetch-engine::politeness`
//!    scheduler with `MemoryTables`-persisted delay state measuring
//!    `actual_send - earliest_allowed` delay jitter.
//!
//! Every target runs the system under test on a dedicated SUT Tokio runtime
//! pinned to `sut_cores`, completely separate from the open-loop arrival pacer
//! OS thread and Generator Tokio runtime pinned to `harness_cores`.
//!
//! Size: one concern, the five real workspace service drivers and lock-free
//! JSON-RPC/actor transport helpers behind `goodfetch-bench open-loop`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt as _, StreamExt as _};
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
use goodfetch_page::page_value::{BrowserPages, HandlerPages, Observer, PageOpening, PageValue};
use goodfetch_page::{Launcher, Party};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::live_view::{CHANNEL_PATH, LiveViewTier};
use goodfetch_protocol::page::{PageId, PageResponse, SessionId};
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::{CertifiedFakeCdp, CertifiedFakeCdpWs};
use rusqlite::Connection as SqliteConnection;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::http;

use crate::bricks::ipc_runtime::hello_json_line;
use crate::open_loop::generator::{
    ArrivalOutcome, GeneratorHealthTuple, InFlightCounter, IsolatedGeneratorConfig,
    OpenLoopCorePlan, OpenLoopDriveOutcome, PacedArrival, PacerSummary, build_pinned_runtime,
    drive_isolated_open_loop, duration_to_ns, inspect_json_rpc_reply, now_instant,
    spawn_isolated_pacer,
};
use crate::open_loop::histogram::HdrHistogram;
use crate::open_loop::{
    ArrivalSample, ArrivalSchedule, OpenLoopTarget, generate_arrival_offsets_ns,
};
use crate::schema::MicroError;

const LIVE_VIEW_ADDRESS: &str = "127.0.0.1:1861";
const LIVE_VIEW_TOKEN: &str = "open-loop-live-view-token";
const LIVE_VIEW_SESSION: &str = "session-live-bench";
const POLITENESS_DOMAIN_DELAY: Duration = Duration::from_millis(12);

/// Most arrivals [`drive_isolated_open_loop`] serves at once, whatever
/// concurrency a run asks for. Each holds at most one JSON-RPC call, so a
/// queue of this length never makes a call wait for room.
const MAX_IN_FLIGHT: usize = 32;

/// Maximum supported Live view acknowledgement-gate window concurrency.
pub const MAX_LIVE_VIEW_ACK_WINDOW: usize = 64;

/// Creates an isolated temporary home directory for a benchmark engine instance.
fn create_temp_home(context: &str) -> Result<TempDir, MicroError> {
    TempDir::new().map_err(|source| MicroError::Io {
        context: context.to_owned(),
        source,
    })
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
/// arrivals using disjoint SUT and Generator runtimes pinned per `core_plan`.
///
/// # Errors
///
/// Returns [`MicroError`] if the service harness or Tokio runtime fails.
pub(crate) fn run_target_trial(
    target: OpenLoopTarget,
    schedule: ArrivalSchedule,
    requests: u64,
    concurrency: usize,
    core_plan: &OpenLoopCorePlan,
) -> Result<OpenLoopDriveOutcome, MicroError> {
    let offsets = generate_arrival_offsets_ns(schedule, requests)?;
    let sut_workers = concurrency.clamp(2, 8);
    let gen_workers = concurrency.clamp(2, 4);
    let sut_runtime = build_pinned_runtime(
        target.label(),
        "open-loop-sut",
        sut_workers,
        2,
        &core_plan.sut_cores,
    )?;
    let gen_runtime = build_pinned_runtime(
        target.label(),
        "open-loop-gen",
        gen_workers,
        2,
        &core_plan.harness_cores,
    )?;
    let gen_cfg = IsolatedGeneratorConfig::for_run(core_plan.harness_cores.clone(), offsets.len());

    match target {
        OpenLoopTarget::DaemonRpc => {
            run_daemon_rpc_trial(&sut_runtime, &gen_runtime, &offsets, concurrency, &gen_cfg)
        }
        OpenLoopTarget::GoodfetchMcp => {
            run_mcp_trial(&sut_runtime, &gen_runtime, &offsets, concurrency, &gen_cfg)
        }
        OpenLoopTarget::LiveView => run_live_view_trial_isolated(
            &sut_runtime,
            &gen_runtime,
            &offsets,
            concurrency.clamp(1, MAX_LIVE_VIEW_ACK_WINDOW),
            &gen_cfg,
        ),
        OpenLoopTarget::ColliePool => {
            run_collie_pool_trial(&sut_runtime, &gen_runtime, &offsets, concurrency, &gen_cfg)
        }
        OpenLoopTarget::PolitenessJitter => {
            run_politeness_jitter_trial(&sut_runtime, &gen_runtime, &offsets, concurrency, &gen_cfg)
        }
    }
}

/// Runs a standalone isolated Live view open-loop trial with an explicit
/// `ack_window` semaphore size strictly inside the benchmark harness (#4692).
///
/// # Errors
///
/// Returns [`MicroError`] if the daemon, WebSocket handshake, or runtimes fail.
pub fn run_live_view_trial_with_ack_window(
    offsets_ns: &[u64],
    ack_window: usize,
    core_plan: &OpenLoopCorePlan,
) -> Result<OpenLoopDriveOutcome, MicroError> {
    let sut_runtime = build_pinned_runtime(
        "open-loop/live-view",
        "open-loop-sut",
        2,
        2,
        &core_plan.sut_cores,
    )?;
    let gen_runtime = build_pinned_runtime(
        "open-loop/live-view",
        "open-loop-gen",
        2,
        2,
        &core_plan.harness_cores,
    )?;
    let gen_cfg =
        IsolatedGeneratorConfig::for_run(core_plan.harness_cores.clone(), offsets_ns.len());
    run_live_view_trial_isolated(
        &sut_runtime,
        &gen_runtime,
        offsets_ns,
        ack_window.clamp(1, MAX_LIVE_VIEW_ACK_WINDOW),
        &gen_cfg,
    )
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

/// Lock-free actor-backed JSON-RPC line client correlating concurrent calls by
/// request ID with zero mutexes held across `.await`.
#[derive(Clone)]
struct JsonRpcClient {
    cmd_tx: mpsc::Sender<RpcCommand>,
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
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<RpcCommand>(MAX_IN_FLIGHT);
        let (write_tx, mut write_rx) = mpsc::channel::<String>(MAX_IN_FLIGHT);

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
            // Tells the reader below that no pending call can be answered,
            // before a shutdown that may wait on the same failed transport.
            drop(write_rx);
            let _ = writer.shutdown().await;
        });

        tasks.spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            let mut pending: BTreeMap<u64, oneshot::Sender<String>> = BTreeMap::new();
            loop {
                // Room for the line comes before its command, so a full writer
                // holds commands back and never the replies.
                let next_command = async {
                    let room = write_tx.reserve().await.ok()?;
                    Some((room, cmd_rx.recv().await?))
                };
                tokio::select! {
                    () = write_tx.closed() => break,
                    command = next_command => match command {
                        Some((room, RpcCommand::Call { id, line, reply })) => {
                            pending.insert(id, reply);
                            room.send(line);
                        }
                        Some((room, RpcCommand::Notify { line })) => room.send(line),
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
            .await
            .map_err(|_| MicroError::WorkerFailed {
                brick: self.brick.clone(),
                detail: format!("JSON-RPC driver closed before request {id}"),
            })?;
        rx.await.map_err(|_| MicroError::WorkerFailed {
            brick: self.brick.clone(),
            detail: format!("JSON-RPC peer closed before reply {id}"),
        })
    }

    async fn call_verified_raw(&self, id: u64, line: String) -> Result<Value, MicroError> {
        let raw = self.call_raw(id, line).await?;
        inspect_json_rpc_reply(&raw).map_err(|err| MicroError::WorkerFailed {
            brick: self.brick.clone(),
            detail: format!("JSON-RPC handshake/control call {id} failed: {err}"),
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
        inspect_json_rpc_reply(&raw).map_err(|err| MicroError::WorkerFailed {
            brick: self.brick.clone(),
            detail: format!("JSON-RPC `{method}` failed: {err}"),
        })
    }

    async fn notify(&self, line: String) -> Result<(), MicroError> {
        self.cmd_tx
            .send(RpcCommand::Notify { line })
            .await
            .map_err(|_| MicroError::WorkerFailed {
                brick: self.brick.clone(),
                detail: "JSON-RPC driver closed before notification".to_owned(),
            })
    }
}

/// Drives an asynchronous request closure along an independent open-loop
/// arrival schedule (`offsets_ns`) bounded by `concurrency` using the isolated
/// OS pacer thread, recording `(scheduled_at, started_at, finished_at, queue_depth)`
/// without Coordinated Omission.
///
/// # Errors
///
/// Returns [`MicroError`] if the pacer thread, concurrency gate, or `op` fails.
pub async fn drive_open_loop<F, Fut>(
    offsets_ns: &[u64],
    concurrency: usize,
    brick: &'static str,
    mut op: F,
) -> Result<Vec<ArrivalSample>, MicroError>
where
    F: FnMut(u64) -> Fut,
    Fut: Future<Output = Result<(), MicroError>> + Send + 'static,
{
    let cfg = IsolatedGeneratorConfig::for_run(Vec::new(), offsets_ns.len());
    let outcome = drive_isolated_open_loop(offsets_ns, concurrency, brick, &cfg, |req_idx| {
        let fut = op(req_idx);
        async move {
            fut.await?;
            Ok(ArrivalOutcome::Succeeded { jitter_ns: None })
        }
    })
    .await?;
    Ok(outcome.samples)
}

async fn drive_json_rpc_open_loop(
    client: &JsonRpcClient,
    offsets_ns: &[u64],
    concurrency: usize,
    brick: &'static str,
    method: &'static str,
    config: &IsolatedGeneratorConfig,
) -> Result<OpenLoopDriveOutcome, MicroError> {
    drive_isolated_open_loop(offsets_ns, concurrency, brick, config, |req_index| {
        let client_ref = client.clone();
        let req_id = req_index + 1;
        async move {
            let line = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{req_id},\"method\":\"{method}\",\"params\":{{}}}}"
            );
            let reply = client_ref.call_raw(req_id, line).await?;
            match inspect_json_rpc_reply(&reply) {
                Ok(parsed) => {
                    std::hint::black_box(parsed);
                    Ok(ArrivalOutcome::Succeeded { jitter_ns: None })
                }
                Err(err) => Ok(ArrivalOutcome::Failed {
                    detail: format!("req_id={req_id} `{method}`: {err}"),
                }),
            }
        }
    })
    .await
}

/// Drives open-loop JSON-RPC requests over any line-delimited `AsyncRead` /
/// `AsyncWrite` transport using the isolated OS pacer thread, inspecting every
/// reply for JSON-RPC `"error"` fields and excluding errored responses from
/// success latency histograms (#4692).
///
/// # Cancel safety
///
/// Not cancel-safe. Dropping the returned future aborts the background JSON-RPC
/// reader/writer tasks in its [`JoinSet`], drops the underlying I/O transport,
/// and leaves the OS pacer thread to exit on its next tick after observing the
/// closed arrival channel; partial arrival samples are discarded.
///
/// # Errors
///
/// Returns [`MicroError`] on transport/runtime failure.
pub async fn drive_json_rpc_io_open_loop<R, W>(
    reader: R,
    writer: W,
    offsets_ns: &[u64],
    concurrency: usize,
    brick: &'static str,
    method: &'static str,
    config: &IsolatedGeneratorConfig,
) -> Result<OpenLoopDriveOutcome, MicroError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut bg_set = JoinSet::new();
    let client = JsonRpcClient::spawn(reader, writer, brick, &mut bg_set);
    let outcome =
        drive_json_rpc_open_loop(&client, offsets_ns, concurrency, brick, method, config).await;
    drop(client);
    bg_set.abort_all();
    while bg_set.join_next().await.is_some() {}
    outcome
}

fn abort_sut_tasks(sut_runtime: &tokio::runtime::Runtime, mut sut_set: JoinSet<()>) {
    sut_set.abort_all();
    sut_runtime.block_on(async { while sut_set.join_next().await.is_some() {} });
}

/// Drives real `goodfetch-engine::Engine` JSON-RPC `engine.info` calls on an
/// isolated Generator runtime and pacer thread disjoint from the SUT runtime.
fn run_daemon_rpc_trial(
    sut_runtime: &tokio::runtime::Runtime,
    gen_runtime: &tokio::runtime::Runtime,
    offsets_ns: &[u64],
    concurrency: usize,
    gen_cfg: &IsolatedGeneratorConfig,
) -> Result<OpenLoopDriveOutcome, MicroError> {
    let home = create_temp_home("creating temp home for daemon-rpc open-loop")?;
    let engine = build_bench_engine("open-loop/daemon-rpc")?;
    let (network, dialer) = transport::in_memory();
    let home_path = home.path().to_path_buf();

    let mut sut_set = JoinSet::new();
    sut_set.spawn_on(
        async move {
            let deps = bench_engine_dependencies(&home_path, paused_epoch_clock());
            let _ = engine.run_attached(Network::InMemory(network), deps).await;
        },
        sut_runtime.handle(),
    );

    let result = gen_runtime.block_on(async {
        let mut gen_bg = JoinSet::new();
        let (reader, writer) = dialer
            .connect()
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "open-loop/daemon-rpc".to_owned(),
                detail: format!("dialing engine failed: {err}"),
            })?
            .split();
        let client = JsonRpcClient::spawn(reader, writer, "open-loop/daemon-rpc", &mut gen_bg);
        let _ = client.call_verified_raw(0, hello_json_line()).await?;

        let outcome = drive_json_rpc_open_loop(
            &client,
            offsets_ns,
            concurrency,
            "open-loop/daemon-rpc",
            "engine.info",
            gen_cfg,
        )
        .await;

        drop(client);
        gen_bg.abort_all();
        while gen_bg.join_next().await.is_some() {}
        outcome
    });

    drop(dialer);
    abort_sut_tasks(sut_runtime, sut_set);
    result
}

async fn setup_mcp_sut(
    dialer: &InMemoryDialer,
    sut_set: &mut JoinSet<()>,
) -> Result<
    (
        tokio::io::ReadHalf<tokio::io::DuplexStream>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
    ),
    MicroError,
> {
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
    sut_set.spawn(async move {
        let _ = serve_io(server, srv_rx, srv_tx).await;
    });
    let (cli_rx, cli_tx) = tokio::io::split(client_io);
    Ok((cli_rx, cli_tx))
}

/// Drives real `goodfetch-mcp::server::McpServer` backed by a real
/// `goodfetch-engine::Engine` on the SUT runtime from an isolated Generator
/// runtime and OS pacer thread.
fn run_mcp_trial(
    sut_runtime: &tokio::runtime::Runtime,
    gen_runtime: &tokio::runtime::Runtime,
    offsets_ns: &[u64],
    concurrency: usize,
    gen_cfg: &IsolatedGeneratorConfig,
) -> Result<OpenLoopDriveOutcome, MicroError> {
    let home = create_temp_home("creating temp home for goodfetch-mcp open-loop")?;
    let engine = build_bench_engine("open-loop/goodfetch-mcp")?;
    let (network, dialer) = transport::in_memory();
    let home_path = home.path().to_path_buf();

    let mut sut_set = JoinSet::new();
    sut_set.spawn_on(
        async move {
            let deps = bench_engine_dependencies(&home_path, paused_epoch_clock());
            let _ = engine.run_attached(Network::InMemory(network), deps).await;
        },
        sut_runtime.handle(),
    );

    let (cli_rx, cli_tx) = match sut_runtime.block_on(setup_mcp_sut(&dialer, &mut sut_set)) {
        Ok(parts) => parts,
        Err(err) => {
            drop(dialer);
            abort_sut_tasks(sut_runtime, sut_set);
            return Err(err);
        }
    };

    let result = gen_runtime.block_on(async {
        let mut gen_bg = JoinSet::new();
        let client = JsonRpcClient::spawn(cli_rx, cli_tx, "open-loop/goodfetch-mcp", &mut gen_bg);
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
        let _ = client.call_verified_raw(0, init_req.to_string()).await?;
        let initialized_notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        client.notify(initialized_notif.to_string()).await?;

        let outcome = drive_json_rpc_open_loop(
            &client,
            offsets_ns,
            concurrency,
            "open-loop/goodfetch-mcp",
            "tools/list",
            gen_cfg,
        )
        .await;

        drop(client);
        gen_bg.abort_all();
        while gen_bg.join_next().await.is_some() {}
        outcome
    });

    drop(dialer);
    abort_sut_tasks(sut_runtime, sut_set);
    result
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

struct LiveViewInFlight {
    frame_number: u64,
    request_index: u64,
    scheduled_at_ns: u64,
    started_at_ns: u64,
    depth: u64,
}

/// Real `goodfetch_engine::live_view::FrameSource` driven by the isolated
/// open-loop pacer queue and bounded by a parameterized `ack_gate` window
/// strictly inside the benchmark harness (zero counted work added to Shared
/// path C6, #4692).
struct ScheduledLiveViewSource {
    arrivals_rx: mpsc::Receiver<PacedArrival>,
    in_flight_tx: mpsc::Sender<LiveViewInFlight>,
    ack_gate: Arc<Semaphore>,
    started_tx: Option<oneshot::Sender<()>>,
    schedule_origin: Arc<OnceLock<Instant>>,
    published_frame_seq: u64,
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
            self.published_frame_seq += 1;
            let started_at_ns = self
                .schedule_origin
                .get()
                .map_or(0, |origin| duration_to_ns(origin.elapsed()));
            let _ = self
                .in_flight_tx
                .send(LiveViewInFlight {
                    frame_number: self.published_frame_seq,
                    request_index: arrival.request_index,
                    scheduled_at_ns: arrival.scheduled_at_ns,
                    started_at_ns,
                    depth: arrival.queue_depth,
                })
                .await;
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
    sut_runtime: &tokio::runtime::Runtime,
    home: &Path,
    watched: Arc<BenchWatchedSessions>,
) -> Result<(InMemoryDialer, InMemoryDialer, JoinSet<()>), MicroError> {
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

    let mut sut_set = JoinSet::new();
    sut_set.spawn_on(
        async move {
            let options = DaemonOptions {
                token: LIVE_VIEW_TOKEN.to_owned(),
                endpoint: DaemonEndpoint::Unix("open-loop-live-view-rpc".into()),
                pid: std::process::id(),
                idle_timeout: Duration::from_millis(50),
                keep_alive: true,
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
        },
        sut_runtime.handle(),
    );
    Ok((daemon_dialer, live_view_dialer, sut_set))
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
    expected_upper_bound: usize,
    origin: Instant,
    in_flight_rx: &mut mpsc::Receiver<LiveViewInFlight>,
    in_flight: &InFlightCounter,
    ack_gate: &Semaphore,
    mut final_frame_rx: oneshot::Receiver<u64>,
) -> Result<(Vec<ArrivalSample>, u64), MicroError> {
    let mut samples = Vec::with_capacity(expected_upper_bound);
    let mut coalesced_frames = 0u64;
    let mut last_seen_frame = 0u64;
    let mut final_frame_target: Option<u64> = None;

    while final_frame_target.is_none_or(|target| last_seen_frame < target) {
        let message = tokio::select! {
            biased;
            res = &mut final_frame_rx, if final_frame_target.is_none() => {
                let target = res.unwrap_or(last_seen_frame);
                final_frame_target = Some(target);
                if last_seen_frame >= target {
                    break;
                }
                continue;
            }
            next = socket.next() => {
                let Some(Ok(message)) = next else {
                    return Err(MicroError::WorkerFailed {
                        brick: "open-loop/live-view".to_owned(),
                        detail: format!(
                            "LiveView WebSocket closed after frame {last_seen_frame} (collected {} samples, coalesced {coalesced_frames})",
                            samples.len()
                        ),
                    });
                };
                message
            }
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
                let frame_num =
                    parsed["frame"]
                        .as_u64()
                        .ok_or_else(|| MicroError::WorkerFailed {
                            brick: "open-loop/live-view".to_owned(),
                            detail: format!(
                                "LiveView frame message missing numeric frame id: {parsed}"
                            ),
                        })?;
                let ack = json!({ "kind": "acknowledge", "frame": frame_num });
                socket
                    .send(Message::text(ack.to_string()))
                    .await
                    .map_err(|err| MicroError::WorkerFailed {
                        brick: "open-loop/live-view".to_owned(),
                        detail: format!("LiveView acknowledge send failed: {err}"),
                    })?;

                // Align frame_num with in-flight metadata; when ack_window > 1,
                // intermediate frames overwritten by LiveView's latest-frame
                // backpressure are drained and their permits returned cleanly.
                let delivered_meta = loop {
                    let meta = in_flight_rx
                        .recv()
                        .await
                        .ok_or_else(|| MicroError::WorkerFailed {
                            brick: "open-loop/live-view".to_owned(),
                            detail: format!(
                                "missing LiveView in-flight metadata for delivered frame {frame_num}"
                            ),
                        })?;
                    in_flight.leave();
                    ack_gate.add_permits(1);
                    if meta.frame_number == frame_num {
                        break meta;
                    }
                    coalesced_frames += 1;
                };

                std::hint::black_box(parsed["data"].as_str().map_or(0, str::len));
                samples.push(ArrivalSample::from_timestamps(
                    delivered_meta.request_index,
                    delivered_meta.scheduled_at_ns,
                    delivered_meta.started_at_ns,
                    finished_ns,
                    delivered_meta.depth,
                    None,
                ));
                last_seen_frame = frame_num;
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
    Ok((samples, coalesced_frames))
}

fn finalize_live_view_outcome(
    mut samples: Vec<ArrivalSample>,
    coalesced_frames: u64,
    pacer_handle: std::thread::JoinHandle<crate::open_loop::generator::PacerSummary>,
) -> Result<OpenLoopDriveOutcome, MicroError> {
    let pacer = pacer_handle.join().map_err(|_| MicroError::WorkerFailed {
        brick: "open-loop/live-view".to_owned(),
        detail: "isolated LiveView pacer thread panicked".to_owned(),
    })?;
    samples.sort_by_key(|s| s.request_index);
    let mut resp_hist = HdrHistogram::default_nanos();
    for sample in &samples {
        resp_hist.record(sample.response_time_ns);
    }
    let generator_health = GeneratorHealthTuple::evaluate(
        pacer.scheduled_arrivals,
        pacer.dropped_arrivals,
        pacer.schedule_lag_histogram.value_at_percentile(99.0),
        resp_hist.value_at_percentile(99.0),
    );
    Ok(OpenLoopDriveOutcome {
        samples,
        scheduled_arrivals: pacer.scheduled_arrivals,
        errored_requests: 0,
        error_samples: Vec::new(),
        dropped_arrivals: pacer.dropped_arrivals,
        coalesced_frames,
        schedule_lag_histogram: pacer.schedule_lag_histogram,
        generator_health,
        pacer_thread_id: pacer.pacer_thread_id,
        pinning_applied: pacer.pinning_applied,
    })
}

/// Drives open-loop Live view frame arrivals on disjoint SUT and Generator
/// runtimes with a parameterized `ack_window` semaphore strictly inside the
/// benchmark harness (#4692).
fn run_live_view_trial_isolated(
    sut_runtime: &tokio::runtime::Runtime,
    gen_runtime: &tokio::runtime::Runtime,
    offsets_ns: &[u64],
    ack_window: usize,
    gen_cfg: &IsolatedGeneratorConfig,
) -> Result<OpenLoopDriveOutcome, MicroError> {
    let home = create_temp_home("creating temp home for live-view open-loop")?;
    let (arrivals_tx, arrivals_rx) = mpsc::channel::<PacedArrival>(gen_cfg.queue_capacity.max(1));
    let keep_arrivals_open = arrivals_tx.clone();
    let bounded_ack_window = ack_window.clamp(1, MAX_LIVE_VIEW_ACK_WINDOW);
    let (in_flight_tx, mut in_flight_rx) = mpsc::channel(bounded_ack_window + 1);
    let ack_gate = Arc::new(Semaphore::new(bounded_ack_window));
    let (started_tx, started_rx) = oneshot::channel();
    let schedule_origin = Arc::new(OnceLock::new());

    let source = ScheduledLiveViewSource {
        arrivals_rx,
        in_flight_tx,
        ack_gate: Arc::clone(&ack_gate),
        started_tx: Some(started_tx),
        schedule_origin: Arc::clone(&schedule_origin),
        published_frame_seq: 0,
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

    let (_daemon_dialer, live_view_dialer, sut_set) =
        spawn_live_view_daemon(sut_runtime, home.path(), watched)?;

    let mut pacer_handle_slot: Option<std::thread::JoinHandle<PacerSummary>> = None;
    let result = gen_runtime.block_on(async {
        let mut socket = connect_live_view_viewer(&live_view_dialer).await?;
        started_rx.await.map_err(|_| MicroError::WorkerFailed {
            brick: "open-loop/live-view".to_owned(),
            detail: "LiveView FrameSource never started".to_owned(),
        })?;

        let origin = now_instant();
        let _ = schedule_origin.set(origin);
        let in_flight = Arc::new(InFlightCounter::default());
        let (final_frame_tx, final_frame_rx) = oneshot::channel::<u64>();
        let pacer_handle = spawn_isolated_pacer(
            offsets_ns.to_vec(),
            origin,
            arrivals_tx,
            Arc::clone(&in_flight),
            gen_cfg.clone(),
            Some(final_frame_tx),
            "open-loop/live-view",
        )?;
        pacer_handle_slot = Some(pacer_handle);

        let (samples, coalesced_frames) = collect_live_view_frames(
            &mut socket,
            offsets_ns.len(),
            origin,
            &mut in_flight_rx,
            &in_flight,
            &ack_gate,
            final_frame_rx,
        )
        .await?;

        let _ = socket.close(None).await;
        drop(keep_arrivals_open);
        let pacer_handle = pacer_handle_slot
            .take()
            .expect("invariant: pacer handle initialized before frame collection");
        finalize_live_view_outcome(samples, coalesced_frames, pacer_handle)
    });

    // Abort SUT tasks first so `ScheduledLiveViewSource` drops `arrivals_rx`,
    // allowing the OS pacer thread to observe `Closed` and exit immediately on error.
    abort_sut_tasks(sut_runtime, sut_set);
    if let Some(pacer_handle) = pacer_handle_slot {
        let _ = pacer_handle.join();
    }
    result
}

#[derive(Clone, Default)]
struct BenchPoolPages(Arc<OnceLock<Arc<dyn BrowserPages>>>);

impl HandlerPages for BenchPoolPages {
    fn value(&self, _run: &RunId, _session: &SessionId, _opening: PageOpening<'_>) -> PageValue {
        PageValue::empty()
    }

    fn observer(
        &self,
        _run: &RunId,
        _session: &SessionId,
        _opening: PageOpening<'_>,
    ) -> Option<Observer> {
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

    fn markers(&self, _status: u16) -> &'static [&'static str] {
        &[]
    }
}

fn spawn_collie_pool_sut(
    sut_runtime: &tokio::runtime::Runtime,
    home: &Path,
) -> Result<(InMemoryDialer, CertifiedFakeCdpWs, JoinSet<()>), MicroError> {
    let fake_cdp =
        CertifiedFakeCdpWs::start(CertifiedFakeCdp::new()).map_err(|source| MicroError::Io {
            context: "starting CertifiedFakeCdp WebSocket for collie-pool open-loop".to_owned(),
            source,
        })?;
    let launcher = Launcher::cdp_endpoint(fake_cdp.url(), Some(std::process::id()));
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
    let mut sut_set = JoinSet::new();
    sut_set.spawn_on(
        async move {
            let _ = engine.run_attached(Network::InMemory(network), deps).await;
        },
        sut_runtime.handle(),
    );
    Ok((dialer, fake_cdp, sut_set))
}

async fn run_collie_pool_page_roundtrip(
    client: &JsonRpcClient,
    session_id: &str,
    base_id: u64,
) -> Result<ArrivalOutcome, MicroError> {
    let open_line = json!({
        "jsonrpc": "2.0",
        "id": base_id,
        "method": "session.new_page",
        "params": { "session_id": session_id },
    })
    .to_string();
    let open_raw = client.call_raw(base_id, open_line).await?;
    let opened = match inspect_json_rpc_reply(&open_raw) {
        Ok(val) => val,
        Err(err) => {
            return Ok(ArrivalOutcome::Failed {
                detail: format!("session.new_page id={base_id}: {err}"),
            });
        }
    };
    let Some(page_id) = opened["result"]["page_id"].as_str().map(str::to_owned) else {
        return Ok(ArrivalOutcome::Failed {
            detail: format!("session.new_page missing page_id: {opened}"),
        });
    };
    let close_line = json!({
        "jsonrpc": "2.0",
        "id": base_id + 1,
        "method": "page.close",
        "params": { "page_id": page_id },
    })
    .to_string();
    let close_raw = client.call_raw(base_id + 1, close_line).await?;
    match inspect_json_rpc_reply(&close_raw) {
        Ok(closed) => {
            std::hint::black_box(closed);
            Ok(ArrivalOutcome::Succeeded { jitter_ns: None })
        }
        Err(err) => Ok(ArrivalOutcome::Failed {
            detail: format!("page.close id={}: {err}", base_id + 1),
        }),
    }
}

/// Drives open-loop arrivals against Collie's real browser/session pool on the
/// SUT runtime from an isolated Generator runtime and OS pacer thread.
fn run_collie_pool_trial(
    sut_runtime: &tokio::runtime::Runtime,
    gen_runtime: &tokio::runtime::Runtime,
    offsets_ns: &[u64],
    concurrency: usize,
    gen_cfg: &IsolatedGeneratorConfig,
) -> Result<OpenLoopDriveOutcome, MicroError> {
    let home = create_temp_home("creating temp home for collie-pool open-loop")?;
    let (dialer, fake_cdp, sut_set) = spawn_collie_pool_sut(sut_runtime, home.path())?;

    let result = gen_runtime.block_on(async {
        let mut gen_bg = JoinSet::new();
        let (reader, writer) = dialer
            .connect()
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "open-loop/collie-pool".to_owned(),
                detail: format!("dialing Collie pool engine failed: {err}"),
            })?
            .split();
        let client = JsonRpcClient::spawn(reader, writer, "open-loop/collie-pool", &mut gen_bg);

        let _ = client.call_verified_raw(0, hello_json_line()).await?;
        let _ = client
            .call_method(
                1,
                "run.start",
                &json!({
                    "run_id": "open-loop-collie-pool",
                    "settings": { "browser": { "headless": false } }
                }),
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

        let outcome =
            drive_isolated_open_loop(
                offsets_ns,
                concurrency.clamp(1, 8),
                "open-loop/collie-pool",
                gen_cfg,
                |req_index| {
                    let client_ref = client.clone();
                    let session_ref = session_id.clone();
                    let base_id = 10 + req_index * 2;
                    async move {
                        run_collie_pool_page_roundtrip(&client_ref, &session_ref, base_id).await
                    }
                },
            )
            .await;

        let finish_id = 10 + u64::try_from(offsets_ns.len()).unwrap_or(0) * 2 + 10;
        let _ = client
            .call_method(
                finish_id,
                "run.finish",
                &json!({ "run_id": "open-loop-collie-pool" }),
            )
            .await;
        drop(client);
        gen_bg.abort_all();
        while gen_bg.join_next().await.is_some() {}
        outcome
    });

    drop(dialer);
    abort_sut_tasks(sut_runtime, sut_set);
    drop(fake_cdp);
    result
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
    tx: &mpsc::Sender<PolitenessCmd>,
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
        .await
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

/// Drives real multi-domain `goodfetch_engine::politeness::Politeness::own` on
/// the SUT runtime from an isolated Generator runtime and OS pacer thread.
fn run_politeness_jitter_trial(
    sut_runtime: &tokio::runtime::Runtime,
    gen_runtime: &tokio::runtime::Runtime,
    offsets_ns: &[u64],
    concurrency: usize,
    gen_cfg: &IsolatedGeneratorConfig,
) -> Result<OpenLoopDriveOutcome, MicroError> {
    let domain_count = concurrency.clamp(2, 4);
    let domains: Vec<String> = (0..domain_count)
        .map(|d| format!("politeness-{d}.l2-openloop.invalid"))
        .collect();

    // An arrival may queue the permit it gives back, and the next in its slot
    // its own take behind it.
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<PolitenessCmd>(2 * MAX_IN_FLIGHT);
    let mut sut_set = JoinSet::new();
    sut_set.spawn_on(
        async move {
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
        },
        sut_runtime.handle(),
    );

    let result = gen_runtime.block_on(async {
        drive_isolated_open_loop(
            offsets_ns,
            concurrency.clamp(1, MAX_IN_FLIGHT),
            "open-loop/politeness-jitter",
            gen_cfg,
            |req_idx| {
                let domain_idx = usize::try_from(req_idx).unwrap_or(0) % domains.len();
                let domain = domains[domain_idx].clone();
                let tx = cmd_tx.clone();
                async move {
                    let (permit, earliest_allowed, actual_send) =
                        acquire_politeness_permit(&tx, &domain).await?;
                    let jitter_ns = actual_send
                        .duration_since(earliest_allowed)
                        .map_or(0, duration_to_ns);
                    let _ = tx
                        .send(PolitenessCmd::GiveBack {
                            permit,
                            now: actual_send,
                        })
                        .await;
                    Ok(ArrivalOutcome::Succeeded {
                        jitter_ns: Some(jitter_ns),
                    })
                }
            },
        )
        .await
    });

    drop(cmd_tx);
    abort_sut_tasks(sut_runtime, sut_set);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_view_trial_stays_open_past_daemon_idle_timeout() {
        // Arrivals span 70 ms (> 50 ms idle_timeout); LiveView viewers do not
        // hold RPC presence, so the benchmark daemon must stay alive until all
        // scheduled frames are delivered and acknowledged.
        let offsets_ns = [0, 35_000_000, 70_000_000];
        let outcome =
            run_live_view_trial_with_ack_window(&offsets_ns, 1, &OpenLoopCorePlan::default())
                .expect("live-view trial must deliver all frames without idle disconnect");
        assert_eq!(outcome.samples.len(), offsets_ns.len());
        assert_eq!(outcome.coalesced_frames, 0);
    }

    #[test]
    fn live_view_parameterized_ack_window_completes_without_deadlock_or_drift() {
        // Burst 12 frames 250 us apart with ack_window = 4: LiveView's
        // latest-frame backpressure may coalesce intermediate frames while
        // every delivered sample retains exact request metadata and the trial
        // completes cleanly on the final frame.
        let offsets_ns: Vec<u64> = (0..12_u64).map(|i| i * 250_000).collect();
        let outcome =
            run_live_view_trial_with_ack_window(&offsets_ns, 4, &OpenLoopCorePlan::default())
                .expect("live-view trial with ack_window=4 must complete cleanly");
        assert_eq!(outcome.scheduled_arrivals, 12);
        assert_eq!(
            outcome.samples.len() as u64 + outcome.coalesced_frames,
            12,
            "every dispatched frame must be either delivered or accounted as coalesced"
        );
        assert!(
            outcome
                .samples
                .last()
                .is_some_and(|s| s.request_index == 11),
            "final scheduled frame must always be delivered"
        );
    }

    #[test]
    fn benchmark_hello_requests_collie_without_transport_framing() {
        use goodfetch_protocol::connection::{HELLO, HelloParams, Surface};
        use goodfetch_protocol::jsonrpc::{Request, RequestId};

        let message = hello_json_line();
        assert!(!message.contains(['\n', '\r']));
        let request: Request = serde_json::from_str(&message).expect("JSON-RPC request");
        assert_eq!(request.id, RequestId::Number(0));
        assert_eq!(request.method, HELLO);
        let params: HelloParams = serde_json::from_value(request.params.unwrap()).unwrap();
        assert_eq!(
            params,
            HelloParams {
                needs: Some(Product::Collie),
                ..HelloParams::new(Surface::Rust, ProductVersion::parse("0.0.0").unwrap())
            }
        );
    }

    #[test]
    fn rpc_call_fails_once_its_line_cannot_be_written_though_the_reader_stays_open() {
        goodfetch_test_support::runtime().block_on(async {
            let (reader, _open) = tokio::io::duplex(64);
            let (writer, closed) = tokio::io::duplex(64);
            drop(closed);
            let mut tasks = JoinSet::new();
            let client = JsonRpcClient::spawn(reader, writer, "test", &mut tasks);

            let call = client.call_raw(
                42,
                r#"{"jsonrpc":"2.0","id":42,"method":"engine.info"}"#.to_owned(),
            );
            let reply = tokio::time::timeout(Duration::from_secs(1), call)
                .await
                .expect("the failed write ends the call");

            assert!(
                matches!(reply, Err(MicroError::WorkerFailed { .. })),
                "{reply:?}"
            );
        });
    }

    #[test]
    fn rpc_replies_are_read_while_the_writer_and_its_queues_are_full() {
        goodfetch_test_support::runtime().block_on(async {
            let request = r#"{"jsonrpc":"2.0","id":7,"method":"engine.info"}"#;
            let answer = r#"{"jsonrpc":"2.0","id":7,"result":true}"#;
            let (io, peer) = tokio::io::duplex(64);
            let (reader, writer) = tokio::io::split(io);
            // The peer reads nothing, so the writer stalls on its second line.
            let (_unread, mut answers) = tokio::io::split(peer);
            let mut tasks = JoinSet::new();
            let client = JsonRpcClient::spawn(reader, writer, "test", &mut tasks);
            let mut call = std::pin::pin!(client.call_raw(7, request.to_owned()));
            tokio::select! {
                biased;
                early = &mut call => panic!("nothing has answered yet: {early:?}"),
                () = fill_queues(&client) => {}
            }

            answers
                .write_all(format!("{answer}\n").as_bytes())
                .await
                .expect("the pipe to the client has room");
            let reply = tokio::time::timeout(Duration::from_secs(1), call)
                .await
                .expect("the reader does not wait for the writer");

            assert_eq!(reply.expect("a reply"), answer);
        });
    }

    /// Queues notifications until the client makes one wait.
    async fn fill_queues(client: &JsonRpcClient) {
        loop {
            let notice = r#"{"jsonrpc":"2.0","method":"notice"}"#.to_owned();
            let queued = tokio::time::timeout(Duration::from_secs(1), client.notify(notice)).await;
            let Ok(accepted) = queued else { return };
            accepted.expect("the client is open");
        }
    }
}
