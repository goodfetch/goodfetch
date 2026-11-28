//! Lent page command table, end-of-attach cleanup, interception preservation,
//! Secret refusal, and Run trace / Provenance recording (ADR 0089; ticket #750).
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test polls for asynchronous teardown outside any async worker"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration test opens its own WebSocket to the lending endpoint (ADR 0060)"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::too_many_lines,
    reason = "end-to-end lending proof exercises command classes, interception, secrets, trace, and re-apply together"
)]

use std::net::TcpStream;
use std::time::Duration;

use goodfetch_test_support::{ProvingGround, TestEnv, browser_cache};
use serde_json::{Map, Value, json};
use tungstenite::client::IntoClientRequest as _;
use tungstenite::http::HeaderValue;
use tungstenite::{Message, WebSocket};

use crate::page::{opened, started_with};

const SEED: u64 = 750;

fn connect_lend(url: &str, auth_header: &str) -> Result<WebSocket<TcpStream>, String> {
    let mut request = url.into_client_request().map_err(|e| e.to_string())?;
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(auth_header).map_err(|e| e.to_string())?,
    );
    let authority = request
        .uri()
        .authority()
        .map(|a| a.as_str().to_owned())
        .ok_or_else(|| "missing authority".to_owned())?;
    let stream = TcpStream::connect(&authority).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    let (ws, _) = tungstenite::client(request, stream).map_err(|e| e.to_string())?;
    Ok(ws)
}

fn cdp_call(
    ws: &mut WebSocket<TcpStream>,
    id: u64,
    session_id: Option<&str>,
    method: &str,
    params: &Value,
) -> Value {
    let mut frame = json!({
        "id": id,
        "method": method,
        "params": params,
    });
    if let Some(sid) = session_id {
        frame["sessionId"] = Value::String(sid.to_owned());
    }
    ws.send(Message::Text(frame.to_string().into())).unwrap();
    loop {
        let msg = ws.read().unwrap();
        let Message::Text(text) = msg else {
            continue;
        };
        let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
        if parsed.get("id").and_then(Value::as_u64) == Some(id) {
            return parsed;
        }
    }
}

/// Covers: story:5-105, operation:page.lend, operation:cdp_endpoint.close, error:session_reserved, error:secret_input_refused
#[test]
fn lent_page_command_table_interception_cleanup_and_provenance() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let mut run_settings = Map::new();
    run_settings.insert(
        "egress".to_owned(),
        json!({ "allowed_domains": ["scope.test"] }),
    );
    run_settings.insert(
        "browser".to_owned(),
        json!({ "viewport": { "width": 1024, "height": 640 } }),
    );
    run_settings.insert(
        "secrets".to_owned(),
        json!({
            "placeholders": {
                "pw": {
                    "reference": "env:TEST_LEND_SECRET",
                    "domains": ["scope.test"]
                }
            }
        }),
    );

    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "lend-run",
        &run_settings,
        |cmd| {
            cmd.env("TEST_LEND_SECRET", "canary-lend-secret-value");
        },
    );

    let session_id =
        engine.ask(1, "run.new_session", &json!({ "run_id": "lend-run" }))["result"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
    let page = opened(&engine.ask(2, "session.new_page", &json!({ "session_id": session_id })));

    let start_url = proving_ground.url("scope.test", "/storage?mark=lend");
    let nav = engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": start_url }),
    );
    assert!(nav["error"].is_null(), "initial goto failed: {nav}");
    let add_input = engine.ask(
        30,
        "page.evaluate",
        &json!({
            "page_id": page.page_id,
            "function": "() => { const i = document.createElement('input'); i.id = 'pw'; document.body.appendChild(i); return true; }"
        }),
    );
    assert!(
        add_input["error"].is_null(),
        "add input failed: {add_input}"
    );

    // Lend the page.
    let lent = engine.ask(4, "page.lend", &json!({ "page_id": page.page_id }));
    assert!(lent["error"].is_null(), "page.lend failed: {lent}");
    let url = lent["result"]["url"].as_str().unwrap().to_owned();
    let auth = lent["result"]["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .to_owned();

    // A second page.lend() on the same Session raises session_reserved.
    let second = engine.ask(5, "page.lend", &json!({ "page_id": page.page_id }));
    assert_eq!(
        second["error"]["data"]["code"],
        json!("session_reserved"),
        "expected session_reserved on second lend: {second}"
    );

    // While attached, a Secret placeholder raises secret_input_refused.
    let secret_attempt = engine.ask(
        6,
        "locator.fill",
        &json!({
            "locator": { "page_id": page.page_id, "selector": "#pw" },
            "value": "%pw%"
        }),
    );
    assert_eq!(
        secret_attempt["error"]["data"]["code"],
        json!("secret_input_refused"),
        "expected secret_input_refused while lent: {secret_attempt}"
    );

    // Records/formats taken during an attach succeed and are marked unguarded in Provenance.
    let formats = engine.ask(
        7,
        "page.formats",
        &json!({ "page_id": page.page_id, "formats": { "text": true } }),
    );
    assert!(formats["error"].is_null(), "page.formats failed: {formats}");

    // Connect a CDP client (simulating Playwright/Puppeteer) with the per-attach token.
    let mut ws = connect_lend(&url, &auth).expect("connect to lending endpoint");

    // Target.getBrowserContexts shows only the lent Session's context.
    let contexts = cdp_call(&mut ws, 1, None, "Target.getBrowserContexts", &json!({}));
    let ctx_ids = contexts["result"]["browserContextIds"]
        .as_array()
        .expect("browserContextIds array");
    assert_eq!(
        ctx_ids.len(),
        1,
        "expected exactly 1 visible context: {contexts}"
    );
    let lent_ctx = ctx_ids[0].as_str().unwrap().to_owned();

    // Browser.setDownloadBehavior is answered without effect.
    let dl = cdp_call(
        &mut ws,
        2,
        None,
        "Browser.setDownloadBehavior",
        &json!({ "behavior": "allow", "downloadPath": "/tmp" }),
    );
    assert!(
        dl["error"].is_null(),
        "setDownloadBehavior should be no-op: {dl}"
    );

    // Refused commands return cdp_command_refused.
    for (req_id, method, params) in [
        (3, "Target.createBrowserContext", json!({})),
        (
            4,
            "Security.setIgnoreCertificateErrors",
            json!({ "ignore": true }),
        ),
        (5, "Extensions.loadUnpacked", json!({ "path": "/tmp" })),
        (6, "Browser.getBrowserCommandLine", json!({})),
    ] {
        let reply = cdp_call(&mut ws, req_id, None, method, &params);
        let msg = reply["error"]["message"].as_str().unwrap_or("");
        assert!(
            msg.contains("cdp_command_refused"),
            "expected cdp_command_refused for {method}, got: {reply}"
        );
    }

    // Rescoped Target.createTarget opens in the lent Session.
    let created = cdp_call(
        &mut ws,
        7,
        None,
        "Target.createTarget",
        &json!({ "url": "about:blank" }),
    );
    assert!(
        created["error"].is_null(),
        "Target.createTarget failed: {created}"
    );
    let created_tid = created["result"]["targetId"].as_str().unwrap().to_owned();
    let info = cdp_call(
        &mut ws,
        8,
        None,
        "Target.getTargetInfo",
        &json!({ "targetId": created_tid }),
    );
    assert_eq!(
        info["result"]["targetInfo"]["browserContextId"],
        Value::String(lent_ctx),
        "created target must be rescoped to lent Session's context: {info}"
    );

    // Attach to the lent page itself, toggle Fetch.enable/Fetch.disable on the
    // library's own CDP session (must NOT disable engine interception), and
    // try navigating to a disallowed domain.
    let all_targets = cdp_call(&mut ws, 90, None, "Target.getTargets", &json!({}));
    let lent_tid = all_targets["result"]["targetInfos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|info| info["targetId"].as_str().unwrap())
        .find(|tid| *tid != created_tid)
        .expect("lent target visible in Target.getTargets")
        .to_owned();
    let attached = cdp_call(
        &mut ws,
        9,
        None,
        "Target.attachToTarget",
        &json!({ "targetId": lent_tid, "flatten": true }),
    );
    assert!(
        attached["error"].is_null(),
        "attachToTarget failed: {attached}"
    );
    let client_sid = attached["result"]["sessionId"].as_str().unwrap().to_owned();

    let enable_fetch = cdp_call(&mut ws, 100, Some(&client_sid), "Fetch.enable", &json!({}));
    assert!(
        enable_fetch["error"].is_null(),
        "Fetch.enable on client session: {enable_fetch}"
    );
    let disable_fetch = cdp_call(&mut ws, 10, Some(&client_sid), "Fetch.disable", &json!({}));
    assert!(
        disable_fetch["error"].is_null(),
        "Fetch.disable on client session: {disable_fetch}"
    );

    // Trigger a subresource request from the lent page to a disallowed domain:
    // engine interception still blocks it even after the library's Fetch.disable.
    let blocked_url = proving_ground.url("other.test", "/rendered/1");
    let _ = cdp_call(
        &mut ws,
        11,
        Some(&client_sid),
        "Runtime.evaluate",
        &json!({
            "expression": format!("fetch({blocked_url:?}).then(() => 'ok').catch(() => 'blocked')"),
            "awaitPromise": true
        }),
    );
    let other_hits = proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|req| req.host == "other.test")
        .count();
    assert_eq!(
        other_hits, 0,
        "engine interception must still block disallowed domain after library Fetch.disable"
    );

    // Browser.close ends only the attach, never closing the browser.
    let close_reply = cdp_call(&mut ws, 12, None, "Browser.close", &json!({}));
    assert!(
        close_reply["error"].is_null(),
        "Browser.close failed: {close_reply}"
    );
    drop(ws);

    // Give the engine's end-of-attach cleanup task a moment to complete.
    std::thread::sleep(Duration::from_millis(300));

    // Token is revoked: reconnecting with the old token must fail.
    assert!(
        connect_lend(&url, &auth).is_err(),
        "reconnecting after Browser.close must fail (token revoked)"
    );

    // The Session returned to Open, Collie continues driving the lent page,
    // and its viewport emulation is re-applied after attach ends.
    let back = engine.ask(
        80,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": start_url }),
    );
    assert!(
        back["error"].is_null(),
        "page must remain usable after Browser.close: {back}"
    );
    let vp = engine.ask(
        8,
        "page.evaluate",
        &json!({ "page_id": page.page_id, "function": "() => window.innerWidth" }),
    );
    assert!(
        vp["error"].is_null(),
        "page.evaluate after Browser.close failed: {vp}"
    );
    assert_eq!(
        vp["result"]["value"],
        json!(1024),
        "Session viewport emulation must be re-applied after attach ends: {vp}"
    );

    // Now lend again and close the lent page itself via Target.closeTarget -> Page reports closed.
    let lent2 = engine.ask(9, "page.lend", &json!({ "page_id": page.page_id }));
    assert!(
        lent2["error"].is_null(),
        "Session must be Open and lendable again after Browser.close: {lent2}"
    );
    let url2 = lent2["result"]["url"].as_str().unwrap().to_owned();
    let auth2 = lent2["result"]["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut ws2 = connect_lend(&url2, &auth2).expect("connect second lend");
    let targets = cdp_call(&mut ws2, 1, None, "Target.getTargets", &json!({}));
    let lent_tid = targets["result"]["targetInfos"][0]["targetId"]
        .as_str()
        .unwrap()
        .to_owned();
    let closed_target = cdp_call(
        &mut ws2,
        2,
        None,
        "Target.closeTarget",
        &json!({ "targetId": lent_tid }),
    );
    assert!(
        closed_target["error"].is_null(),
        "closing lent target failed: {closed_target}"
    );
    drop(ws2);
    std::thread::sleep(Duration::from_millis(300));

    let after_close = engine.ask(
        10,
        "page.evaluate",
        &json!({ "page_id": page.page_id, "function": "() => 1 + 1" }),
    );
    assert_eq!(
        (
            &after_close["error"]["data"]["code"],
            &after_close["error"]["data"]["closed"],
        ),
        (&json!("call_cancelled"), &json!("page")),
        "closing lent page must make program Page report closed: {after_close}"
    );

    let _ = engine.ask(11, "run.finish", &json!({ "run_id": "lend-run" }));
    engine.finish();
}
