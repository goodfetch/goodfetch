//! Integration tests for `goodfetch-foxhound mcp` over stdio and Streamable
//! HTTP (ADRs 0011, 0070, 0095, 0104; spec #611, issue 1516):
//! - default `crawl` profile, server identity `goodfetch-foxhound`, strict
//!   JSON-RPC stdout framing under `trace` logging (`StrictStdout`);
//! - real code-free `crawl_start`, `run_finish`, `run_outcomes`, `run_records`,
//!   and `run_export` (with `resource_link` read via `resources/read`);
//! - handler-bearing `crawl_start` refusal without reaching the engine;
//! - `--profile data` answering real `dataset_query` SQL over MCP;
//! - `--code-mode` adding `code_mode_run` and profile-trimmed declarations;
//! - Streamable HTTP serving `crawl` and `data` profiles.
#![expect(
    clippy::disallowed_methods,
    reason = "integration test spawns Foxhound and writes its temporary config"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration test opens a loopback HTTP connection to `goodfetch-foxhound mcp --http`"
)]
#![expect(
    clippy::too_many_lines,
    reason = "end-to-end MCP stdio session drives initialize, crawl_start, run_outcomes, run_records, and run_export"
)]

use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::tls::{CertificateExceptions, SharedTrust, Trust};
use goodfetch_test_support::{ProvingGround, StrictStdout, TestEnv};
use rmcp::ClientHandler;
use rmcp::model::{ClientConfig, ProtocolVersion, ReadResourceRequestParams, ResourceContents};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt as _};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rstest::rstest;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader as AsyncBufReader};
use tokio_util::task::TaskTracker;

use crate::FOXHOUND;

const SEED: u64 = 1516;

fn send_jsonrpc(stdin: &mut ChildStdin, value: &Value) {
    let mut bytes = serde_json::to_vec(value).unwrap();
    bytes.push(b'\n');
    stdin.write_all(&bytes).unwrap();
    stdin.flush().unwrap();
}

fn write_config(env: &TestEnv, pg: Option<&ProvingGround>) {
    use std::fmt::Write as _;

    let config_dir = env.home().join("0.0");
    std::fs::create_dir_all(&config_dir).unwrap();
    let mut text = String::from(
        "version = \"0.1\"\n\n[settings.log]\nlevel = \"trace\"\n\n[settings.consent]\nhandling = \"off\"\n\n",
    );
    if let Some(pg) = pg {
        let resolve = pg.description().resolve;
        let ranges: Vec<String> = resolve
            .keys()
            .map(|h| serde_json::to_string(h).unwrap())
            .collect();
        let _ = writeln!(
            text,
            "[settings.egress]\nprivate_ranges = [{}]\n",
            ranges.join(", ")
        );
        text.push_str("[settings.network.resolve]\n");
        for (host, addr) in &resolve {
            let _ = writeln!(
                text,
                "{} = [{}]",
                serde_json::to_string(host).unwrap(),
                serde_json::to_string(addr).unwrap()
            );
        }
    }
    std::fs::write(config_dir.join("configuration.toml"), text).unwrap();
}

fn post_mcp_http(
    host_port: &str,
    path: &str,
    token: &str,
    session_id: Option<&str>,
    body: &Value,
) -> (u16, Option<String>, Value) {
    let payload = serde_json::to_string(body).unwrap();
    let mut stream = TcpStream::connect(host_port).expect("connect to MCP HTTP listener");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let mut req = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {host_port}\r\n\
         Origin: http://{host_port}\r\n\
         Authorization: Bearer {token}\r\n\
         Content-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n",
        payload.len()
    );
    if let Some(sid) = session_id {
        let _ = write!(req, "mcp-session-id: {sid}\r\n");
    }
    req.push_str("\r\n");
    req.push_str(&payload);
    stream.write_all(req.as_bytes()).unwrap();
    stream.flush().unwrap();

    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0, "unexpected EOF before HTTP headers");
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end - 4]).into_owned();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut returned_sid = None;
    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("mcp-session-id") {
                returned_sid = Some(v.trim().to_owned());
            } else if k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            } else if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().ok();
            }
        }
    }
    let mut body_bytes = raw[header_end..].to_vec();
    if let Some(expected) = content_length {
        while body_bytes.len() < expected {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            body_bytes.extend_from_slice(&buf[..n]);
        }
    } else if is_chunked {
        while !body_bytes.windows(5).any(|w| w == b"0\r\n\r\n") {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            body_bytes.extend_from_slice(&buf[..n]);
        }
    }
    let rest = String::from_utf8_lossy(&body_bytes);
    let decoded_body = if is_chunked {
        decode_chunked(&rest)
    } else {
        rest.into_owned()
    };
    let trimmed = decoded_body.trim();
    let json_text = if trimmed.starts_with('{') {
        trimmed
    } else {
        trimmed
            .lines()
            .map(str::trim)
            .filter_map(|line| line.strip_prefix("data:").map(str::trim))
            .find(|data| data.starts_with('{'))
            .unwrap_or("{}")
    };
    let parsed: Value = serde_json::from_str(json_text).unwrap_or_else(|err| {
        panic!("invalid JSON body ({err}): {decoded_body:?}");
    });
    (status, returned_sid, parsed)
}

fn decode_chunked(mut input: &str) -> String {
    let mut out = String::new();
    while let Some((size_line, rest)) = input.split_once("\r\n") {
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(hex, 16) else {
            break;
        };
        if size == 0 || rest.len() < size {
            break;
        }
        out.push_str(&rest[..size]);
        input = rest[size..].strip_prefix("\r\n").unwrap_or(&rest[size..]);
    }
    out
}

/// Covers: story:11-1134, mcp-profile:crawl, mcp-profile:data
#[test]
fn foxhound_mcp_stdio_runs_crawl_records_outcomes_export_and_dataset_query() {
    const CRAWL_TOOLS_WIRE_BYTES_CEILING: usize = 190_000;
    let env = TestEnv::new();
    let pg = ProvingGround::start(&env, SEED).unwrap();
    write_config(&env, Some(&pg));
    let start_url = pg.start_url("catalog/2").unwrap();

    // 1. Default `goodfetch-foxhound mcp` serves the `crawl` profile over stdio.
    let mut command = Command::new(FOXHOUND);
    command
        .env_clear()
        .envs(env.env_os())
        .args(["mcp", "--attached"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let process = env.spawn(&mut command).unwrap();
    let mut stdout = StrictStdout::of(&process)
        .unwrap()
        .within(Duration::from_secs(30));
    let mut stdin = process.child().stdin.take().unwrap();

    send_jsonrpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "foxhound-mcp-it", "version": "1.0.0" }
            }
        }),
    );
    let init = stdout.try_next().unwrap().expect("initialize reply");
    assert_eq!(init["result"]["serverInfo"]["name"], "goodfetch-foxhound");
    assert!(
        init["result"]["instructions"]
            .as_str()
            .is_some_and(|s| s.contains("`crawl`")),
        "default Foxhound MCP profile must be `crawl`: {init}"
    );

    send_jsonrpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );

    send_jsonrpc(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    );
    let listed = stdout.try_next().unwrap().expect("tools/list reply");
    let tools = listed["result"]["tools"].as_array().unwrap();
    let crawl_tools_wire_bytes = serde_json::to_vec(&listed["result"]).unwrap().len();
    assert!(
        crawl_tools_wire_bytes > 0 && crawl_tools_wire_bytes <= CRAWL_TOOLS_WIRE_BYTES_CEILING,
        "crawl profile tools/list wire bytes {crawl_tools_wire_bytes} outside (0, {CRAWL_TOOLS_WIRE_BYTES_CEILING}]"
    );
    let tool_names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    insta::assert_snapshot!(
        "foxhound_binary_crawl_tools_list",
        serde_json::to_string_pretty(&json!({
            "profile": "crawl",
            "count": tools.len(),
            "tools": tool_names,
        }))
        .unwrap()
    );
    for expected in [
        "crawl_start",
        "run_outcomes",
        "run_failed_requests",
        "run_retry_failed",
        "run_records",
        "run_rejected_records",
        "run_export",
        "run_add_seed",
        "run_report",
        "page_goto",
    ] {
        assert!(
            tool_names.contains(&expected),
            "default `crawl` profile missing `{expected}`"
        );
    }
    for forbidden in [
        "run_erase",
        "run_add_seeds",
        "export_save_as",
        "plugin_add",
        "page_lend",
    ] {
        assert!(
            !tool_names.contains(&forbidden),
            "forbidden `{forbidden}` leaked into `crawl`"
        );
    }

    // Reject handler-bearing crawl_start input.
    send_jsonrpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "crawl_start",
                "arguments": {
                    "seeds": [{ "url": start_url, "label": "page" }],
                    "hooks": [{ "stage": "before_request", "name": "nope" }]
                }
            }
        }),
    );
    let refused = stdout.try_next().unwrap().expect("refused crawl_start");
    assert_eq!(refused["result"]["isError"], Value::Bool(true));
    assert_eq!(
        refused["result"]["structuredContent"]["code"],
        "invalid_params"
    );

    // Start a real code-free crawl (seeds only, HTTP tier).
    send_jsonrpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "crawl_start",
                "arguments": {
                    "seeds": [{ "url": start_url, "label": "page" }],
                    "extraction": {
                        "formats": { "markdown": true },
                        "follow": "none"
                    },
                    "settings": {
                        "fetch": { "tier": "http" }
                    }
                }
            }
        }),
    );
    let started = stdout.try_next().unwrap().expect("crawl_start reply");
    assert_ne!(started["result"]["isError"], Value::Bool(true), "{started}");
    let run_id = started["result"]["structuredContent"]["run_id"]
        .as_str()
        .expect("run_id")
        .to_owned();

    // Finish the crawl so Records are committed.
    send_jsonrpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "run_finish",
                "arguments": { "run_id": run_id }
            }
        }),
    );
    let finished = stdout.try_next().unwrap().expect("run_finish reply");
    assert_ne!(
        finished["result"]["isError"],
        Value::Bool(true),
        "{finished}"
    );

    // Read outcomes and Records over MCP.
    send_jsonrpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "run_outcomes",
                "arguments": { "run_id": run_id }
            }
        }),
    );
    let outcomes = stdout.try_next().unwrap().expect("run_outcomes reply");
    assert_ne!(
        outcomes["result"]["isError"],
        Value::Bool(true),
        "{outcomes}"
    );

    send_jsonrpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "run_records",
                "arguments": { "run_id": run_id, "dataset": "pages" }
            }
        }),
    );
    let records = stdout.try_next().unwrap().expect("run_records reply");
    assert_ne!(records["result"]["isError"], Value::Bool(true), "{records}");
    let rec_list = records["result"]["structuredContent"]["records"]
        .as_array()
        .expect("records array");
    assert!(
        !rec_list.is_empty(),
        "expected at least 1 committed Record: {records}"
    );

    // Snapshot redacted `crawl_start`, `run_records`, and `run_outcomes` results
    // from the real `goodfetch-foxhound` binary (#1516 AC1).
    let pg_port = url::Url::parse(&start_url)
        .ok()
        .and_then(|u| u.port())
        .map(|p| format!(":{p}"))
        .unwrap_or_default();
    let redacted_crawl_start =
        redact_binary_payload(&started["result"]["structuredContent"], &run_id, &pg_port);
    let redacted_outcomes =
        redact_binary_payload(&outcomes["result"]["structuredContent"], &run_id, &pg_port);
    let redacted_records =
        redact_binary_payload(&records["result"]["structuredContent"], &run_id, &pg_port);
    insta::assert_snapshot!(
        "foxhound_binary_workload_results",
        serde_json::to_string_pretty(&json!({
            "crawl_start": {
                "redacted_bytes": serde_json::to_vec(&redacted_crawl_start).unwrap().len(),
                "payload": redacted_crawl_start,
            },
            "run_outcomes": {
                "redacted_bytes": serde_json::to_vec(&redacted_outcomes).unwrap().len(),
                "payload": redacted_outcomes,
            },
            "run_records": {
                "redacted_bytes": serde_json::to_vec(&redacted_records).unwrap().len(),
                "payload": redacted_records,
            },
        }))
        .unwrap()
    );

    // Export the Dataset and read its bytes through the returned resource_link.
    send_jsonrpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "run_export",
                "arguments": {
                    "run_id": run_id,
                    "dataset": "pages",
                    "format": "json"
                }
            }
        }),
    );
    let exported = stdout.try_next().unwrap().expect("run_export reply");
    assert_ne!(
        exported["result"]["isError"],
        Value::Bool(true),
        "{exported}"
    );
    let export_uri = exported["result"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["type"] == "resource_link")
        .and_then(|block| block["uri"].as_str())
        .expect("run_export must include a resource_link")
        .to_owned();
    assert!(export_uri.starts_with("goodfetch://exports/"));

    send_jsonrpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "resources/read",
            "params": { "uri": export_uri }
        }),
    );
    let read_export = stdout.try_next().unwrap().expect("resources/read export");
    let export_text = read_export["result"]["contents"][0]["text"]
        .as_str()
        .expect("export JSON text");
    let parsed_export: Value = serde_json::from_str(export_text).expect("valid JSON export");
    assert_ne!(parsed_export.as_array().unwrap().len(), 0);

    drop(stdin);
    drop(stdout);
    let _ = process.child().wait();

    // 2. `--profile data --code-mode` answers `dataset_query` and trims declarations.
    let mut data_cmd = Command::new(FOXHOUND);
    data_cmd
        .env_clear()
        .envs(env.env_os())
        .args(["mcp", "--attached", "--profile", "data", "--code-mode"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let data_proc = env.spawn(&mut data_cmd).unwrap();
    let mut data_out = StrictStdout::of(&data_proc)
        .unwrap()
        .within(Duration::from_secs(30));
    let mut data_in = data_proc.child().stdin.take().unwrap();

    send_jsonrpc(
        &mut data_in,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "foxhound-data-it", "version": "1.0.0" }
            }
        }),
    );
    let data_init = data_out.try_next().unwrap().expect("data init");
    assert!(
        data_init["result"]["instructions"]
            .as_str()
            .is_some_and(|s| s.contains("`data`"))
    );
    send_jsonrpc(
        &mut data_in,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );

    send_jsonrpc(
        &mut data_in,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    );
    let data_list = data_out.try_next().unwrap().expect("data tools/list");
    let data_tools: Vec<&str> = data_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    insta::assert_snapshot!(
        "foxhound_binary_data_code_mode_tools_list",
        serde_json::to_string_pretty(&json!({
            "profile": "data+code_mode",
            "count": data_tools.len(),
            "wire_bytes": serde_json::to_vec(&data_list["result"]).unwrap().len(),
            "tools": data_tools,
        }))
        .unwrap()
    );
    assert!(data_tools.contains(&"dataset_query"));
    assert!(data_tools.contains(&"code_mode_run"));
    assert!(!data_tools.contains(&"crawl_start"));
    assert!(!data_tools.contains(&"page_goto"));

    // Read profile-trimmed Code mode declarations.
    send_jsonrpc(
        &mut data_in,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "resources/read",
            "params": { "uri": "goodfetch://code-mode/declarations" }
        }),
    );
    let decls_reply = data_out
        .try_next()
        .unwrap()
        .expect("code-mode declarations");
    let decls = decls_reply["result"]["contents"][0]["text"]
        .as_str()
        .expect("declarations text");
    assert!(decls.contains("dataset.query"));
    assert!(decls.contains("run.records"));
    assert!(!decls.contains("crawl.start"));
    assert!(!decls.contains("run.erase"));

    // Execute real `dataset_query` over MCP against the finished crawl's Run file.
    send_jsonrpc(
        &mut data_in,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "dataset_query",
                "arguments": {
                    "sql": format!("SELECT count(*) AS total_rows FROM records('{run_id}')"),
                    "runs": [run_id]
                }
            }
        }),
    );
    let query_reply = data_out.try_next().unwrap().expect("dataset_query reply");
    assert_ne!(
        query_reply["result"]["isError"],
        Value::Bool(true),
        "dataset_query failed: {query_reply}"
    );
    let count = query_reply["result"]["structuredContent"]["rows"][0][0]
        .as_u64()
        .expect("row count");
    assert!(
        count >= 1,
        "expected >= 1 row from dataset_query: {query_reply}"
    );

    drop(data_in);
    drop(data_out);
    let _ = data_proc.child().wait();
}

/// Covers: story:11-1134, mcp-profile:crawl, mcp-profile:data
#[test]
fn foxhound_mcp_http_serves_crawl_and_data_profiles() {
    let env = TestEnv::new();
    write_config(&env, None);

    for (profile_flag, expected_tool, absent_tool) in [
        (None, "crawl_start", "sink_deliver"),
        (Some("data"), "dataset_query", "crawl_start"),
    ] {
        let mut cmd = Command::new(FOXHOUND);
        cmd.env_clear()
            .envs(env.env_os())
            .args(["mcp", "--attached", "--http", "127.0.0.1:0"]);
        if let Some(p) = profile_flag {
            cmd.args(["--profile", p]);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let process = env.spawn(&mut cmd).unwrap();
        let mut reader = BufReader::new(process.child().stdout.take().unwrap());
        let mut first_line = String::new();
        reader.read_line(&mut first_line).unwrap();
        let startup: Value = serde_json::from_str(first_line.trim()).unwrap_or_else(|err| {
            panic!("invalid MCP HTTP startup JSON ({err}): {first_line:?}");
        });
        let address = startup["address"].as_str().expect("address");
        let token = startup["token"].as_str().expect("token");
        let parsed_url = url::Url::parse(address).expect("valid HTTP URL");
        let host_port = format!(
            "{}:{}",
            parsed_url.host_str().unwrap(),
            parsed_url.port().unwrap()
        );
        let path = parsed_url.path();

        let (status, sid, init) = post_mcp_http(
            &host_port,
            path,
            token,
            None,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": { "name": "foxhound-http-it", "version": "1.0.0" }
                }
            }),
        );
        assert_eq!(status, 200, "initialize failed: {init}");
        assert_eq!(init["result"]["serverInfo"]["name"], "goodfetch-foxhound");

        let (notif_status, _, _) = post_mcp_http(
            &host_port,
            path,
            token,
            sid.as_deref(),
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        );
        assert!(
            notif_status == 200 || notif_status == 202,
            "notifications/initialized status: {notif_status}"
        );

        let (list_status, _, list) = post_mcp_http(
            &host_port,
            path,
            token,
            sid.as_deref(),
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
        );
        assert_eq!(list_status, 200, "tools/list failed: {list}");
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(
            names.contains(&expected_tool),
            "HTTP profile {profile_flag:?} missing `{expected_tool}`"
        );
        assert!(
            !names.contains(&absent_tool),
            "HTTP profile {profile_flag:?} unexpectedly included `{absent_tool}`"
        );

        let _ = process.child().kill();
        let _ = process.child().wait();
    }
}

fn redact_binary_payload(value: &Value, run_id: &str, pg_port: &str) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, val) in map {
                let next = match key.as_str() {
                    "run_id" if val.as_str() == Some(run_id) => {
                        Value::String("<run_id>".to_owned())
                    }
                    "committed_at" | "ended_at" | "started_at" | "fetched_at" => {
                        Value::String("<timestamp>".to_owned())
                    }
                    "request_id" => Value::String("<request_id>".to_owned()),
                    "id" if val.is_string() => Value::String("<id>".to_owned()),
                    "elapsed_ms" | "duration_ms" | "latency_ms" | "ttfb_ms" => {
                        Value::String("<duration>".to_owned())
                    }
                    _ => redact_binary_payload(val, run_id, pg_port),
                };
                out.insert(key.clone(), next);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| redact_binary_payload(item, run_id, pg_port))
                .collect(),
        ),
        Value::String(text) => {
            let mut replaced = text.replace(run_id, "<run_id>");
            if !pg_port.is_empty() {
                replaced = replaced.replace(pg_port, ":<port>");
            }
            Value::String(replaced)
        }
        other => other.clone(),
    }
}

#[derive(Clone, Copy, Debug)]
enum FoxhoundRmcpTransport {
    Stdio,
    Http,
}

#[derive(Clone, Debug)]
struct FoxhoundPinnedClient {
    version: ProtocolVersion,
}

impl ClientHandler for FoxhoundPinnedClient {
    fn get_info(&self) -> ClientConfig {
        let mut info = ClientConfig::default();
        info.protocol_version = self.version.clone();
        info
    }
}

/// Rust `rmcp` client matrix cells against `goodfetch-foxhound mcp` over stdio
/// and Streamable HTTP on `2025-11-25` and `2026-07-28` (ADR 0070; ticket #1516).
///
/// Covers: story:11-1134, mcp-profile:crawl
#[rstest]
#[case::stdio_2025_11_25(FoxhoundRmcpTransport::Stdio, "2025-11-25")]
#[case::http_2025_11_25(FoxhoundRmcpTransport::Http, "2025-11-25")]
#[case::stdio_2026_07_28(FoxhoundRmcpTransport::Stdio, "2026-07-28")]
#[case::http_2026_07_28(FoxhoundRmcpTransport::Http, "2026-07-28")]
fn foxhound_rmcp_client_matrix_cell(
    #[case] transport: FoxhoundRmcpTransport,
    #[case] revision: &str,
) {
    let env = TestEnv::new();
    let pg = ProvingGround::start(&env, SEED).unwrap();
    write_config(&env, Some(&pg));

    let version = match revision {
        "2025-11-25" => ProtocolVersion::V_2025_11_25,
        "2026-07-28" => ProtocolVersion::V_2026_07_28,
        other => panic!("unexpected revision: {other}"),
    };
    let lifecycle = if version == ProtocolVersion::V_2026_07_28 {
        ClientLifecycleMode::Discover {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        }
    } else {
        ClientLifecycleMode::Initialize
    };

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    match transport {
        FoxhoundRmcpTransport::Stdio => rt.block_on(async {
            let mut cmd = tokio::process::Command::new(FOXHOUND);
            cmd.env_clear()
                .envs(env.env_os())
                .args(["mcp", "--attached"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut child = cmd.spawn().expect("spawn goodfetch-foxhound mcp");
            let child_stdin = child.stdin.take().unwrap();
            let child_stdout = child.stdout.take().unwrap();

            let (client_side, mut proxy_side) = tokio::io::duplex(64 * 1024);
            let bad_line: Arc<goodfetch_engine::sync::AsyncMutex<Option<String>>> =
                Arc::new(goodfetch_engine::sync::AsyncMutex::new(None));
            let bad_clone = Arc::clone(&bad_line);
            let tasks = TaskTracker::new();
            tasks.spawn(async move {
                let mut lines = AsyncBufReader::new(child_stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let parsed: Result<Value, _> = serde_json::from_str(&line);
                    if parsed
                        .as_ref()
                        .ok()
                        .and_then(|v| v.get("jsonrpc"))
                        .and_then(Value::as_str)
                        != Some("2.0")
                    {
                        *bad_clone.lock().await = Some(line);
                        break;
                    }
                    if proxy_side.write_all(line.as_bytes()).await.is_err()
                        || proxy_side.write_all(b"\n").await.is_err()
                    {
                        break;
                    }
                }
            });
            tasks.close();

            let client = FoxhoundPinnedClient {
                version: version.clone(),
            }
            .serve_with_lifecycle((client_side, child_stdin), lifecycle)
            .await
            .expect("rmcp stdio connect to goodfetch-foxhound");

            let info = client.peer_info().expect("server info");
            assert_eq!(info.protocol_version, version);
            assert_eq!(
                info.server_info.as_ref().expect("server_info").name,
                "goodfetch-foxhound"
            );

            let listed = client.list_tools(None).await.expect("list_tools");
            assert!(listed.tools.iter().any(|t| t.name == "crawl_start"));
            assert!(listed.tools.iter().any(|t| t.name == "run_records"));

            let docs = client
                .read_resource(ReadResourceRequestParams::new("goodfetch://docs/llms.txt"))
                .await
                .expect("read docs resource");
            let docs_text = docs
                .contents
                .iter()
                .find_map(|c| match c {
                    ResourceContents::TextResourceContents { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .expect("text docs resource");
            assert!(docs_text.contains("Goodfetch Foxhound"), "{docs_text}");

            let _ = client.cancel().await;
            let _ = child.kill().await;
            tasks.wait().await;
            assert!(
                bad_line.lock().await.is_none(),
                "non-JSON-RPC stdout emitted under trace logging"
            );
        }),
        FoxhoundRmcpTransport::Http => {
            let mut cmd = Command::new(FOXHOUND);
            cmd.env_clear()
                .envs(env.env_os())
                .args(["mcp", "--attached", "--http", "127.0.0.1:0"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let process = env.spawn(&mut cmd).unwrap();
            let mut reader = BufReader::new(process.child().stdout.take().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let startup: Value = serde_json::from_str(line.trim()).unwrap();
            let url = startup["address"].as_str().unwrap().to_owned();
            let token = startup["token"].as_str().unwrap().to_owned();

            rt.block_on(async {
                let tls = SharedTrust::new(
                    Trust::default(),
                    CertificateExceptions::default(),
                    Clock::system(),
                )
                .client_config(None);
                let http = reqwest::Client::builder()
                    .tls_backend_preconfigured(tls)
                    .timeout(Duration::from_secs(30))
                    .build()
                    .unwrap();
                let transport = StreamableHttpClientTransport::with_client(
                    http,
                    StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
                );
                let client = FoxhoundPinnedClient {
                    version: version.clone(),
                }
                .serve_with_lifecycle(transport, lifecycle)
                .await
                .expect("rmcp HTTP connect to goodfetch-foxhound");

                let info = client.peer_info().expect("server info");
                assert_eq!(info.protocol_version, version);
                assert_eq!(
                    info.server_info.as_ref().expect("server_info").name,
                    "goodfetch-foxhound"
                );

                let listed = client.list_tools(None).await.expect("list_tools");
                assert!(listed.tools.iter().any(|t| t.name == "crawl_start"));
                assert!(listed.tools.iter().any(|t| t.name == "run_records"));

                let docs = client
                    .read_resource(ReadResourceRequestParams::new("goodfetch://docs/llms.txt"))
                    .await
                    .expect("read docs resource");
                let docs_text = docs
                    .contents
                    .iter()
                    .find_map(|c| match c {
                        ResourceContents::TextResourceContents { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .expect("text docs resource");
                assert!(docs_text.contains("Goodfetch Foxhound"), "{docs_text}");

                let _ = client.cancel().await;
            });

            let _ = process.child().kill();
            let _ = process.child().wait();
        }
    }
}
