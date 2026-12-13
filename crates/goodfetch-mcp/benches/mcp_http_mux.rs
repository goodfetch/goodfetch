//! On-demand MCP Streamable HTTP multiplexed `tools/call` benchmark (#4708, ADR 0071).
//!
//! Spins up a real loopback `BoundHttpServer` and opens multiple concurrent
//! Streamable HTTP MCP client sessions issuing parallel `tools/call` requests,
//! measuring multiplexed throughput and latency. Runs strictly on-demand via
//! `cargo bench -p goodfetch-mcp --bench mcp-http-mux`.
#![expect(
    clippy::print_stdout,
    reason = "on-demand MCP benchmark emits JSON summary on stdout (ADR 0071, #4708)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "on-demand MCP benchmark measures wall latency with Instant::now (ADR 0071, #4708)"
)]

use std::time::Instant;

use goodfetch_mcp::engine::{
    EngineConnector, EngineLink, EngineLinkConfig, EngineLinkError, SharedEngineConnector,
};
use goodfetch_mcp::profiles::{ProfileName, ResolvedProfile};
use goodfetch_mcp::resources::ResourceStore;
use goodfetch_mcp::server::ServerOptions;
use goodfetch_mcp::transports;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::jsonrpc::{Message, RequestId};
use rmcp::handler::client::ClientHandler;
use rmcp::model::CallToolRequestParams;
use rmcp::service::ServiceExt as _;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

const SESSIONS: usize = 4;
const CALLS_PER_SESSION: usize = 40;
const SCREENSHOT_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

#[derive(Clone, Default)]
struct BenchClient;

impl ClientHandler for BenchClient {}

struct ScriptedBenchConnector {
    tasks: TaskTracker,
}

impl EngineConnector for ScriptedBenchConnector {
    fn connect(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<EngineLink, EngineLinkError>> + Send + '_>,
    > {
        Box::pin(async move {
            let (engine_a, engine_b) = tokio::io::duplex(256 * 1024);
            self.tasks.spawn(async move {
                let (read, mut writer) = tokio::io::split(engine_b);
                let mut reader = BufReader::new(read);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let msg: Message = serde_json::from_str(line.trim())
                        .expect("invariant: valid JSON-RPC request");
                    line.clear();
                    if let Message::Request(req) = msg {
                        let response = match req.method.as_str() {
                            "hello" => hello_ok(&req.id),
                            "events.subscribe" => {
                                json!({"jsonrpc": "2.0", "id": req.id, "result": {}})
                            }
                            "page.goto" => json!({
                                "jsonrpc": "2.0",
                                "id": req.id,
                                "result": {
                                    "url": "https://bench.test/mux",
                                    "status": 200,
                                    "title": "Bench Mux"
                                }
                            }),
                            "page.formats" => json!({
                                "jsonrpc": "2.0",
                                "id": req.id,
                                "result": {
                                    "mime_type": "image/png",
                                    "data": SCREENSHOT_B64,
                                    "resource_uri": "goodfetch://runs/bench-mux/artifacts/shot.png"
                                }
                            }),
                            other => panic!("unexpected engine method `{other}`"),
                        };
                        write_line(&mut writer, &response).await;
                    }
                }
            });

            let (link, _hello) = EngineLink::connect(
                engine_a,
                EngineLinkConfig {
                    product: Product::Collie,
                    product_version: ProductVersion::parse("0.1.0")
                        .expect("invariant: valid semver"),
                    token: None,
                    live_view_base_url: None,
                },
            )
            .await?;
            Ok(link)
        })
    }
}

fn hello_ok(id: &RequestId) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocol_version": "0.1",
            "product": "collie",
            "product_version": "0.1.0",
            "engine_instance": "01benchmcphttpmux000000000"
        }
    })
}

async fn write_line<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) {
    let mut bytes = serde_json::to_vec(value).expect("invariant: JSON-RPC message serializes");
    bytes.push(b'\n');
    writer
        .write_all(&bytes)
        .await
        .expect("invariant: write line to duplex stream");
    writer
        .flush()
        .await
        .expect("invariant: flush duplex stream");
}

fn percentile_us(sorted_us: &[u64], pct: usize) -> u64 {
    if sorted_us.is_empty() {
        return 0;
    }
    let idx = (sorted_us.len().saturating_sub(1) * pct) / 100;
    sorted_us[idx]
}

async fn run_http_session(session_idx: usize, url: String, token: String) -> Vec<u64> {
    let config = StreamableHttpClientTransportConfig::with_uri(url).auth_header(token);
    let transport = StreamableHttpClientTransport::from_config(config);
    let client = BenchClient
        .serve(transport)
        .await
        .expect("invariant: connect Streamable HTTP MCP session");

    let mut session_latencies = Vec::with_capacity(CALLS_PER_SESSION);
    for call_idx in 0..CALLS_PER_SESSION {
        let (tool_name, args) = if (session_idx + call_idx).is_multiple_of(2) {
            (
                "page_goto",
                json!({ "page": "page-1", "url": "https://bench.test/mux" }),
            )
        } else {
            (
                "page_formats",
                json!({ "page": "page-1", "formats": ["screenshot"] }),
            )
        };
        let t0 = Instant::now();
        let _ = client
            .call_tool(
                CallToolRequestParams::new(tool_name)
                    .with_arguments(args.as_object().cloned().unwrap_or_default()),
            )
            .await
            .expect("invariant: HTTP tools/call succeeded");
        session_latencies.push(u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX));
    }
    let _ = client.cancel().await;
    session_latencies
}

fn main() {
    #[expect(
        deprecated,
        reason = "goodfetch-mcp configures the rustls ring crypto provider (Cargo.toml)"
    )]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let runtime = goodfetch_runtime::multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("invariant: build benchmark runtime");

    runtime.block_on(async {
        let server_tasks = TaskTracker::new();
        let engine_tasks = TaskTracker::new();
        let cancellation = CancellationToken::new();
        let token = transports::new_launch_token().expect("invariant: generate launch token");

        let profile = ResolvedProfile::for_product(Product::Collie, ProfileName::Browser);
        let options = ServerOptions {
            product: Product::Collie,
            version: "0.1.0".to_owned(),
            profile,
            resources: ResourceStore::default(),
        };
        let connector = SharedEngineConnector::new(ScriptedBenchConnector {
            tasks: engine_tasks.clone(),
        });

        let bound = transports::BoundHttpServer::bind(
            transports::HttpServerConfig {
                bind: transports::DEFAULT_HTTP_BIND
                    .parse()
                    .expect("invariant: valid loopback bind"),
                auth: transports::HttpAuth::LaunchToken(SecretString::from(token.clone())),
                tls: transports::HttpTls::Plain,
                refusals: None,
                cancellation: cancellation.clone(),
            },
            options,
            connector,
        )
        .await
        .expect("invariant: bind loopback MCP HTTP server");
        let url = bound.url().to_owned();

        server_tasks.spawn(async move {
            let _ = bound.serve().await;
        });

        let client_tasks = TaskTracker::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u64>>(SESSIONS);
        let bench_start = Instant::now();

        for session_idx in 0..SESSIONS {
            let url = url.clone();
            let token = token.clone();
            let tx = tx.clone();
            client_tasks.spawn(async move {
                let latencies = run_http_session(session_idx, url, token).await;
                let _ = tx.send(latencies).await;
            });
        }
        drop(tx);

        client_tasks.close();
        client_tasks.wait().await;
        let total_elapsed = bench_start.elapsed();

        let mut all_latencies = Vec::with_capacity(SESSIONS * CALLS_PER_SESSION);
        while let Some(mut chunk) = rx.recv().await {
            all_latencies.append(&mut chunk);
        }
        all_latencies.sort_unstable();

        let total_calls = all_latencies.len();
        assert_eq!(
            total_calls,
            SESSIONS * CALLS_PER_SESSION,
            "every multiplexed HTTP MCP session must complete all calls"
        );
        let total_calls_f64 = f64::from(u32::try_from(total_calls).expect("invariant: fits u32"));
        let summary = json!({
            "benchmark": "mcp-http-mux",
            "sessions": SESSIONS,
            "calls_per_session": CALLS_PER_SESSION,
            "total_calls": total_calls,
            "total_ms": total_elapsed.as_secs_f64() * 1_000.0,
            "throughput_rps": total_calls_f64 / total_elapsed.as_secs_f64().max(1e-9),
            "p50_us": percentile_us(&all_latencies, 50),
            "p95_us": percentile_us(&all_latencies, 95),
            "p99_us": percentile_us(&all_latencies, 99),
        });
        println!(
            "{}",
            serde_json::to_string(&summary).expect("invariant: summary serializes")
        );

        cancellation.cancel();
        server_tasks.close();
        server_tasks.wait().await;
        engine_tasks.close();
        engine_tasks.wait().await;
    });
}
