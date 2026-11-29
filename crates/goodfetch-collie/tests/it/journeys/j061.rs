//! J-061, "Start a run and follow its events over the HTTP listener with a
//! token", on `http-listener` (ADRs 0027, 0063, 0099; spec #609, issue 1460).
use std::io::{BufRead as _, BufReader};
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_support::{JourneyRun, RuntimeFile, TestEnv, browser_cache_in_home};
use serde_json::{Value, json};

use crate::daemon::{json_of, runtime_file};
use crate::daemon_client;

struct StopDaemon<F: FnMut()>(F);

impl<F: FnMut()> Drop for StopDaemon<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

const STEP_START_DAEMON: &str = "Configure the Proving ground host resolution and enable Collie's Daemon HTTP listener on port 0, then start the Daemon and read its HTTP listener address and bearer token";
const STEP_RUN_AND_STREAM: &str = "Start a Run over POST /v1/rpc with the bearer token, read the Proving ground catalog product page, and observe the running lifecycle event on GET /v1/events";
const STEP_FINISH_AND_REFUSE: &str = "Finish the Run over POST /v1/rpc, resume GET /v1/events with Last-Event-ID to observe the finished lifecycle event, and verify missing or wrong bearer tokens are refused with HTTP 401";

const CHECK_CATALOG: &str = "The Run reads the Proving ground catalog product fields accurately";
const CHECK_HTTP_LISTENER: &str = "POST /v1/rpc starts and finishes the Run, GET /v1/events streams running and finished events across Last-Event-ID resume, and unauthorized requests are refused with HTTP 401 carrying a JSON-RPC error";

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .new_agent()
}

fn post_rpc(address: SocketAddr, token: Option<&str>, body: &Value) -> (u16, Value) {
    let protocol = PROTOCOL_VERSION.to_string();
    let agent = http_agent();
    let mut request = agent
        .post(&format!("http://{address}/v1/rpc"))
        .header("Content-Type", "application/json")
        .header("Goodfetch-Protocol", &protocol)
        .header("Goodfetch-Product", Product::Collie.as_str())
        .header("Goodfetch-Form", "catalog");
    if let Some(bearer) = token {
        request = request.header("Authorization", &format!("Bearer {bearer}"));
    }
    let response = request
        .send(body.to_string().as_bytes())
        .expect("POST /v1/rpc completes");
    let status = response.status().as_u16();
    let text = response
        .into_body()
        .read_to_string()
        .expect("POST /v1/rpc body reads");
    let parsed: Value = serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("valid JSON reply ({status}): {error}: {text}"));
    (status, parsed)
}

fn first_sse_event(url: &str, token: &str, last_event_id: Option<&str>) -> (u64, String, Value) {
    let agent = http_agent();
    let mut request = agent
        .get(url)
        .header("Authorization", &format!("Bearer {token}"));
    if let Some(id) = last_event_id {
        request = request.header("Last-Event-ID", id);
    }
    let response = request.call().expect("GET /v1/events completes");
    assert_eq!(
        response.status().as_u16(),
        200,
        "GET /v1/events must answer 200"
    );
    let mut reader = BufReader::new(response.into_body().into_reader());
    let (mut id, mut event, mut data) = (None, None, None);
    let mut line = String::new();
    while reader.read_line(&mut line).expect("read SSE line") > 0 {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() && id.is_some() {
            break;
        }
        if let Some(value) = trimmed.strip_prefix("id: ") {
            id = Some(value.parse::<u64>().expect("numeric SSE event id"));
        } else if let Some(value) = trimmed.strip_prefix("event: ") {
            event = Some(value.to_owned());
        } else if let Some(value) = trimmed.strip_prefix("data: ") {
            data = Some(serde_json::from_str::<Value>(value).expect("valid JSON SSE data"));
        }
        line.clear();
    }
    (
        id.expect("SSE event id"),
        event.expect("SSE event name"),
        data.expect("SSE event data"),
    )
}

fn daemon_http_listener(env: &TestEnv) -> SocketAddr {
    let found = RuntimeFile::read(&runtime_file(env)).expect("daemon runtime file");
    let mut client = daemon_client(&found);
    let status = client.call(1, "daemon.status", &json!({}));
    status["result"]["http_listener"]
        .as_str()
        .expect("http_listener address in daemon.status")
        .parse()
        .expect("valid SocketAddr")
}

fn assert_jsonrpc_error_body(body: &Value, label: &str) {
    assert_eq!(
        body["jsonrpc"],
        json!("2.0"),
        "{label} refusal must be JSON-RPC 2.0: {body}"
    );
    let error = body["error"]
        .as_object()
        .unwrap_or_else(|| panic!("{label} refusal must carry JSON-RPC error object: {body}"));
    assert!(
        !error.get("code").is_none_or(Value::is_null),
        "{label} refusal error must carry non-null code: {body}"
    );
    assert!(
        error
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|msg| !msg.trim().is_empty()),
        "{label} refusal error must carry non-empty message: {body}"
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "a Journey variant is one test of its every step and check, in its file's order (TESTING.md, Journeys)"
)]
#[test]
fn http_listener() {
    let mut run = JourneyRun::start(
        "J-061",
        "http-listener",
        Path::new(COLLIE),
        ResultDocument::journey,
    )
    .unwrap_or_else(|error| panic!("J-061 http-listener starts: {error}"));

    let mut product_url = String::new();
    let mut address: Option<SocketAddr> = None;
    let mut token = String::new();
    let mut run_id = String::new();
    let mut observed_record = Value::Null;
    let mut first_event: Option<(u64, String, Value)> = None;
    let mut resumed_event: Option<(u64, String, Value)> = None;
    let mut finish_lifecycle = String::new();
    let mut missing_token_reply: (u16, Value) = (0, Value::Null);
    let mut wrong_token_reply: (u16, Value) = (0, Value::Null);
    let mut query_token_sse_status = 0u16;

    {
        let mut stop_daemon = run.command();
        stop_daemon.args(["daemon", "stop", "--json"]);
        let _stop_daemon = StopDaemon(move || {
            let _ = stop_daemon.output();
        });

        run.step(STEP_START_DAEMON, |run| {
            let proving_ground = run.proving_ground().expect("J-061 has a Proving ground");
            browser_cache_in_home(run.env()).expect("Playwright's Chrome for Testing is installed");
            let config = format!(
                "daemon.idle_timeout = 60000\nhttp_listener.enabled = true\nhttp_listener.port = 0\n\n{}",
                proving_ground.description().reaching()
            );
            run.env().user_configuration(&config);
            product_url = proving_ground
                .start_url("catalog/2")
                .expect("catalog/2 start URL is served");

            json_of(run.engine(), run.env(), &["daemon", "start", "--json"]);
            let bound = daemon_http_listener(run.env());
            assert!(
                bound.ip().is_loopback() && bound.port() != 0,
                "expected loopback ephemeral port, got {bound}"
            );
            address = Some(bound);
            json_of(
                run.engine(),
                run.env(),
                &["daemon", "http-listener-token", "--json"],
            )["token"]
                .as_str()
                .expect("http-listener-token returns token")
                .clone_into(&mut token);
        });

        run.step(STEP_RUN_AND_STREAM, |_| {
            let addr = address.expect("HTTP listener address");
            let (start_code, started) = post_rpc(
                addr,
                Some(&token),
                &json!({ "jsonrpc": "2.0", "id": 1, "method": "run.start", "params": {} }),
            );
            assert_eq!(start_code, 200, "run.start failed: {started}");
            started["result"]["run_id"]
                .as_str()
                .expect("run_id")
                .clone_into(&mut run_id);

            let (session_code, session) = post_rpc(
                addr,
                Some(&token),
                &json!({ "jsonrpc": "2.0", "id": 2, "method": "run.new_session", "params": { "run_id": run_id } }),
            );
            assert_eq!(session_code, 200, "run.new_session failed: {session}");
            let session_id = session["result"]["session_id"]
                .as_str()
                .expect("session_id");

            let (page_code, opened) = post_rpc(
                addr,
                Some(&token),
                &json!({ "jsonrpc": "2.0", "id": 3, "method": "session.new_page", "params": { "session_id": session_id } }),
            );
            assert_eq!(page_code, 200, "session.new_page failed: {opened}");
            let page_id = opened["result"]["page_id"].as_str().expect("page_id");

            let (goto_code, went) = post_rpc(
                addr,
                Some(&token),
                &json!({ "jsonrpc": "2.0", "id": 4, "method": "page.goto", "params": { "page_id": page_id, "url": product_url } }),
            );
            assert_eq!(goto_code, 200, "page.goto failed: {went}");

            let (read_code, read) = post_rpc(
                addr,
                Some(&token),
                &json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "page.read",
                    "params": {
                        "page_id": page_id,
                        "fields": {
                            "id": { "locator": { "kind": "css", "selector": "span.id" } },
                            "name": { "locator": { "kind": "css", "selector": "h1.name" } },
                            "price": {
                                "locator": { "kind": "css", "selector": "span.price" },
                                "attribute": "data-price",
                                "transform": { "kind": "number", "locale": "en" }
                            }
                        }
                    }
                }),
            );
            assert_eq!(read_code, 200, "page.read failed: {read}");
            observed_record = read["result"]["values"].clone();

            first_event = Some(first_sse_event(
                &format!("http://{addr}/v1/events?run={run_id}&after=0"),
                &token,
                None,
            ));
        });

        run.step(STEP_FINISH_AND_REFUSE, |_| {
            let addr = address.expect("HTTP listener address");
            let (finish_code, finished) = post_rpc(
                addr,
                Some(&token),
                &json!({ "jsonrpc": "2.0", "id": 6, "method": "run.finish", "params": { "run_id": run_id } }),
            );
            assert_eq!(finish_code, 200, "run.finish failed: {finished}");
            finished["result"]["lifecycle"]
                .as_str()
                .unwrap_or_default()
                .clone_into(&mut finish_lifecycle);

            let first_id = first_event
                .as_ref()
                .expect("first SSE event")
                .0
                .to_string();
            resumed_event = Some(first_sse_event(
                &format!("http://{addr}/v1/events?run={run_id}"),
                &token,
                Some(&first_id),
            ));

            let info_body =
                json!({ "jsonrpc": "2.0", "id": 7, "method": "engine.info", "params": {} });
            missing_token_reply = post_rpc(addr, None, &info_body);
            wrong_token_reply = post_rpc(addr, Some("wrong-token-0000"), &info_body);

            let query_reply = http_agent()
                .get(&format!(
                    "http://{addr}/v1/events?run={run_id}&token={token}"
                ))
                .call()
                .expect("GET /v1/events with query token completes");
            query_token_sse_status = query_reply.status().as_u16();
        });
    }

    run.expect_task(
        CHECK_CATALOG,
        &json!({ "status": "success", "records": [observed_record] }),
    );

    run.check(CHECK_HTTP_LISTENER, |_| {
        assert_eq!(finish_lifecycle, "finished");
        let (first_id, first_name, first_data) = first_event.as_ref().expect("first SSE event");
        assert_eq!(first_name, "run.axes_changed");
        assert_eq!(first_data["data"]["lifecycle"], json!("running"));

        let (resumed_id, resumed_name, resumed_data) =
            resumed_event.as_ref().expect("resumed SSE event");
        assert!(
            resumed_id > first_id,
            "resumed SSE event id ({resumed_id}) must advance past {first_id}"
        );
        assert_eq!(resumed_name, "run.axes_changed");
        assert_eq!(resumed_data["data"]["lifecycle"], json!("finished"));

        assert_eq!(
            (
                missing_token_reply.0,
                wrong_token_reply.0,
                query_token_sse_status
            ),
            (401, 401, 401)
        );
        assert_jsonrpc_error_body(&missing_token_reply.1, "missing token");
        assert_jsonrpc_error_body(&wrong_token_reply.1, "wrong token");
    });

    run.finish()
        .unwrap_or_else(|error| panic!("J-061 http-listener finishes: {error}"))
        .assert_proved();
}
