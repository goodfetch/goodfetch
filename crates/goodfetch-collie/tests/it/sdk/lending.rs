//! Page lending (`page.lend()`, `CdpEndpoint`, `blocking::CdpEndpoint`) on a
//! real Chromium browser against the Proving ground (ADRs 0067, 0078, 0081 and
//! 0089; issue #1323): a raw WebSocket client built directly on `tungstenite`
//! (no third-party CDP library) attaches with the header token (never in the
//! URL), sees only the lent page's Session, drives a Proving ground page, sees
//! `session_reserved` on a second `lend()`, sees idempotent `close()` revoke
//! the token and cut the WebSocket with `closed`, and observes `page_closed`
//! and `run_ended` WebSocket close reasons.

use std::collections::BTreeMap;
#[expect(
    clippy::disallowed_types,
    reason = "integration test opens its own raw WebSocket to the lending endpoint (ADR 0060)"
)]
use std::net::TcpStream;
use std::time::Duration;

use goodfetch_collie::{CdpEndpoint, Collie, Error, ErrorCode, SessionReservedDetails, blocking};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_test_support::{
    ProvingGround, TestEnv, browser_cache_in_home, case_logs, real_time_runtime,
};
use serde_json::{Value, json};
use tokio_util::task::TaskTracker;
use tungstenite::client::IntoClientRequest as _;
use tungstenite::http::{HeaderName, HeaderValue};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Message, WebSocket};

use super::options;

const SEED: u64 = 1323;

fn proving_ground(env: &TestEnv) -> ProvingGround {
    browser_cache_in_home(env).unwrap();
    let pg = ProvingGround::start(env, SEED).unwrap();
    env.user_configuration(&pg.description().reaching());
    pg
}

fn failure<T: std::fmt::Debug>(result: Result<T, Error>) -> Error {
    match result {
        Err(error) => error,
        Ok(value) => panic!("expected error, got {value:?}"),
    }
}

/// Minimal raw CDP WebSocket client written directly on `tungstenite` (no
/// third-party automation library, ADR 0089 / #1323).
#[expect(
    clippy::disallowed_types,
    reason = "integration test opens its own raw WebSocket to the lending endpoint (ADR 0060)"
)]
struct RawCdpWs {
    ws: WebSocket<TcpStream>,
    next_id: u64,
    ended_reason: Option<String>,
}

impl RawCdpWs {
    #[expect(
        clippy::disallowed_types,
        reason = "integration test connects a raw TCP stream for tungstenite::client (ADR 0060)"
    )]
    fn connect(url: &str, headers: &BTreeMap<String, String>) -> Result<Self, String> {
        let mut req = url.into_client_request().map_err(|e| e.to_string())?;
        for (name, value) in headers {
            let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|e| e.to_string())?;
            let header_value = HeaderValue::from_str(value).map_err(|e| e.to_string())?;
            req.headers_mut().insert(header_name, header_value);
        }
        let authority = req
            .uri()
            .authority()
            .map(|a| a.as_str().to_owned())
            .ok_or_else(|| "missing authority".to_owned())?;
        let stream = TcpStream::connect(&authority).map_err(|e| e.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| e.to_string())?;
        let (ws, _response) = tungstenite::client(req, stream).map_err(|e| e.to_string())?;
        Ok(Self {
            ws,
            next_id: 1,
            ended_reason: None,
        })
    }

    fn send_cdp(
        &mut self,
        method: &str,
        session_id: Option<&str>,
        params: &Value,
    ) -> Result<Value, String> {
        if let Some(reason) = &self.ended_reason {
            return Err(format!("attach_ended: {reason}"));
        }
        let id = self.next_id;
        self.next_id += 1;
        let mut payload = json!({ "id": id, "method": method, "params": params });
        if let Some(sid) = session_id {
            payload["sessionId"] = Value::String(sid.to_owned());
        }
        if let Err(err) = self.ws.send(Message::Text(payload.to_string().into())) {
            return Err(format!("attach_ended: send failed ({err})"));
        }
        loop {
            match self.ws.read() {
                Ok(Message::Text(text)) => {
                    let parsed: Value = serde_json::from_str(text.as_str())
                        .map_err(|e| format!("invalid JSON from CDP endpoint: {e}"))?;
                    if parsed.get("id").and_then(Value::as_u64) == Some(id) {
                        if let Some(err) = parsed.get("error") {
                            return Err(err.to_string());
                        }
                        return Ok(parsed.get("result").cloned().unwrap_or_else(|| json!({})));
                    }
                }
                Ok(Message::Close(Some(frame))) => {
                    let reason = frame.reason.to_string();
                    self.ended_reason = Some(reason.clone());
                    return Err(format!("attach_ended: {reason}"));
                }
                Ok(Message::Close(None)) => {
                    self.ended_reason = Some("closed".to_owned());
                    return Err("attach_ended: closed".to_owned());
                }
                Ok(_) => {}
                Err(err) => {
                    return Err(format!("attach_ended: read failed ({err})"));
                }
            }
        }
    }

    fn send_cdp_no_wait(&mut self, method: &str, session_id: Option<&str>, params: &Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let mut payload = json!({ "id": id, "method": method, "params": params });
        if let Some(sid) = session_id {
            payload["sessionId"] = Value::String(sid.to_owned());
        }
        self.ws
            .send(Message::Text(payload.to_string().into()))
            .expect("send raw CDP frame");
        id
    }

    fn wait_attach_ended_and_close(
        &mut self,
        expected_id: u64,
        expected_reason: &str,
    ) -> (CloseCode, String) {
        let mut saw_error = false;
        loop {
            match self.ws.read() {
                Ok(Message::Text(text)) => {
                    let parsed: Value =
                        serde_json::from_str(text.as_str()).expect("valid JSON from CDP endpoint");
                    if parsed.get("id").and_then(Value::as_u64) == Some(expected_id) {
                        assert_eq!(
                            parsed["error"]["data"]["code"],
                            json!("attach_ended"),
                            "expected attach_ended JSON-RPC error: {parsed}"
                        );
                        assert_eq!(
                            parsed["error"]["data"]["reason"],
                            json!(expected_reason),
                            "unexpected attach_ended reason: {parsed}"
                        );
                        saw_error = true;
                    }
                }
                Ok(Message::Close(Some(frame))) => {
                    assert!(
                        saw_error,
                        "expected attach_ended error for id={expected_id} before CloseFrame"
                    );
                    let reason = frame.reason.to_string();
                    self.ended_reason = Some(reason.clone());
                    return (frame.code, reason);
                }
                Ok(Message::Close(None)) => {
                    panic!("expected CloseFrame(Policy, {expected_reason:?}), got empty close");
                }
                Ok(_) => {}
                Err(err) => panic!("expected attach_ended + CloseFrame, got error: {err}"),
            }
        }
    }

    fn wait_close_frame(&mut self) -> (CloseCode, String) {
        loop {
            match self.ws.read() {
                Ok(Message::Close(Some(frame))) => {
                    let reason = frame.reason.to_string();
                    self.ended_reason = Some(reason.clone());
                    return (frame.code, reason);
                }
                Ok(Message::Close(None)) => {
                    self.ended_reason = Some(String::new());
                    return (CloseCode::Normal, String::new());
                }
                Ok(_) => {}
                Err(err) => panic!("expected WebSocket CloseFrame, got error: {err}"),
            }
        }
    }
}

async fn ws_connect(
    tracker: &TaskTracker,
    url: String,
    headers: BTreeMap<String, String>,
) -> Result<RawCdpWs, String> {
    tracker
        .spawn_blocking(move || RawCdpWs::connect(&url, &headers))
        .await
        .unwrap()
}

async fn ws_send(
    tracker: &TaskTracker,
    mut ws: RawCdpWs,
    method: &'static str,
    session_id: Option<String>,
    params: Value,
) -> (RawCdpWs, Result<Value, String>) {
    tracker
        .spawn_blocking(move || {
            let res = ws.send_cdp(method, session_id.as_deref(), &params);
            (ws, res)
        })
        .await
        .unwrap()
}

async fn ws_wait_close(tracker: &TaskTracker, mut ws: RawCdpWs) -> (RawCdpWs, (CloseCode, String)) {
    tracker
        .spawn_blocking(move || {
            let frame = ws.wait_close_frame();
            (ws, frame)
        })
        .await
        .unwrap()
}

fn bearer_token(endpoint: &CdpEndpoint) -> String {
    endpoint
        .headers()
        .get("Authorization")
        .and_then(|value| value.strip_prefix("Bearer "))
        .expect("Authorization: Bearer <token> header present")
        .to_owned()
}

/// The `page-lend-raw-websocket-on-proving-ground` client conformance case
/// (`RustMode::Linked`, ADR 0089, #1323): a raw WebSocket client attaches with
/// the header token (never in the URL), sees only the lent page's Session,
/// drives a Proving ground page, sees `session_reserved` on a second `lend()`,
/// observes idempotent `close()` + `closed`, `page_closed`, and `run_ended`
/// close reasons, and exercises `blocking::CdpEndpoint`.
///
/// Covers: `story:11-138`, `story:11-141`, `story:11-142`, `story:11-143`, `story:11-146`, `operation:page.lend`, `operation:cdp_endpoint.close`, `error:session_reserved`
#[test]
fn raw_websocket_client_attaches_to_lent_page_sees_only_its_session_and_drives_proving_ground() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "page-lend-raw-websocket-on-proving-ground",
        RustMode::Linked,
    )
    .unwrap();
    let env = TestEnv::new();
    let pg = proving_ground(&env);
    let form_url = pg.start_url("actionability/20").unwrap();
    let status_url = pg.start_url("statuses/1").unwrap();

    real_time_runtime().block_on(async {
        let tracker = TaskTracker::new();
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().await.unwrap();

        let lent_page = run.new_page().await.unwrap();
        let sibling_page = run.new_page().await.unwrap();
        let other_session = run.new_session().await.unwrap();
        let other_page = other_session.new_page().await.unwrap();

        lent_page.goto(form_url.clone()).await.unwrap();
        other_page.goto(status_url.clone()).await.unwrap();

        let endpoint = lent_page.lend().await.unwrap();
        let endpoint_clone = endpoint.clone();
        let token = bearer_token(&endpoint);

        // Token lives only in headers, never in URL or Debug output.
        assert!(
            !endpoint.url().contains(&token),
            "token leaked into URL: {}",
            endpoint.url()
        );
        assert!(
            !format!("{endpoint:?}").contains(&token),
            "token leaked into Debug: {endpoint:?}"
        );

        // Handshake without Authorization header is refused.
        assert!(
            ws_connect(&tracker, endpoint.url().to_owned(), BTreeMap::new())
                .await
                .is_err(),
            "missing Authorization header must be refused"
        );

        // Second lend on the same Session fails with `session_reserved`.
        let reserved = failure(sibling_page.lend().await);
        assert_eq!(reserved.code(), ErrorCode::SESSION_RESERVED);
        let reserved_details: SessionReservedDetails = reserved.details().unwrap();
        assert_eq!(&reserved_details.session_id, lent_page.session().id());

        // Attach with header token and inspect visible contexts & targets.
        let ws = ws_connect(
            &tracker,
            endpoint.url().to_owned(),
            endpoint.headers().clone(),
        )
        .await
        .expect("raw WebSocket client attaches with header token");

        let (ws, contexts) =
            ws_send(&tracker, ws, "Target.getBrowserContexts", None, json!({})).await;
        let contexts = contexts.unwrap();
        assert_eq!(
            contexts["browserContextIds"].as_array().map(Vec::len),
            Some(1),
            "only the lent page's Session context is visible: {contexts}"
        );

        let (ws, targets) = ws_send(&tracker, ws, "Target.getTargets", None, json!({})).await;
        let targets = targets.unwrap();
        let infos = targets["targetInfos"].as_array().unwrap();
        assert_eq!(
            infos.len(),
            1,
            "only the lent page is visible (not other Session or sibling page): {targets}"
        );
        let target_id = infos[0]["targetId"].as_str().unwrap().to_owned();

        let (ws, attached) = ws_send(
            &tracker,
            ws,
            "Target.attachToTarget",
            None,
            json!({ "targetId": target_id, "flatten": true }),
        )
        .await;
        let cdp_sid = attached.unwrap()["sessionId"].as_str().unwrap().to_owned();

        // Drive the Proving ground form page through raw CDP.
        let (ws, eval_res) = ws_send(
            &tracker,
            ws,
            "Runtime.evaluate",
            Some(cdp_sid.clone()),
            json!({
                "expression": "(() => { const el = document.querySelector('#name'); el.value = 'LentByRawWs'; return [location.href, el.value]; })()",
                "returnByValue": true
            }),
        )
        .await;
        let eval_val = &eval_res.unwrap()["result"]["value"];
        assert_eq!(eval_val[0].as_str(), Some(form_url.as_str()));
        assert_eq!(eval_val[1].as_str(), Some("LentByRawWs"));

        // 1. Explicit idempotent close() -> CloseFrame(Policy, "closed") + token revoked.
        let closed_url = endpoint.url().to_owned();
        let closed_headers = endpoint.headers().clone();
        endpoint.close().await.unwrap();
        endpoint_clone.close().await.unwrap();

        let (ws, (code, reason)) = ws_wait_close(&tracker, ws).await;
        assert_eq!(code, CloseCode::Policy);
        assert_eq!(reason, "closed");
        let (ws, after_close) = ws_send(&tracker, ws, "Target.getTargets", None, json!({})).await;
        assert!(
            after_close.unwrap_err().contains("attach_ended: closed"),
            "next call on ended WebSocket reports attach_ended: closed"
        );
        drop(ws);

        assert!(
            ws_connect(&tracker, closed_url, closed_headers)
                .await
                .is_err(),
            "revoked token must not reconnect"
        );

        // Verify the DOM mutation written by the raw CDP client persisted on the lent page.
        let read_back = lent_page
            .evaluate("document.querySelector('#name').value")
            .await
            .unwrap();
        assert_eq!(read_back, Some(json!("LentByRawWs")));

        // 1b. Library sends `Browser.close` -> answers `{}` and ends the attach so a new lend succeeds.
        let ep_browser_close = lent_page.lend().await.unwrap();
        let ws_bc = ws_connect(
            &tracker,
            ep_browser_close.url().to_owned(),
            ep_browser_close.headers().clone(),
        )
        .await
        .unwrap();
        let (ws_bc, bc_res) = ws_send(&tracker, ws_bc, "Browser.close", None, json!({})).await;
        assert_eq!(bc_res.unwrap(), json!({}));
        drop(ws_bc);
        ep_browser_close.close().await.unwrap();

        // 1c. Client disconnects -> ends the attach cleanly so a new lend succeeds.
        let ep_disconnect = lent_page.lend().await.unwrap();
        let ws_disc = ws_connect(
            &tracker,
            ep_disconnect.url().to_owned(),
            ep_disconnect.headers().clone(),
        )
        .await
        .unwrap();
        drop(ws_disc);
        ep_disconnect.close().await.unwrap();

        // 1d. Unresolved Runtime.evaluate(awaitPromise: true) in-flight on real Chromium
        //     must be cut promptly on endpoint.close() with attach_ended error + CloseFrame.
        let ep_inflight = lent_page.lend().await.unwrap();
        let ws_inflight = ws_connect(
            &tracker,
            ep_inflight.url().to_owned(),
            ep_inflight.headers().clone(),
        )
        .await
        .unwrap();
        let (ws_inflight, targets_inf) =
            ws_send(&tracker, ws_inflight, "Target.getTargets", None, json!({})).await;
        let tid_inf = targets_inf.unwrap()["targetInfos"][0]["targetId"]
            .as_str()
            .unwrap()
            .to_owned();
        let (ws_inflight, attached_inf) = ws_send(
            &tracker,
            ws_inflight,
            "Target.attachToTarget",
            None,
            json!({ "targetId": tid_inf, "flatten": true }),
        )
        .await;
        let sid_inf = attached_inf.unwrap()["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        let (ws_inflight, eval_id) = tracker
            .spawn_blocking(move || {
                let mut ws = ws_inflight;
                let id = ws.send_cdp_no_wait(
                    "Runtime.evaluate",
                    Some(&sid_inf),
                    &json!({
                        "expression": "(() => { window.__lendEvalInFlight = true; return new Promise(() => {}); })()",
                        "awaitPromise": true
                    }),
                );
                (ws, id)
            })
            .await
            .unwrap();
        // Wait deterministically until V8 has started the unresolved Promise,
        // proving `serve_connection` is parked inside `forward_raw_while_leased`.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if lent_page
                    .evaluate("Boolean(window.__lendEvalInFlight)")
                    .await
                    .unwrap()
                    == Some(json!(true))
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("unresolved Runtime.evaluate started in V8");
        tokio::time::timeout(Duration::from_secs(5), ep_inflight.close())
            .await
            .expect("endpoint.close() must not hang while Runtime.evaluate(awaitPromise: true) is in flight")
            .unwrap();
        let (ws_inflight, (code_inf, reason_inf)) = tracker
            .spawn_blocking(move || {
                let mut ws = ws_inflight;
                let frame = ws.wait_attach_ended_and_close(eval_id, "closed");
                (ws, frame)
            })
            .await
            .unwrap();
        assert_eq!((code_inf, reason_inf.as_str()), (CloseCode::Policy, "closed"));
        drop(ws_inflight);

        // 2. page.close() while attached -> CloseFrame(Policy, "page_closed").
        let ep_page_close = lent_page.lend().await.unwrap();
        let ws_page_close = ws_connect(
            &tracker,
            ep_page_close.url().to_owned(),
            ep_page_close.headers().clone(),
        )
        .await
        .unwrap();
        lent_page.close().await.unwrap();
        let (ws_page_close, (code2, reason2)) = ws_wait_close(&tracker, ws_page_close).await;
        assert_eq!(code2, CloseCode::Policy);
        assert_eq!(reason2, "page_closed");
        drop(ws_page_close);
        ep_page_close.close().await.unwrap();

        // 3. run.finish() while attached -> CloseFrame(Policy, "run_ended").
        let ep_run_end = sibling_page.lend().await.unwrap();
        let ws_run_end = ws_connect(
            &tracker,
            ep_run_end.url().to_owned(),
            ep_run_end.headers().clone(),
        )
        .await
        .unwrap();
        run.finish().await.unwrap();
        let (ws_run_end, (code3, reason3)) = ws_wait_close(&tracker, ws_run_end).await;
        assert_eq!(code3, CloseCode::Policy);
        assert_eq!(reason3, "run_ended");
        drop(ws_run_end);
        ep_run_end.close().await.unwrap();

        collie.close().await.unwrap();
        drop((other_page, other_session, sibling_page));
        tracker.close();
        tracker.wait().await;
    });

    // 4. Blocking twin (`blocking::CdpEndpoint`) on a real Proving ground page.
    let collie = blocking::Collie::connect(options(&env)).unwrap();
    let run = collie.start().send().unwrap();
    let page = run.new_page().send().unwrap();
    page.goto(form_url).send().unwrap();
    let endpoint = page.lend().send().unwrap();
    let clone = endpoint.clone();
    let token = endpoint
        .headers()
        .get("Authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap()
        .to_owned();
    assert!(!endpoint.url().contains(&token));
    assert!(!format!("{endpoint:?}").contains(&token));
    let mut ws = RawCdpWs::connect(endpoint.url(), endpoint.headers()).unwrap();
    let targets = ws.send_cdp("Target.getTargets", None, &json!({})).unwrap();
    assert_eq!(targets["targetInfos"].as_array().map(Vec::len), Some(1));
    endpoint.close().send().unwrap();
    clone.close().send().unwrap();
    let (code, reason) = ws.wait_close_frame();
    assert_eq!((code, reason.as_str()), (CloseCode::Policy, "closed"));
    run.finish().send().unwrap();
    collie.close().unwrap();
}
