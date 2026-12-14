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

use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    Endpoint, EndpointRunner, Listener, ListenerKind, ProvingGround, TestEnv, browser_cache,
};
use serde_json::{Map, Value, json};
use tungstenite::client::IntoClientRequest as _;
use tungstenite::http::HeaderValue;
use tungstenite::{Message, WebSocket};

use crate::page::{opened, started_with};

const SEED: u64 = 750;

fn read_provenance(home: &std::path::Path, run_id: &str) -> Vec<Value> {
    let path = HomeLayout::of(home).run_trace(run_id, RUN_TRACE_PROVENANCE);
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

pub(crate) fn connect_lend(url: &str, auth_header: &str) -> Result<WebSocket<TcpStream>, String> {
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

pub(crate) fn cdp_call(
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

pub(crate) fn attach_lent_page_session(ws: &mut WebSocket<TcpStream>, id_base: u64) -> String {
    let targets = cdp_call(ws, id_base, None, "Target.getTargets", &json!({}));
    let target_infos = targets["result"]["targetInfos"].as_array().unwrap();
    let tid = target_infos
        .iter()
        .find(|info| info["type"] == json!("page"))
        .or_else(|| target_infos.first())
        .expect("visible lent page target")["targetId"]
        .as_str()
        .unwrap()
        .to_owned();
    let attached = cdp_call(
        ws,
        id_base + 1,
        None,
        "Target.attachToTarget",
        &json!({ "targetId": tid, "flatten": true }),
    );
    assert!(
        attached["error"].is_null(),
        "attachToTarget failed: {attached}"
    );
    attached["result"]["sessionId"].as_str().unwrap().to_owned()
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
            "value": "",
            "secret": "pw"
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
        Value::String(lent_ctx.clone()),
        "created target must be rescoped to lent Session's context: {info}"
    );

    // D3: Library-created tab (`created_tid`) must ALSO remain under the
    // Session's Fetch interception and domain policy.
    let created_attached = cdp_call(
        &mut ws,
        81,
        None,
        "Target.attachToTarget",
        &json!({ "targetId": created_tid, "flatten": true }),
    );
    assert!(
        created_attached["error"].is_null(),
        "attachToTarget(created_tid) failed: {created_attached}"
    );
    let created_session = created_attached["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let allowed_created_url = proving_ground.url("scope.test", "/storage?mark=created");
    let _ = cdp_call(
        &mut ws,
        82,
        Some(&created_session),
        "Page.navigate",
        &json!({ "url": allowed_created_url }),
    );
    let blocked_url_created = proving_ground.url("other.test", "/rendered/2");
    let _ = cdp_call(
        &mut ws,
        83,
        Some(&created_session),
        "Page.navigate",
        &json!({ "url": blocked_url_created }),
    );
    let created_other_hits = proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|req| req.host == "other.test")
        .count();
    assert_eq!(
        created_other_hits, 0,
        "D3: library-created Target.createTarget tab must NOT bypass domain policy interception"
    );

    // D37: Browser.grantPermissions is rescoped to the lent context and refuses another context.
    let grant_ok = cdp_call(
        &mut ws,
        84,
        None,
        "Browser.grantPermissions",
        &json!({ "permissions": ["geolocation"] }),
    );
    assert!(
        grant_ok["error"].is_null(),
        "rescoped Browser.grantPermissions should succeed: {grant_ok}"
    );
    let grant_other = cdp_call(
        &mut ws,
        85,
        None,
        "Browser.grantPermissions",
        &json!({ "permissions": ["geolocation"], "browserContextId": "other-ctx" }),
    );
    assert!(
        grant_other["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("cdp_command_refused"),
        "foreign-context Browser.grantPermissions must be refused: {grant_other}"
    );
    let _ = lent_ctx;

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

    // Wait deterministically (no fixed sleep, D47) for the attach teardown to
    // record `lent_page_ended` in Provenance and revoke the token.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if read_provenance(env.home(), "lend-run")
            .iter()
            .any(|e| e.get("action").and_then(Value::as_str) == Some("lent_page_ended"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for lent_page_ended in provenance.jsonl"
        );
        std::thread::yield_now();
    }

    // D37: Verify Provenance recorded attach, refused command, and unguarded page.formats.
    let prov = read_provenance(env.home(), "lend-run");
    assert!(
        prov.iter().any(|e| {
            e.get("action").and_then(Value::as_str) == Some("lent_page_attached")
                && e.get("unguarded").and_then(Value::as_bool) == Some(true)
        }),
        "expected unguarded lent_page_attached in provenance: {prov:?}"
    );
    assert!(
        prov.iter()
            .any(|e| e.get("action").and_then(Value::as_str) == Some("lent_command_refused")),
        "expected lent_command_refused in provenance: {prov:?}"
    );
    assert!(
        prov.iter()
            .any(|e| e.get("unguarded").and_then(Value::as_bool) == Some(true)),
        "expected unguarded page.formats entry in provenance: {prov:?}"
    );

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

    // D37 / D47: Closing the lent target transitions PageLife to Closed
    // synchronously before Target.closeTarget replies, so the next call raises
    // `closed` (never `call_cancelled`) with no fixed sleep.
    let after_close = engine.ask(
        10,
        "page.evaluate",
        &json!({ "page_id": page.page_id, "function": "() => 1 + 1" }),
    );
    assert_eq!(
        after_close["error"]["data"]["code"],
        json!("closed"),
        "closing lent page must make program Page report closed (D37): {after_close}"
    );

    let _ = engine.ask(11, "run.finish", &json!({ "run_id": "lend-run" }));
    engine.finish();
}

/// Covers: story:5-104, operation:page.lend
#[test]
fn lent_page_listener_passes_endpoint_table() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 1).unwrap();
    let cache = browser_cache(&env).unwrap();

    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "lend-endpoint-run",
        &Map::new(),
        |_| {},
    );
    let page = opened(&engine.ask(1, "run.new_page", &json!({ "run_id": "lend-endpoint-run" })));
    let lent = engine.ask(2, "page.lend", &json!({ "page_id": page.page_id }));
    assert!(lent["error"].is_null(), "page.lend failed: {lent}");
    let url = lent["result"]["url"].as_str().unwrap().to_owned();
    let auth = lent["result"]["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .to_owned();
    let token = auth
        .strip_prefix("Bearer ")
        .expect("Authorization header carries Bearer token")
        .to_owned();
    let parsed = url::Url::parse(&url).unwrap();
    let address = SocketAddr::new(
        parsed.host_str().unwrap().parse().unwrap(),
        parsed.port().unwrap(),
    );
    let path = parsed.path().to_owned();

    let listener = Listener::new(
        ListenerKind::LentPage,
        Endpoint::LentWebSocket { address, path },
        token,
    )
    .with_other_listener_token("other-listener-token-0123456789abcdef");

    let ran =
        EndpointRunner::new(crate::endpoint::audit_verifier(&env, "lent_page")).run(&listener);
    assert_eq!(
        ran,
        Ok(()),
        "EndpointRunner failed on lent_page listener: {ran:?}"
    );

    let _ = engine.ask(3, "run.finish", &json!({ "run_id": "lend-endpoint-run" }));
    engine.finish();
}

/// A `stealth` (`basic`) Lent page keeps its Identity profile after a library
/// attaches, mutates overrides, and detaches, with re-apply running before the
/// next engine action and recorded in Provenance (ADR 0089; ticket #921).
/// Covers: story:8-101, setting:browser.access_mode, setting:stealth.fingerprint_method, setting:stealth.allow_runtime, operation:page.lend
#[test]
fn stealth_basic_lent_page_keeps_identity_and_records_reapply_in_provenance() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 2).unwrap();
    let cache = browser_cache(&env).unwrap();

    let mut run_settings = Map::new();
    run_settings.insert(
        "browser".to_owned(),
        json!({ "access_mode": "stealth", "headless": true }),
    );
    run_settings.insert(
        "stealth".to_owned(),
        json!({
            "fingerprint_method": "basic",
            "human_input": false,
            "allow_runtime": true
        }),
    );

    let run_id = "lend-stealth-basic";
    let mut engine = started_with(&env, &cache, &proving_ground, run_id, &run_settings, |_| {});
    let page = opened(&engine.ask(1, "run.new_page", &json!({ "run_id": run_id })));
    let probe_url = proving_ground.url("scope.test", "/rendered/1");
    let first = engine.ask(
        2,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": probe_url }),
    );
    assert!(
        first["error"].is_null(),
        "initial page.goto failed: {first}"
    );

    let read_identity = "() => ({ ua: navigator.userAgent, platform: navigator.platform, cores: navigator.hardwareConcurrency, w: screen.width, h: screen.height, wd: navigator.webdriver })";
    let before = engine.ask(
        3,
        "page.evaluate",
        &json!({ "page_id": page.page_id, "function": read_identity }),
    );
    assert!(
        before["error"].is_null(),
        "before evaluate failed: {before}"
    );
    let before_val = &before["result"]["value"];
    assert_ne!(before_val["wd"], json!(true));
    assert!(
        !before_val["ua"]
            .as_str()
            .unwrap_or("")
            .contains("HeadlessChrome"),
        "before UA must not contain HeadlessChrome: {before_val}"
    );

    // Lend the stealth page, attach, mutate UA/screen overrides, enable Runtime, and detach via Browser.close.
    let lent = engine.ask(4, "page.lend", &json!({ "page_id": page.page_id }));
    assert!(lent["error"].is_null(), "page.lend failed: {lent}");
    let url = lent["result"]["url"].as_str().unwrap().to_owned();
    let auth = lent["result"]["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .to_owned();

    let mut ws = connect_lend(&url, &auth).expect("connect to lent stealth page");
    let targets = cdp_call(&mut ws, 1, None, "Target.getTargets", &json!({}));
    let lent_tid = targets["result"]["targetInfos"][0]["targetId"]
        .as_str()
        .unwrap()
        .to_owned();
    let attached = cdp_call(
        &mut ws,
        2,
        None,
        "Target.attachToTarget",
        &json!({ "targetId": lent_tid, "flatten": true }),
    );
    let client_sid = attached["result"]["sessionId"].as_str().unwrap().to_owned();

    let _ = cdp_call(&mut ws, 3, Some(&client_sid), "Runtime.enable", &json!({}));
    let _ = cdp_call(
        &mut ws,
        4,
        Some(&client_sid),
        "Emulation.setUserAgentOverride",
        &json!({ "userAgent": "LibraryMutated/1.0", "platform": "MutatedOS" }),
    );
    let _ = cdp_call(
        &mut ws,
        5,
        Some(&client_sid),
        "Emulation.setDeviceMetricsOverride",
        &json!({
            "width": 412,
            "height": 317,
            "deviceScaleFactor": 1,
            "mobile": false,
            "screenWidth": 412,
            "screenHeight": 317
        }),
    );
    let close_reply = cdp_call(&mut ws, 6, None, "Browser.close", &json!({}));
    assert!(
        close_reply["error"].is_null(),
        "Browser.close: {close_reply}"
    );
    drop(ws);

    // Immediately after Browser.close (no sleep), Provenance already records fingerprint_reapplied
    // and lent_page_ended, before any next engine action runs.
    let prov = read_provenance(env.home(), run_id);
    assert!(
        prov.iter().any(|e| {
            e.get("action").and_then(Value::as_str) == Some("fingerprint_reapplied")
                && e.get("method").and_then(Value::as_str) == Some("basic")
                && e.get("page_id").and_then(Value::as_str) == Some(page.page_id.0.as_str())
                && e.get("applied").and_then(Value::as_bool) == Some(true)
        }),
        "Provenance must show fingerprint_reapplied immediately after detach: {prov:?}"
    );
    assert!(
        prov.iter().any(|e| {
            e.get("action").and_then(Value::as_str) == Some("lent_page_ended")
                && e.get("reapplied").and_then(Value::as_bool) == Some(true)
        }),
        "Provenance must show lent_page_ended with reapplied=true: {prov:?}"
    );

    // Next engine action immediately reads the restored Identity profile values, never
    // the library's overrides or the machine's own values.
    let second = engine.ask(
        5,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": probe_url }),
    );
    assert!(
        second["error"].is_null(),
        "after-detach page.goto failed: {second}"
    );
    let after = engine.ask(
        6,
        "page.evaluate",
        &json!({ "page_id": page.page_id, "function": read_identity }),
    );
    assert!(after["error"].is_null(), "after evaluate failed: {after}");
    let after_val = &after["result"]["value"];
    assert_eq!(
        after_val, before_val,
        "Identity profile must match before and after lend detach"
    );

    let _ = engine.ask(7, "run.finish", &json!({ "run_id": run_id }));
    engine.finish();
}
