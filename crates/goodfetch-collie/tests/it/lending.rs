//! Lent page command table, end-of-attach cleanup, interception preservation,
//! Secret refusal, and Run trace / Provenance recording (ADR 0089; ticket #750).
#![cfg_attr(
    unix,
    expect(
        clippy::disallowed_methods,
        reason = "synchronous integration test polls for asynchronous teardown outside any async worker"
    )
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration test opens its own WebSocket to the lending endpoint (ADR 0060)"
)]

#[cfg(unix)]
use std::net::SocketAddr;
use std::net::TcpStream;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

#[cfg(unix)]
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
#[cfg(unix)]
use goodfetch_test_client::HomeLayout;
#[cfg(unix)]
use goodfetch_test_support::{
    Endpoint, EndpointRunner, Listener, ListenerKind, ProvingGround, TestEnv, browser_cache,
};
#[cfg(unix)]
use serde_json::Map;
use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest as _;
use tungstenite::http::HeaderValue;
use tungstenite::{Message, WebSocket};

#[cfg(unix)]
use crate::page::{opened, started_with};

#[cfg(unix)]
const SEED: u64 = 750;

#[cfg(unix)]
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

pub(crate) fn cdp_call_collecting(
    ws: &mut WebSocket<TcpStream>,
    id: u64,
    session_id: Option<&str>,
    method: &str,
    params: &Value,
) -> (Value, Vec<Value>) {
    let mut frame = json!({
        "id": id,
        "method": method,
        "params": params,
    });
    if let Some(sid) = session_id {
        frame["sessionId"] = Value::String(sid.to_owned());
    }
    ws.send(Message::Text(frame.to_string().into())).unwrap();
    let mut events = Vec::new();
    loop {
        let msg = ws.read().unwrap();
        let Message::Text(text) = msg else {
            continue;
        };
        let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
        if parsed.get("id").and_then(Value::as_u64) == Some(id) {
            return (parsed, events);
        }
        events.push(parsed);
    }
}

pub(crate) fn cdp_call(
    ws: &mut WebSocket<TcpStream>,
    id: u64,
    session_id: Option<&str>,
    method: &str,
    params: &Value,
) -> Value {
    cdp_call_collecting(ws, id, session_id, method, params).0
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

/// Covers: `story:5-105`, `operation:page.lend`, `error:session_reserved`, `error:secret_input_refused`
#[cfg(unix)]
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

/// Covers: `story:5-104`, `operation:page.lend`
#[cfg(unix)]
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
/// Covers: `story:8-101`, `setting:browser.access_mode`, `setting:stealth.fingerprint_method`, `setting:stealth.allow_runtime`, `operation:page.lend`
#[cfg(unix)]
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

/// Real Collie + real Chromium end-to-end proof (ADR 0089; #806): an external
/// library speaking Playwright's CDP attach sequence (`Browser.getVersion`,
/// `Browser.setDownloadBehavior`, `Target.getTargets`, `Target.attachToTarget`,
/// clicking `<a download>` on Proving ground `files.test/files/download`, and
/// closing with `Browser.close`) leaves the Download with the Run; the program
/// saves it whole via `download.save_as` after close, and `run.discard`
/// deletes it with the Run.
///
/// Covers: `story:6-21`, `operation:page.lend`, `operation:download.save_as`, `operation:run.discard`, `event:page.download`
#[cfg(unix)]
#[test]
fn lent_page_download_on_real_chromium_is_kept_saved_after_close_and_deleted_on_discard() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 806).unwrap();
    let cache = browser_cache(&env).unwrap();
    let run_id = "lend-download-run";
    let saved_path = env.folder().join("collie-lent-export.csv");
    let after_discard_path = env.folder().join("collie-lent-after-discard.csv");

    let mut engine = started_with(&env, &cache, &proving_ground, run_id, &Map::new(), |_| {});

    let page = opened(&engine.ask(1, "run.new_page", &json!({ "run_id": run_id })));
    let download_page_url = proving_ground.url("files.test", "/files/download");
    let nav = engine.ask(
        2,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": download_page_url }),
    );
    assert!(nav["error"].is_null(), "goto /files/download failed: {nav}");

    let lent = engine.ask(3, "page.lend", &json!({ "page_id": page.page_id }));
    assert!(lent["error"].is_null(), "page.lend failed: {lent}");
    let url = lent["result"]["url"].as_str().unwrap().to_owned();
    let auth = lent["result"]["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .to_owned();

    // Subscribe to the Run's event stream before the library triggers the download.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "dl-sub",
        "method": "events.subscribe",
        "params": {},
    }));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/credit",
        "params": { "id": "dl-sub", "credits": 64 },
    }));

    // Connect over WebSocket and run Playwright's connectOverCDP download sequence.
    let mut ws = connect_lend(&url, &auth).expect("connect to lending endpoint");
    let version = cdp_call(&mut ws, 1, None, "Browser.getVersion", &json!({}));
    assert!(version["error"].is_null(), "Browser.getVersion: {version}");
    let dl_noop = cdp_call(
        &mut ws,
        2,
        None,
        "Browser.setDownloadBehavior",
        &json!({
            "behavior": "allowAndName",
            "downloadPath": "/tmp/playwright-hijack",
            "eventsEnabled": true,
        }),
    );
    assert!(dl_noop["error"].is_null(), "setDownloadBehavior: {dl_noop}");

    let sid = attach_lent_page_session(&mut ws, 10);
    let (clicked, events) = cdp_call_collecting(
        &mut ws,
        20,
        Some(&sid),
        "Runtime.evaluate",
        &json!({
            "expression": "(() => { const a = document.querySelector('a[download]'); if (!a) return false; a.click(); return true; })()",
            "returnByValue": true,
        }),
    );
    assert_eq!(
        clicked["result"]["result"]["value"],
        json!(true),
        "click download link: {clicked}"
    );

    // Wait for Browser.downloadWillBegin on the lent WS and ensure filePath never leaks.
    let assert_no_file_path = |parsed: &Value| {
        if matches!(
            parsed["method"].as_str(),
            Some("Browser.downloadProgress" | "Page.downloadProgress")
        ) {
            assert!(
                parsed["params"].get("filePath").is_none(),
                "lent WS must never receive host filePath: {parsed}"
            );
        }
    };
    for evt in &events {
        assert_no_file_path(evt);
    }
    let mut saw_begin = events
        .iter()
        .any(|evt| evt["method"] == json!("Browser.downloadWillBegin"));
    while !saw_begin {
        let msg = ws.read().expect("read lent WS event");
        let Message::Text(text) = msg else {
            continue;
        };
        let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
        assert_no_file_path(&parsed);
        if parsed["method"] == json!("Browser.downloadWillBegin") {
            saw_begin = true;
        }
    }

    let (closed, close_events) =
        cdp_call_collecting(&mut ws, 30, None, "Browser.close", &json!({}));
    for evt in &close_events {
        assert_no_file_path(evt);
    }
    assert!(closed["error"].is_null(), "Browser.close: {closed}");
    drop(ws);

    // Receive `page.download` carrying `download_id` on the Run's event stream.
    let download_event = loop {
        let msg = engine
            .next()
            .expect("engine closed before emitting page.download");
        if msg["method"] == json!("$/events")
            && let Some(batch) = msg["params"]["events"].as_array()
            && let Some(found) = batch
                .iter()
                .find(|evt| evt["event"] == json!("page.download"))
        {
            break found["data"].clone();
        }
    };
    assert_eq!(download_event["page_id"], json!(page.page_id));
    let suggested = download_event["suggested_filename"]
        .as_str()
        .expect("suggested_filename")
        .to_owned();
    assert!(
        suggested.ends_with("-export.csv"),
        "unexpected suggested_filename: {suggested}"
    );
    let download_id = download_event["download_id"]
        .as_str()
        .expect("page.download must carry download_id")
        .to_owned();

    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/cancel",
        "params": { "id": "dl-sub" },
    }));
    loop {
        let msg = engine.next().expect("reply to cancelled events.subscribe");
        if msg.get("id") == Some(&json!("dl-sub")) {
            break;
        }
    }

    // Save the lent page's Download whole AFTER the lent connection closed.
    let saved = engine.ask(
        4,
        "download.save_as",
        &json!({
            "download_id": download_id,
            "path": saved_path.display().to_string(),
        }),
    );
    assert!(saved["error"].is_null(), "download.save_as: {saved}");
    assert_eq!(saved["result"]["written"], json!(true));
    let saved_bytes = std::fs::read(&saved_path).expect("saved download exists");
    assert_eq!(
        u64::try_from(saved_bytes.len()).unwrap(),
        saved["result"]["size"].as_u64().unwrap()
    );
    let saved_text = String::from_utf8(saved_bytes).expect("export.csv is UTF-8");
    assert!(
        saved_text.starts_with("id,word\n1,"),
        "unexpected CSV body: {saved_text:?}"
    );

    // Finish and discard the Run: the lent Download must be deleted with it.
    let _ = engine.ask(5, "run.finish", &json!({ "run_id": run_id }));
    let discarded = engine.ask(6, "run.discard", &json!({ "run_id": run_id }));
    assert!(discarded["error"].is_null(), "run.discard: {discarded}");

    let after_discard = engine.ask(
        7,
        "download.save_as",
        &json!({
            "download_id": download_id,
            "path": after_discard_path.display().to_string(),
        }),
    );
    assert_eq!(
        after_discard["error"]["data"]["code"],
        json!("run_not_found"),
        "discarded Run's lent download must be gone: {after_discard}"
    );
    assert!(!after_discard_path.exists());

    engine.finish();
}

/// Real Collie + real `chrome-headless-shell` end-to-end proof (ADR 0089; #806):
/// 1. A download triggered from a same-origin `<iframe>` inside a Lent page is
///    BOTH forwarded to the lent WS (without `filePath` leak) AND kept in the
///    Run's files (`page.download` carries `download_id` and `download.save_as`
///    matches `/files/export.csv` byte-for-byte).
/// 2. Immediately after `Browser.close` (within the old 2s window), a Collie
///    `page.goto` to `/files/report.pdf` answers `{ response: null }`, emits
///    EXACTLY ONE `page.download` with `download_id: null` (proving
///    `HeadlessShell` restored `Deny` + `eventsEnabled: true` with zero
///    duplicates), and leaves zero files under `<run>/downloads/`.
///
/// Covers: `story:6-21`, `operation:page.lend`, `operation:page.goto`, `operation:download.save_as`, `event:page.download`
#[cfg(unix)]
#[test]
fn lent_page_download_from_iframe_and_post_lend_pdf_goto_on_real_chromium() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 807).unwrap();
    let cache = browser_cache(&env).unwrap();
    let run_id = "lend-iframe-pdf-run";
    let saved_path = env.folder().join("collie-iframe-export.csv");

    let mut engine = started_with(&env, &cache, &proving_ground, run_id, &Map::new(), |_| {});

    let page = opened(&engine.ask(1, "run.new_page", &json!({ "run_id": run_id })));
    let download_page_url = proving_ground.url("files.test", "/files/download");
    let pdf_url = proving_ground.url("files.test", "/files/report.pdf");
    let nav = engine.ask(
        2,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": download_page_url }),
    );
    assert!(nav["error"].is_null(), "goto /files/download failed: {nav}");

    let lent = engine.ask(3, "page.lend", &json!({ "page_id": page.page_id }));
    assert!(lent["error"].is_null(), "page.lend failed: {lent}");
    let url = lent["result"]["url"].as_str().unwrap().to_owned();
    let auth = lent["result"]["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .to_owned();

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "dl-sub",
        "method": "events.subscribe",
        "params": {},
    }));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/credit",
        "params": { "id": "dl-sub", "credits": 64 },
    }));

    let mut ws = connect_lend(&url, &auth).expect("connect to lending endpoint");
    let sid = attach_lent_page_session(&mut ws, 10);

    // Load a same-origin iframe pointing at `/files/download` and click its
    // `<a download>` link so `Browser.downloadWillBegin.frameId` is the child
    // iframe's frame ID rather than the main frame's ID.
    let (clicked, events) = cdp_call_collecting(
        &mut ws,
        20,
        Some(&sid),
        "Runtime.evaluate",
        &json!({
            "expression": "new Promise((resolve, reject) => { const f = document.createElement('iframe'); f.src = '/files/download'; f.onload = () => { const a = f.contentDocument && f.contentDocument.querySelector('a[download]'); if (!a) { reject('missing link in iframe'); return; } a.click(); resolve(true); }; f.onerror = () => reject('iframe load failed'); document.body.appendChild(f); })",
            "awaitPromise": true,
            "returnByValue": true,
        }),
    );
    assert_eq!(
        clicked["result"]["result"]["value"],
        json!(true),
        "iframe download click failed: {clicked}"
    );

    let assert_no_file_path = |parsed: &Value| {
        if matches!(
            parsed["method"].as_str(),
            Some("Browser.downloadProgress" | "Page.downloadProgress")
        ) {
            assert!(
                parsed["params"].get("filePath").is_none(),
                "lent WS must never receive host filePath: {parsed}"
            );
        }
    };
    for evt in &events {
        assert_no_file_path(evt);
    }
    let mut saw_begin = events
        .iter()
        .any(|evt| evt["method"] == json!("Browser.downloadWillBegin"));
    while !saw_begin {
        let msg = ws.read().expect("read lent WS event");
        let Message::Text(text) = msg else {
            continue;
        };
        let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
        assert_no_file_path(&parsed);
        if parsed["method"] == json!("Browser.downloadWillBegin") {
            saw_begin = true;
        }
    }

    let (closed, close_events) =
        cdp_call_collecting(&mut ws, 30, None, "Browser.close", &json!({}));
    for evt in &close_events {
        assert_no_file_path(evt);
    }
    assert!(closed["error"].is_null(), "Browser.close: {closed}");
    drop(ws);

    // Wait for the iframe's lent `page.download` event carrying `download_id`.
    let iframe_download = loop {
        let msg = engine
            .next()
            .expect("engine closed before iframe page.download");
        if msg["method"] == json!("$/events")
            && let Some(batch) = msg["params"]["events"].as_array()
            && let Some(found) = batch
                .iter()
                .find(|evt| evt["event"] == json!("page.download"))
        {
            break found["data"].clone();
        }
    };
    assert_eq!(iframe_download["page_id"], json!(page.page_id));
    let download_id = iframe_download["download_id"]
        .as_str()
        .expect("iframe lent download must carry download_id")
        .to_owned();

    // IMMEDIATELY after Browser.close (inside the 2s window), run Collie
    // `page.goto` to `/files/report.pdf`. Run-level download capture must be
    // restored on the browser context (#806 + #3288), so `page.goto` answers
    // `response: null` and emits EXACTLY ONE `page.download` carrying its own
    // Run-scoped `download_id`.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 40,
        "method": "page.goto",
        "params": { "page_id": page.page_id, "url": pdf_url },
    }));
    let mut post_lend_downloads = Vec::new();
    let pdf_goto_reply = loop {
        let msg = engine.next().expect("engine closed before pdf page.goto");
        if msg["method"] == json!("$/events")
            && let Some(batch) = msg["params"]["events"].as_array()
        {
            for evt in batch {
                if evt["event"] == json!("page.download") {
                    post_lend_downloads.push(evt["data"].clone());
                }
            }
            continue;
        }
        if msg.get("id") == Some(&json!(40)) {
            break msg;
        }
    };
    assert!(
        pdf_goto_reply["error"].is_null(),
        "post-lend PDF page.goto failed: {pdf_goto_reply}"
    );
    assert_eq!(
        pdf_goto_reply["result"]["response"],
        Value::Null,
        "PDF navigation must answer response: null: {pdf_goto_reply}"
    );

    // Flush a round-trip evaluate + cancel subscription to collect any stray
    // duplicate `page.download` events.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 41,
        "method": "page.evaluate",
        "params": { "page_id": page.page_id, "function": "() => 1" },
    }));
    loop {
        let msg = engine.next().expect("reply to evaluate");
        if msg["method"] == json!("$/events")
            && let Some(batch) = msg["params"]["events"].as_array()
        {
            for evt in batch {
                if evt["event"] == json!("page.download") {
                    post_lend_downloads.push(evt["data"].clone());
                }
            }
            continue;
        }
        if msg.get("id") == Some(&json!(41)) {
            assert!(msg["error"].is_null(), "evaluate failed: {msg}");
            break;
        }
    }
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/cancel",
        "params": { "id": "dl-sub" },
    }));
    loop {
        let msg = engine.next().expect("reply to cancelled events.subscribe");
        if msg["method"] == json!("$/events")
            && let Some(batch) = msg["params"]["events"].as_array()
        {
            for evt in batch {
                if evt["event"] == json!("page.download") {
                    post_lend_downloads.push(evt["data"].clone());
                }
            }
            continue;
        }
        if msg.get("id") == Some(&json!("dl-sub")) {
            break;
        }
    }

    assert_eq!(
        post_lend_downloads.len(),
        1,
        "post-lend PDF navigation must emit EXACTLY ONE page.download (no duplicate): {post_lend_downloads:?}"
    );
    assert_eq!(post_lend_downloads[0]["page_id"], json!(page.page_id));
    let post_lend_download_id = post_lend_downloads[0]["download_id"]
        .as_str()
        .expect("post-lend navigation download must carry its Run-scoped download_id");
    assert_ne!(
        post_lend_download_id, download_id,
        "post-lend navigation download must have a distinct download_id from the lent download"
    );

    // Save the iframe's lent download whole and verify against `/files/export.csv`.
    let saved = engine.ask(
        42,
        "download.save_as",
        &json!({
            "download_id": download_id,
            "path": saved_path.display().to_string(),
        }),
    );
    assert!(saved["error"].is_null(), "download.save_as: {saved}");
    assert_eq!(saved["result"]["written"], json!(true));
    let saved_bytes = std::fs::read(&saved_path).expect("saved iframe export exists");
    assert_eq!(
        u64::try_from(saved_bytes.len()).unwrap(),
        saved["result"]["size"].as_u64().unwrap()
    );
    let saved_text = String::from_utf8(saved_bytes).expect("export.csv is UTF-8");
    let expected_csv = engine.ask(
        420,
        "page.evaluate",
        &json!({
            "page_id": page.page_id,
            "function": "async () => (await fetch('/files/export.csv')).text()",
        }),
    );
    assert!(
        expected_csv["error"].is_null(),
        "fetch /files/export.csv failed: {expected_csv}"
    );
    assert_eq!(
        saved_text,
        expected_csv["result"]["value"].as_str().unwrap(),
        "saved iframe download must match /files/export.csv byte-for-byte"
    );

    // Finish Run and confirm `<run>/downloads/` contains zero leftover files.
    let _ = engine.ask(43, "run.finish", &json!({ "run_id": run_id }));
    engine.finish();

    let downloads_dir = HomeLayout::of(env.home())
        .run_folder(run_id)
        .join("downloads");
    let leftovers: Vec<_> = if downloads_dir.exists() {
        std::fs::read_dir(&downloads_dir)
            .unwrap()
            .flatten()
            .collect()
    } else {
        Vec::new()
    };
    assert!(
        leftovers.is_empty(),
        "expected zero leftover files under {}: {leftovers:?}",
        downloads_dir.display()
    );
}

/// Real Collie + real Chromium proof for library-created tab downloads and
/// sequential sibling-page lending within the same Session (#806).
///
/// Covers: `story:6-21`, `operation:page.lend`, `operation:download.save_as`, `event:page.download`
#[cfg(unix)]
#[test]
fn lent_page_download_from_created_tab_and_sibling_lend_on_real_chromium() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 808).unwrap();
    let cache = browser_cache(&env).unwrap();
    let run_id = "lend-tab-sibling-run";
    let saved_tab = env.folder().join("collie-tab-export.csv");
    let saved_sibling = env.folder().join("collie-sibling-export.csv");

    let mut engine = started_with(&env, &cache, &proving_ground, run_id, &Map::new(), |_| {});
    let session_id =
        engine.ask(1, "run.new_session", &json!({ "run_id": run_id }))["result"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
    let page1 = opened(&engine.ask(2, "session.new_page", &json!({ "session_id": session_id })));
    let page2 = opened(&engine.ask(3, "session.new_page", &json!({ "session_id": session_id })));
    let download_page_url = proving_ground.url("files.test", "/files/download");

    let nav1 = engine.ask(
        4,
        "page.goto",
        &json!({ "page_id": page1.page_id, "url": download_page_url }),
    );
    assert!(nav1["error"].is_null(), "goto page1 failed: {nav1}");
    let nav2 = engine.ask(
        5,
        "page.goto",
        &json!({ "page_id": page2.page_id, "url": download_page_url }),
    );
    assert!(nav2["error"].is_null(), "goto page2 failed: {nav2}");

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "dl-sub",
        "method": "events.subscribe",
        "params": {},
    }));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/credit",
        "params": { "id": "dl-sub", "credits": 64 },
    }));

    let mut seen = Vec::new();
    let mut ask_collecting_downloads =
        |engine: &mut goodfetch_test_client::Attached, id: u64, method: &str, params: &Value| {
            engine.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            }));
            loop {
                let msg = engine
                    .next()
                    .unwrap_or_else(|| panic!("engine closed before reply to {method} ({id})"));
                if msg["method"] == json!("$/events")
                    && let Some(batch) = msg["params"]["events"].as_array()
                {
                    for evt in batch {
                        if evt["event"] == json!("page.download") {
                            seen.push(evt["data"].clone());
                        }
                    }
                    continue;
                }
                if msg.get("id") == Some(&json!(id)) {
                    return msg;
                }
            }
        };

    // 1. Lend page1, create a tab via Target.createTarget pointing at
    //    `/files/download`, trigger `<a download>` in that created tab, close.
    let lent1 = ask_collecting_downloads(
        &mut engine,
        6,
        "page.lend",
        &json!({ "page_id": page1.page_id }),
    );
    assert!(lent1["error"].is_null(), "page1 lend failed: {lent1}");
    let mut ws1 = connect_lend(
        lent1["result"]["url"].as_str().unwrap(),
        lent1["result"]["headers"]["Authorization"]
            .as_str()
            .unwrap(),
    )
    .expect("connect page1 lend");
    let created = cdp_call(
        &mut ws1,
        1,
        None,
        "Target.createTarget",
        &json!({ "url": download_page_url }),
    );
    assert!(created["error"].is_null(), "createTarget failed: {created}");
    let created_tid = created["result"]["targetId"].as_str().unwrap().to_owned();
    let attached = cdp_call(
        &mut ws1,
        2,
        None,
        "Target.attachToTarget",
        &json!({ "targetId": created_tid, "flatten": true }),
    );
    assert!(
        attached["error"].is_null(),
        "attach created tab: {attached}"
    );
    let tab_sid = attached["result"]["sessionId"].as_str().unwrap().to_owned();
    let (clicked1, events1) = cdp_call_collecting(
        &mut ws1,
        3,
        Some(&tab_sid),
        "Runtime.evaluate",
        &json!({
            "expression": "new Promise((resolve) => { const go = () => { const a = document.querySelector('a[download]'); if (a) { a.click(); resolve(true); } else { setTimeout(go, 20); } }; go(); })",
            "awaitPromise": true,
            "returnByValue": true,
        }),
    );
    assert_eq!(clicked1["result"]["result"]["value"], json!(true));
    let mut saw_begin1 = events1
        .iter()
        .any(|evt| evt["method"] == json!("Browser.downloadWillBegin"));
    while !saw_begin1 {
        let msg = ws1.read().expect("read ws1 event");
        if let Message::Text(text) = msg {
            let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
            if parsed["method"] == json!("Browser.downloadWillBegin") {
                saw_begin1 = true;
            }
        }
    }
    let closed1 = cdp_call(&mut ws1, 4, None, "Browser.close", &json!({}));
    assert!(closed1["error"].is_null(), "ws1 Browser.close: {closed1}");
    drop(ws1);

    // 2. Immediately lend sibling page2 in the SAME Session and trigger a
    //    download there too.
    let lent2 = ask_collecting_downloads(
        &mut engine,
        7,
        "page.lend",
        &json!({ "page_id": page2.page_id }),
    );
    assert!(lent2["error"].is_null(), "page2 lend failed: {lent2}");
    let mut ws2 = connect_lend(
        lent2["result"]["url"].as_str().unwrap(),
        lent2["result"]["headers"]["Authorization"]
            .as_str()
            .unwrap(),
    )
    .expect("connect page2 lend");
    let sid2 = attach_lent_page_session(&mut ws2, 10);
    let (clicked2, events2) = cdp_call_collecting(
        &mut ws2,
        20,
        Some(&sid2),
        "Runtime.evaluate",
        &json!({
            "expression": "(() => { const a = document.querySelector('a[download]'); if (!a) return false; a.click(); return true; })()",
            "returnByValue": true,
        }),
    );
    assert_eq!(clicked2["result"]["result"]["value"], json!(true));
    let mut saw_begin2 = events2
        .iter()
        .any(|evt| evt["method"] == json!("Browser.downloadWillBegin"));
    while !saw_begin2 {
        let msg = ws2.read().expect("read ws2 event");
        if let Message::Text(text) = msg {
            let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
            if parsed["method"] == json!("Browser.downloadWillBegin") {
                saw_begin2 = true;
            }
        }
    }
    let closed2 = cdp_call(&mut ws2, 30, None, "Browser.close", &json!({}));
    assert!(closed2["error"].is_null(), "ws2 Browser.close: {closed2}");
    drop(ws2);

    // Collect both `page.download` events (one for page1's created tab, one for page2).
    while seen.len() < 2 {
        let msg = engine.next().expect("engine closed before 2 downloads");
        if msg["method"] == json!("$/events")
            && let Some(batch) = msg["params"]["events"].as_array()
        {
            for evt in batch {
                if evt["event"] == json!("page.download") {
                    seen.push(evt["data"].clone());
                }
            }
        }
    }
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/cancel",
        "params": { "id": "dl-sub" },
    }));
    loop {
        let msg = engine.next().expect("reply to cancelled events.subscribe");
        if msg["method"] == json!("$/events")
            && let Some(batch) = msg["params"]["events"].as_array()
        {
            for evt in batch {
                if evt["event"] == json!("page.download") {
                    seen.push(evt["data"].clone());
                }
            }
            continue;
        }
        if msg.get("id") == Some(&json!("dl-sub")) {
            break;
        }
    }

    let dl1 = seen
        .iter()
        .find(|d| d["page_id"] == json!(page1.page_id))
        .expect("page1 created-tab download event")["download_id"]
        .as_str()
        .expect("page1 download_id")
        .to_owned();
    let dl2 = seen
        .iter()
        .find(|d| d["page_id"] == json!(page2.page_id))
        .expect("page2 sibling-lend download event")["download_id"]
        .as_str()
        .expect("page2 download_id")
        .to_owned();

    let saved1 = engine.ask(
        8,
        "download.save_as",
        &json!({
            "download_id": dl1,
            "path": saved_tab.display().to_string(),
        }),
    );
    assert!(saved1["error"].is_null(), "download.save_as tab: {saved1}");
    assert!(
        String::from_utf8(std::fs::read(&saved_tab).expect("saved tab csv exists"))
            .unwrap()
            .starts_with("id,word\n1,")
    );

    let saved2 = engine.ask(
        9,
        "download.save_as",
        &json!({
            "download_id": dl2,
            "path": saved_sibling.display().to_string(),
        }),
    );
    assert!(
        saved2["error"].is_null(),
        "download.save_as sibling: {saved2}"
    );
    assert!(
        String::from_utf8(std::fs::read(&saved_sibling).expect("saved sibling csv exists"))
            .unwrap()
            .starts_with("id,word\n1,")
    );

    let _ = engine.ask(10, "run.finish", &json!({ "run_id": run_id }));
    engine.finish();
}
