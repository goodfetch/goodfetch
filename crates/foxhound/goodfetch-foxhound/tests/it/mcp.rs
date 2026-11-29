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
use std::time::Duration;

use goodfetch_test_support::{ProvingGround, StrictStdout, TestEnv};
use serde_json::{Value, json};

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
        let resolve = &pg.description().resolve;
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
        for (host, addr) in resolve {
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
    let tool_names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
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
