//! On-demand MCP stdio `tools/call` dispatch benchmark (#4708, ADR 0071).
//!
//! Exercises real `tools/call` dispatch over newline-delimited stdio framing
//! (`transports::serve_io`) against an in-process scripted engine, covering
//! both JSON tool calls (`page_goto`) and deduplicated screenshot tool calls
//! (`page_screenshot`). Runs strictly on-demand via
//! `cargo bench -p goodfetch-mcp --bench mcp-stdio-call`.
#![expect(
    clippy::print_stdout,
    reason = "on-demand MCP benchmark emits JSON summary on stdout (ADR 0071, #4708)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "on-demand MCP benchmark measures wall latency with Instant::now (ADR 0071, #4708)"
)]

use std::time::Instant;

use goodfetch_mcp::engine::{EngineLink, EngineLinkConfig};
use goodfetch_mcp::profiles::{ProfileName, ResolvedProfile};
use goodfetch_mcp::projection::{tool_result_wire_bytes, verify_zero_inline_base64_in_json};
use goodfetch_mcp::resources::ResourceStore;
use goodfetch_mcp::server::{McpServer, ServerOptions};
use goodfetch_mcp::transports;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::jsonrpc::{Message, RequestId};
use rmcp::handler::client::ClientHandler;
use rmcp::model::CallToolRequestParams;
use rmcp::service::ServiceExt as _;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio_util::task::TaskTracker;

const ITERATIONS: usize = 200;
const SCREENSHOT_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

#[derive(Clone, Default)]
struct BenchClient;

impl ClientHandler for BenchClient {}

fn hello_ok(id: &RequestId) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocol_version": "0.1",
            "product": "collie",
            "product_version": "0.1.0",
            "engine_instance": "01benchmcpstdio00000000000"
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

async fn run_scripted_engine(stream: tokio::io::DuplexStream) {
    let (read, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(read);
    let mut line = String::new();
    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
        let msg: Message =
            serde_json::from_str(line.trim()).expect("invariant: valid JSON-RPC request");
        line.clear();
        if let Message::Request(req) = msg {
            let response = match req.method.as_str() {
                "hello" => hello_ok(&req.id),
                "events.subscribe" => json!({"jsonrpc": "2.0", "id": req.id, "result": {}}),
                "page.goto" => json!({
                    "jsonrpc": "2.0",
                    "id": req.id,
                    "result": {
                        "url": "https://bench.test/item",
                        "status": 200,
                        "title": "Bench Item"
                    }
                }),
                "page.formats" => json!({
                    "jsonrpc": "2.0",
                    "id": req.id,
                    "result": {
                        "mime_type": "image/png",
                        "data": SCREENSHOT_B64,
                        "resource_uri": "goodfetch://runs/bench/artifacts/shot.png",
                        "width": 1280,
                        "height": 720
                    }
                }),
                other => panic!("unexpected engine method `{other}`"),
            };
            write_line(&mut writer, &response).await;
        }
    }
}

fn main() {
    let runtime = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("invariant: build benchmark runtime");

    runtime.block_on(async {
        let tasks = TaskTracker::new();
        let (engine_a, engine_b) = tokio::io::duplex(256 * 1024);
        tasks.spawn(run_scripted_engine(engine_b));

        let (engine, _hello) = EngineLink::connect(
            engine_a,
            EngineLinkConfig {
                product: Product::Collie,
                product_version: ProductVersion::parse("0.1.0").expect("invariant: valid semver"),
                token: None,
                live_view_base_url: None,
            },
        )
        .await
        .expect("invariant: connect scripted engine");

        let profile = ResolvedProfile::for_product(Product::Collie, ProfileName::Browser);
        let server = McpServer::new(
            ServerOptions {
                product: Product::Collie,
                version: "0.1.0".to_owned(),
                profile,
                resources: ResourceStore::default(),
            },
            engine,
        );

        let (mcp_client_stream, mcp_server_stream) = tokio::io::duplex(256 * 1024);
        let (srv_read, srv_write) = tokio::io::split(mcp_server_stream);
        tasks.spawn(async move {
            let _ = transports::serve_io(server, srv_read, srv_write).await;
        });

        let (cli_read, cli_write) = tokio::io::split(mcp_client_stream);
        let client = BenchClient
            .serve((cli_read, cli_write))
            .await
            .expect("invariant: connect MCP stdio client");

        let mut latencies_us = Vec::with_capacity(ITERATIONS);
        let mut total_wire_bytes: usize = 0;
        let bench_start = Instant::now();

        for idx in 0..ITERATIONS {
            let (tool_name, args) = if idx.is_multiple_of(2) {
                (
                    "page_goto",
                    json!({ "page": "page-1", "url": "https://bench.test/item" }),
                )
            } else {
                (
                    "page_formats",
                    json!({ "page": "page-1", "formats": ["screenshot"] }),
                )
            };
            let t0 = Instant::now();
            let result = client
                .call_tool(
                    CallToolRequestParams::new(tool_name)
                        .with_arguments(args.as_object().cloned().unwrap_or_default()),
                )
                .await
                .expect("invariant: MCP tools/call succeeded");
            let elapsed_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
            verify_zero_inline_base64_in_json(&result)
                .expect("invariant: screenshot result must not leak base64 into JSON");
            total_wire_bytes += tool_result_wire_bytes(&result);
            latencies_us.push(elapsed_us);
        }

        let total_elapsed = bench_start.elapsed();
        latencies_us.sort_unstable();
        let iter_count = f64::from(u32::try_from(ITERATIONS).expect("invariant: fits u32"));
        let summary = json!({
            "benchmark": "mcp-stdio-call",
            "iterations": ITERATIONS,
            "total_ms": total_elapsed.as_secs_f64() * 1_000.0,
            "throughput_rps": iter_count / total_elapsed.as_secs_f64().max(1e-9),
            "p50_us": percentile_us(&latencies_us, 50),
            "p95_us": percentile_us(&latencies_us, 95),
            "p99_us": percentile_us(&latencies_us, 99),
            "total_wire_bytes": total_wire_bytes,
        });
        println!(
            "{}",
            serde_json::to_string(&summary).expect("invariant: summary serializes")
        );

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}
