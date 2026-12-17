//! Shared harness helpers for `goodfetch-mcp` on-demand `[[example]]` benchmarks (#4708, ADR 0071).

use goodfetch_protocol::jsonrpc::{Message, RequestId};
use rmcp::handler::client::ClientHandler;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader};

const SCREENSHOT_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

#[derive(Clone, Default)]
pub(crate) struct BenchClient;

impl ClientHandler for BenchClient {}

#[derive(Clone, Copy)]
pub(crate) struct ScriptedEngineConfig {
    pub(crate) engine_instance: &'static str,
    pub(crate) page_url: &'static str,
    pub(crate) page_title: &'static str,
    pub(crate) resource_uri: &'static str,
    pub(crate) include_dimensions: bool,
}

fn hello_ok(id: &RequestId, engine_instance: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocol_version": "0.1",
            "product": "collie",
            "product_version": "0.1.0",
            "engine_instance": engine_instance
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

pub(crate) fn percentile_us(sorted_us: &[u64], pct: usize) -> u64 {
    if sorted_us.is_empty() {
        return 0;
    }
    let idx = (sorted_us.len().saturating_sub(1) * pct) / 100;
    sorted_us[idx]
}

pub(crate) async fn run_scripted_engine(
    stream: tokio::io::DuplexStream,
    config: ScriptedEngineConfig,
) {
    let (read, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(read);
    let mut line = String::new();
    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
        let msg: Message =
            serde_json::from_str(line.trim()).expect("invariant: valid JSON-RPC request");
        line.clear();
        if let Message::Request(req) = msg {
            let response = match req.method.as_str() {
                "hello" => hello_ok(&req.id, config.engine_instance),
                "events.subscribe" => json!({"jsonrpc": "2.0", "id": req.id, "result": {}}),
                "page.goto" => json!({
                    "jsonrpc": "2.0",
                    "id": req.id,
                    "result": {
                        "url": config.page_url,
                        "status": 200,
                        "title": config.page_title
                    }
                }),
                "page.formats" => {
                    let mut result = json!({
                        "mime_type": "image/png",
                        "data": SCREENSHOT_B64,
                        "resource_uri": config.resource_uri
                    });
                    if config.include_dimensions
                        && let Some(obj) = result.as_object_mut()
                    {
                        obj.insert("width".to_owned(), json!(1280));
                        obj.insert("height".to_owned(), json!(720));
                    }
                    json!({
                        "jsonrpc": "2.0",
                        "id": req.id,
                        "result": result
                    })
                }
                other => panic!("unexpected engine method `{other}`"),
            };
            write_line(&mut writer, &response).await;
        }
    }
}
