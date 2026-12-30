//! Lending conformance cases for a crawl handler's Lent page (ADRs 0003, 0047,
//! 0086, 0087, 0089, 0143; issue #775, `story:5-113`) against Foxhound's
//! executable, Chrome for Testing, and the Proving ground:
//!
//! 1. A library's navigation on the Lent page, on a popup opened from it, and
//!    on a page created through `Target.createTarget` each pass the navigation
//!    gate once and `robots.txt`-disallowed ones are refused with
//!    `net::ERR_ABORTED` before reaching the site; a library's own direct HTTP
//!    client never reaches the gate.
//! 2. A Politeness permit wait on a Lent page is not bounded by
//!    `timeout.action`, and when a library's own shorter navigation timeout
//!    fires, follow-up commands (`Runtime.evaluate`, `Page.stopLoading`) are
//!    not head-of-line blocked and abort the navigation cleanly (ADR 0089's
//!    "to prove"). Verified against Playwright 1.65.2 on Chrome for Testing:
//!    - Gate refusal (`robots.txt`) aborts the paused document request with
//!      `AbortReason::Aborted` (`net::ERR_ABORTED`), which Playwright surfaces
//!      as `Error: page.goto: net::ERR_ABORTED at <url>`.
//!    - Permit wait longer than `timeout.action` (800 ms) but within
//!      Playwright's timeout succeeds (`Call::Navigation`).
//!    - Permit wait longer than Playwright's timeout (400 ms vs 3 s delay)
//!      rejects client-side with `TimeoutError: page.goto: Timeout 400ms
//!      exceeded.` without sending `Page.stopLoading`; cancelling via
//!      `Page.stopLoading` or `page.goto('about:blank')` aborts the pending
//!      navigation immediately without hitting the site, whereas leaving it
//!      in flight lets Chromium commit once the permit arrives.
//! 3. Requests interception no longer sees go ungated and are recorded in
//!    `trace/requests.jsonl` (`page.ungated_request`) on every page that
//!    carries the crawl's value: the Lent page, a popup opened from it, and a
//!    page the library creates via `Target.createTarget` (#720).
//! 4. When the work item's lease ends (`lease_lost`), the attach is cut with
//!    `attach_ended` and releases both requests (`Fetch.requestPaused`) and
//!    child targets (`Target.setAutoAttach(waitForDebuggerOnStart: true)`) the
//!    library paused.
//! 5. With `crawl.browser.page_reuse` on, a handler's page lent during its
//!    attempt is closed rather than released as a Spare page even when the
//!    lend ended cleanly before the handler returned (#2182 / ADR 0143).

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use goodfetch_protocol::home::{RUN_TRACE_CDP_COMMANDS, RUN_TRACE_PROVENANCE, RUN_TRACE_REQUESTS};
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{ProvingGround, TestEnv};
use serde_json::{Value, json};

use super::*;
use crate::CdpWs;

/// Opens a handler page bound to `handle`'s attempt, returning `(page_id, session_id)`.
fn new_page_and_session(inside: &mut Inside<'_>, handle: &Value) -> (String, String) {
    let opened = inside.call(
        "run.new_page",
        &json!({
            "run_id": handle["run_id"],
            "attempt": {
                "crawl_request_id": handle["crawl_request"]["id"],
                "lease_epoch": handle["lease_epoch"],
            },
        }),
    );
    let page_id = opened["result"]["page_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no page_id: {opened}"))
        .to_owned();
    let session_id = opened["result"]["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no session_id: {opened}"))
        .to_owned();
    (page_id, session_id)
}

/// Lends `page_id` and returns `(cdp_endpoint_id, ws_url, auth_header)`.
fn lend_page(inside: &mut Inside<'_>, page_id: &str) -> (String, String, String) {
    let lent = inside.call("page.lend", &json!({ "page_id": page_id }));
    let res = lent
        .get("result")
        .unwrap_or_else(|| panic!("page.lend failed: {lent}"));
    (
        res["cdp_endpoint_id"].as_str().unwrap().to_owned(),
        res["url"].as_str().unwrap().to_owned(),
        res["headers"]["Authorization"].as_str().unwrap().to_owned(),
    )
}

/// Attaches the Lent WebSocket to its single initially visible target,
/// returning `(lent_target_id, client_session_id)`.
fn attach_lent_page(ws: &mut CdpWs, next_id: &mut u64) -> (String, String) {
    let id1 = *next_id;
    *next_id += 1;
    let (targets, _) = ws.call(id1, None, "Target.getTargets", &json!({}));
    let infos = targets["result"]["targetInfos"]
        .as_array()
        .unwrap_or_else(|| panic!("Target.getTargets missing targetInfos: {targets}"));
    assert_eq!(
        infos.len(),
        1,
        "lent endpoint must expose only the lent page initially: {infos:?}"
    );
    let lent_tid = infos[0]["targetId"].as_str().unwrap().to_owned();
    let id2 = *next_id;
    *next_id += 1;
    let (attached, _) = ws.call(
        id2,
        None,
        "Target.attachToTarget",
        &json!({ "targetId": lent_tid, "flatten": true }),
    );
    let client_sid = attached["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("Target.attachToTarget failed: {attached}"))
        .to_owned();
    (lent_tid, client_sid)
}

/// Sends a direct HTTP/1.1 GET from the test process straight to `addr` for
/// `host` + `path` (representing a library's own HTTP client such as
/// Playwright's `request`), returning the HTTP status code.
fn direct_http_get(addr: &str, host: &str, path: &str, cookie: Option<&str>) -> u16 {
    let mut stream = TcpStream::connect(addr).expect("connect directly to Proving ground");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let cookie_hdr = cookie.map_or_else(String::new, |c| format!("Cookie: {c}\r\n"));
    let req =
        format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{cookie_hdr}Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    resp.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("invalid HTTP response: {resp}"))
}

fn read_trace_lines(env: &TestEnv, run_id: &str, file: &str) -> Vec<Value> {
    let path = HomeLayout::of(env.home()).run_trace(run_id, file);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

/// Navigates `session_id` to `url` over the Lent CDP WebSocket, returning the
/// raw `Page.navigate` reply, and waits for `Page.loadEventFired` when the
/// navigation was not immediately refused with `errorText`.
fn cdp_navigate(ws: &mut CdpWs, next_id: &mut u64, session_id: &str, url: &str) -> Value {
    let enable_id = *next_id;
    *next_id += 1;
    let _ = ws.call(enable_id, Some(session_id), "Page.enable", &json!({}));

    let nav_id = *next_id;
    *next_id += 1;
    let (reply, events) = ws.call(
        nav_id,
        Some(session_id),
        "Page.navigate",
        &json!({ "url": url }),
    );
    if reply["result"]["errorText"].is_string() || reply.get("error").is_some() {
        return reply;
    }
    let already_loaded = events.iter().any(|e| {
        e.get("sessionId").and_then(Value::as_str) == Some(session_id)
            && e.get("method").and_then(Value::as_str) == Some("Page.loadEventFired")
    });
    if !already_loaded {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let Some((opcode, payload)) = ws.read_frame() else {
                break;
            };
            if opcode == 0x1
                && let Ok(parsed) = serde_json::from_slice::<Value>(&payload)
                && parsed.get("sessionId").and_then(Value::as_str) == Some(session_id)
                && parsed.get("method").and_then(Value::as_str) == Some("Page.loadEventFired")
            {
                break;
            }
        }
    }
    reply
}

/// Polls `Target.getTargets` until a target other than `known` appears, then
/// attaches and returns `(target_id, session_id)`.
fn wait_for_new_target_and_attach(
    ws: &mut CdpWs,
    next_id: &mut u64,
    known: &[&str],
) -> (String, String) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let new_tid = loop {
        let id = *next_id;
        *next_id += 1;
        let (targets, _) = ws.call(id, None, "Target.getTargets", &json!({}));
        if let Some(found) = targets["result"]["targetInfos"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|info| info["targetId"].as_str())
            .find(|tid| !known.contains(tid))
        {
            break found.to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for new target beyond {known:?}: {targets}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let attach_id = *next_id;
    *next_id += 1;
    let (attached, _) = ws.call(
        attach_id,
        None,
        "Target.attachToTarget",
        &json!({ "targetId": new_tid, "flatten": true }),
    );
    let sid = attached["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("attach to {new_tid} failed: {attached}"))
        .to_owned();
    (new_tid, sid)
}

/// Polls `session.pages` until a page ID outside `known` appears.
fn wait_for_new_session_page(inside: &mut Inside<'_>, session_id: &str, known: &[&str]) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let res = inside.call("session.pages", &json!({ "session_id": session_id }));
        if let Some(found) = res["result"]["pages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find(|pid| !known.contains(pid))
        {
            return found.to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for new page in session {session_id}: {res}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Disables the engine's `Fetch` interception on `page_id` through a raw CDP
/// session (ADR 0047's case), simulating the point where interception no longer
/// sees requests on that page.
fn disable_engine_fetch_on_page(inside: &mut Inside<'_>, page_id: &str) {
    let opened = inside.call("page.new_cdp_session", &json!({ "page_id": page_id }));
    let cdp_id = opened["result"]["cdp_session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("page.new_cdp_session({page_id}) failed: {opened}"))
        .to_owned();
    let disabled = inside.call(
        "cdp_session.send",
        &json!({ "cdp_session_id": cdp_id, "method": "Fetch.disable" }),
    );
    assert!(
        disabled.get("result").is_some(),
        "cdp_session.send(Fetch.disable) failed: {disabled}"
    );
    let closed = inside.call("cdp_session.close", &json!({ "cdp_session_id": cdp_id }));
    assert!(
        closed.get("result").is_some(),
        "cdp_session.close failed: {closed}"
    );
}

/// A library's navigations on a handler's Lent page, on a popup opened from
/// it, and on a page created via `Target.createTarget` each pass the
/// navigation gate once (paced by Politeness), and `robots.txt`-disallowed
/// navigations on all three are refused with `net::ERR_ABORTED` before leaving
/// the browser; meanwhile, a library's own HTTP client sending directly from
/// the client process never reaches the navigation gate (ADRs 0086, 0087,
/// 0089; #775).
///
/// Covers: `story:5-113`, `setting:fetch.tier`, `setting:politeness.domain.delay`, `operation:page.lend`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end lending conformance case verifying gate admission, robots.txt refusal across lent page/popup/created tab, and direct HTTP client bypass"
)]
fn library_navigations_on_lent_page_popup_and_created_tab_pass_gate_once_and_refuse_robots_txt() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let more = json!({
        "fetch": { "tier": "browser" },
        "politeness": { "domain": { "delay": DELAY_MILLISECONDS } },
    });

    let lent_disallowed = proving_ground.url(ROBOTS_HOST, "/private/catalog/1");
    let lent_allowed = proving_ground.url(ROBOTS_HOST, "/catalog/1");
    let popup_disallowed = proving_ground.url(ROBOTS_HOST, "/private/catalog/2");
    let popup_allowed = proving_ground.url(ROBOTS_HOST, "/catalog/2");
    let created_disallowed = proving_ground.url(ROBOTS_HOST, "/private/catalog/3");
    let created_allowed = proving_ground.url(ROBOTS_HOST, "/catalog/3");
    let direct_create_disallowed = proving_ground.url(ROBOTS_HOST, "/private/catalog/4");
    let seed_page = proving_ground.url(HISTORY, "/");

    let mut lent_refusal = Value::Null;
    let mut popup_refusal = Value::Null;
    let mut created_refusal = Value::Null;
    let mut refused_hits_before_direct = [usize::MAX; 4];
    let mut direct_http_status = 0_u16;

    let report = crawl_with(
        &mut engine,
        "lend-gate",
        &[json!({ "url": seed_page, "label": "page" })],
        &settings(&proving_ground, &more),
        &mut |inside, handle| {
            let page_id = handle["page_id"].as_str().unwrap().to_owned();
            let (_eid, ws_url, auth) = lend_page(inside, &page_id);
            let mut ws = CdpWs::connect(&ws_url, &auth).expect("lent WS connects");
            let mut next_id = 1_u64;
            let (lent_target, lent_session) = attach_lent_page(&mut ws, &mut next_id);

            // 1. Lent page: disallowed navigation refused with `net::ERR_ABORTED`,
            //    allowed navigation loads once.
            lent_refusal = cdp_navigate(&mut ws, &mut next_id, &lent_session, &lent_disallowed);
            let lent_ok = cdp_navigate(&mut ws, &mut next_id, &lent_session, &lent_allowed);
            assert!(
                lent_ok["result"]["errorText"].is_null(),
                "allowed navigation on lent page must succeed: {lent_ok}"
            );

            // 2. Popup opened from the Lent page via `window.open`: disallowed
            //    refused, allowed passes gate once.
            let open_id = next_id;
            next_id += 1;
            let (opened, _) = ws.call(
                open_id,
                Some(&lent_session),
                "Runtime.evaluate",
                &json!({ "expression": "window.open('about:blank') !== null" }),
            );
            assert_eq!(opened["result"]["result"]["value"], json!(true), "{opened}");
            let (_, popup_session) =
                wait_for_new_target_and_attach(&mut ws, &mut next_id, &[lent_target.as_str()]);
            popup_refusal = cdp_navigate(&mut ws, &mut next_id, &popup_session, &popup_disallowed);
            let popup_ok = cdp_navigate(&mut ws, &mut next_id, &popup_session, &popup_allowed);
            assert!(
                popup_ok["result"]["errorText"].is_null(),
                "allowed navigation on popup must succeed: {popup_ok}"
            );

            // 3. Page created by the library via `Target.createTarget`:
            //    disallowed refused, allowed passes gate once.
            let create_id = next_id;
            next_id += 1;
            let (created, _) = ws.call(
                create_id,
                None,
                "Target.createTarget",
                &json!({ "url": "about:blank" }),
            );
            let created_target = created["result"]["targetId"]
                .as_str()
                .unwrap_or_else(|| panic!("Target.createTarget failed: {created}"))
                .to_owned();
            let attach_created = next_id;
            next_id += 1;
            let (attached_created, _) = ws.call(
                attach_created,
                None,
                "Target.attachToTarget",
                &json!({ "targetId": created_target, "flatten": true }),
            );
            let created_session = attached_created["result"]["sessionId"]
                .as_str()
                .unwrap()
                .to_owned();
            created_refusal =
                cdp_navigate(&mut ws, &mut next_id, &created_session, &created_disallowed);
            let created_ok =
                cdp_navigate(&mut ws, &mut next_id, &created_session, &created_allowed);
            assert!(
                created_ok["result"]["errorText"].is_null(),
                "allowed navigation on created tab must succeed: {created_ok}"
            );

            // Direct `Target.createTarget({ url: disallowed })` also passes the
            // navigation gate and never reaches the site.
            let direct_create_id = next_id;
            next_id += 1;
            let _ = ws.call(
                direct_create_id,
                None,
                "Target.createTarget",
                &json!({ "url": direct_create_disallowed }),
            );

            // Confirm none of the four refused navigations reached the site
            // before sending the library's own direct HTTP request.
            refused_hits_before_direct = [
                requested(&proving_ground, ROBOTS_HOST, "/private/catalog/1"),
                requested(&proving_ground, ROBOTS_HOST, "/private/catalog/2"),
                requested(&proving_ground, ROBOTS_HOST, "/private/catalog/3"),
                requested(&proving_ground, ROBOTS_HOST, "/private/catalog/4"),
            ];

            // 4. Library's own HTTP client (outside the browser) reaches the
            //    disallowed URL directly without ever touching the navigation gate.
            let pg_addr = proving_ground.description().resolve[ROBOTS_HOST].clone();
            let parsed_disallowed = url::Url::parse(&lent_disallowed).unwrap();
            let port = parsed_disallowed.port_or_known_default().unwrap();
            direct_http_status = direct_http_get(
                &format!("{pg_addr}:{port}"),
                ROBOTS_HOST,
                "/private/catalog/1",
                None,
            );

            let close_id = next_id;
            let (closed, _) = ws.call(close_id, None, "Browser.close", &json!({}));
            assert!(closed.get("result").is_some(), "{closed}");
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    let robots_permits = permits_of(
        &env,
        &proving_ground,
        (ROBOTS_HOST, "access-policy.test"),
        &["/robots.txt", "/catalog/1", "/catalog/2", "/catalog/3"],
    );
    let ungated = read_trace_lines(&env, "lend-gate", RUN_TRACE_REQUESTS)
        .into_iter()
        .filter(|entry| entry["event"] == "page.ungated_request")
        .count();

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            lent_refusal["result"]["errorText"].as_str(),
            popup_refusal["result"]["errorText"].as_str(),
            created_refusal["result"]["errorText"].as_str(),
            refused_hits_before_direct,
            requested(&proving_ground, ROBOTS_HOST, "/private/catalog/2"),
            requested(&proving_ground, ROBOTS_HOST, "/private/catalog/3"),
            requested(&proving_ground, ROBOTS_HOST, "/private/catalog/4"),
            robots_permits,
            direct_http_status,
            requested(&proving_ground, ROBOTS_HOST, "/private/catalog/1"),
            ungated,
        ),
        (
            &json!("finished"),
            Some("net::ERR_ABORTED"),
            Some("net::ERR_ABORTED"),
            Some("net::ERR_ABORTED"),
            [0, 0, 0, 0],
            0,
            0,
            0,
            // 4 requests arrived once each (/robots.txt + 3 allowed pages), none early,
            // and exactly 3 gate admissions (once per allowed navigation; direct HTTP client ungated).
            (4, false, 3),
            200,
            1,
            0,
        ),
        "lent={lent_refusal} popup={popup_refusal} created={created_refusal}"
    );
}

/// Proves how a Politeness permit wait meets a library's own navigation
/// timeout on a Lent page (ADR 0089's "to prove"; #775):
/// - Part A: when the permit wait (3 s) exceeds `timeout.action` (800 ms) but
///   fits within the library's own timeout, `Page.navigate` waits for the
///   permit and succeeds (`Call::Navigation` uses no `timeout.action` cap).
/// - Part B: when the permit wait (3 s) exceeds the library's own timeout
///   (400 ms), follow-up commands (`Runtime.evaluate`, `Page.stopLoading`) are
///   not head-of-line blocked by the pending `Page.navigate`, complete
///   immediately, abort the navigation with `net::ERR_ABORTED`, and never send
///   the aborted request to the site.
///
/// Covers: `story:5-113`, `setting:politeness.domain.delay`, `setting:timeout.action`, `operation:page.lend`, `operation:run.new_page`
#[test]
fn a_permit_wait_on_a_lent_page_survives_timeout_action_and_meets_a_shorter_library_timeout_cleanly()
 {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let permit_delay_ms: u64 = 3_000;
    let more = json!({
        "timeout": { "action": 800 },
        "politeness": { "domain": { "delay": permit_delay_ms } },
        "site_preferences": { "respect_robots_txt": false },
    });
    let url_1 = proving_ground.url(CATALOG_HOST, "/catalog/1");
    let url_2 = proving_ground.url(CATALOG_HOST, "/catalog/2");
    let url_3 = proving_ground.url(CATALOG_HOST, "/catalog/3");

    let mut going = None;
    let mut nav2_reply = Value::Null;
    let mut nav3_reply = Value::Null;
    let mut eval_during_wait = Value::Null;

    let report = crawl_with(
        &mut engine,
        "lend-permit-timeout",
        &[json!({ "url": proving_ground.url(HISTORY, "/"), "label": "page" })],
        &settings(&proving_ground, &more),
        &mut |inside, handle| {
            let (page_id, _) = new_page_and_session(inside, handle);
            let (_eid, ws_url, auth) = lend_page(inside, &page_id);
            let mut ws = CdpWs::connect(&ws_url, &auth).expect("lent WS connects");
            let mut next_id = 1_u64;
            let (_tid, sid) = attach_lent_page(&mut ws, &mut next_id);

            // Navigation 1 starts the 3 s Politeness window on CATALOG_HOST.
            going = Some(jiff::Timestamp::now());
            let nav1 = cdp_navigate(&mut ws, &mut next_id, &sid, &url_1);
            assert!(nav1["result"]["errorText"].is_null(), "nav1 failed: {nav1}");

            // Part A: Navigation 2 waits ~3 s (> timeout.action=800 ms) and succeeds.
            nav2_reply = cdp_navigate(&mut ws, &mut next_id, &sid, &url_2);

            // Part B: Navigation 3 enters a fresh 3 s permit wait; simulate a
            // 400 ms library navigation timeout by waiting 400 ms and then
            // sending `Runtime.evaluate` + `Page.stopLoading` while id=nav3 is
            // still awaiting its permit. If `Page.stopLoading` were head-of-line
            // blocked behind `nav3`, `nav3` would wait 3 s, commit, and hit
            // `/catalog/3` instead of aborting with `net::ERR_ABORTED` and 0 hits.
            let nav3_id = next_id;
            next_id += 1;
            ws.send_cmd(
                nav3_id,
                Some(&sid),
                "Page.navigate",
                &json!({ "url": url_3 }),
            );
            std::thread::sleep(Duration::from_millis(400));

            let eval_id = next_id;
            next_id += 1;
            let stop_id = next_id;
            next_id += 1;
            ws.send_cmd(
                eval_id,
                Some(&sid),
                "Runtime.evaluate",
                &json!({ "expression": "1 + 1" }),
            );
            ws.send_cmd(stop_id, Some(&sid), "Page.stopLoading", &json!({}));

            let mut got_stop = false;
            while eval_during_wait.is_null() || nav3_reply.is_null() || !got_stop {
                let (opcode, payload) = ws.read_frame().expect("WS stayed open for cancel replies");
                if opcode != 0x1 {
                    continue;
                }
                let parsed: Value = serde_json::from_slice(&payload).unwrap();
                if parsed.get("id") == Some(&json!(eval_id)) {
                    eval_during_wait = parsed;
                } else if parsed.get("id") == Some(&json!(stop_id)) {
                    got_stop = true;
                } else if parsed.get("id") == Some(&json!(nav3_id)) {
                    nav3_reply = parsed;
                }
            }

            let close_id = next_id;
            let (closed, _) = ws.call(close_id, None, "Browser.close", &json!({}));
            assert!(closed.get("result").is_some(), "{closed}");
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    let arrived = arrivals(&proving_ground, CATALOG_HOST, &["/catalog/1", "/catalog/2"]);
    let admitted = admitted(&env, CATALOG_HOST);
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            nav2_reply["result"]["errorText"].is_null(),
            nav2_reply.get("error").is_none(),
            eval_during_wait["result"]["result"]["value"].clone(),
            nav3_reply["result"]["errorText"].as_str(),
            arrived.len(),
            admitted.len(),
            admitted_too_soon(
                &admitted,
                going.unwrap(),
                Duration::from_millis(permit_delay_ms),
            ),
            requested(&proving_ground, CATALOG_HOST, "/catalog/3"),
        ),
        (
            &json!("finished"),
            true,
            true,
            json!(2),
            Some("net::ERR_ABORTED"),
            2,
            2,
            0,
            0,
        ),
        "nav2={nav2_reply} nav3={nav3_reply} eval={eval_during_wait} admitted={admitted:?}"
    );
}

/// When interception no longer sees requests (`Fetch.disable` on the engine's
/// CDP session, ADR 0047's case), requests go ungated and are recorded in the
/// Run trace (`trace/requests.jsonl` as `page.ungated_request`) on every page
/// carrying the crawl's value: the Lent page, a popup opened from it, and a
/// page the library creates via `Target.createTarget` (ADRs 0047, 0089; #720,
/// #775).
///
/// Covers: `story:5-113`, `operation:page.lend`, `operation:page.new_cdp_session`, `operation:cdp_session.send`, `operation:cdp_session.close`, `operation:session.pages`, `operation:run.new_page`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies ungated Run trace recording on all three page kinds (lent page, popup, library-created tab)"
)]
fn ungated_requests_are_recorded_in_run_trace_on_lent_page_popup_and_created_tab() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let url_lent = proving_ground.url(ROBOTS_HOST, "/private/catalog/1");
    let url_popup = proving_ground.url(ROBOTS_HOST, "/private/catalog/2");
    let url_created = proving_ground.url(ROBOTS_HOST, "/private/catalog/3");
    let seed_page = proving_ground.url(HISTORY, "/");

    let mut page_ids = Vec::new();
    let report = crawl_with(
        &mut engine,
        "lend-ungated-all-three",
        &[json!({ "url": seed_page, "label": "page" })],
        &settings(&proving_ground, &json!({})),
        &mut |inside, handle| {
            let (lent_page_id, session_id) = new_page_and_session(inside, handle);
            let (_eid, ws_url, auth) = lend_page(inside, &lent_page_id);
            let mut ws = CdpWs::connect(&ws_url, &auth).expect("lent WS connects");
            let mut next_id = 1_u64;
            let (lent_target, lent_session) = attach_lent_page(&mut ws, &mut next_id);

            // Prime EgressRelay's 407 proxy auth credentials in this Session's
            // BrowserContext while engine Fetch is still active so later
            // ungated requests reach the site through the relay.
            let prime = cdp_navigate(&mut ws, &mut next_id, &lent_session, &seed_page);
            assert!(
                prime["result"]["errorText"].is_null(),
                "priming nav should load: {prime}"
            );

            // 1. Lent page: turn off engine Fetch interception, navigate to
            //    disallowed URL -> goes ungated & recorded in Run trace.
            disable_engine_fetch_on_page(inside, &lent_page_id);
            let r1 = cdp_navigate(&mut ws, &mut next_id, &lent_session, &url_lent);
            assert!(
                r1["result"]["errorText"].is_null(),
                "ungated lent-page nav should load: {r1}"
            );

            // 2. Popup opened from Lent page: wait for Session adoption, turn
            //    off engine Fetch on the popup page, navigate -> ungated & recorded.
            let open_id = next_id;
            next_id += 1;
            let (opened, _) = ws.call(
                open_id,
                Some(&lent_session),
                "Runtime.evaluate",
                &json!({ "expression": "window.open('about:blank') !== null" }),
            );
            assert_eq!(opened["result"]["result"]["value"], json!(true), "{opened}");
            let (_, popup_session) =
                wait_for_new_target_and_attach(&mut ws, &mut next_id, &[lent_target.as_str()]);
            let popup_page_id =
                wait_for_new_session_page(inside, &session_id, &[lent_page_id.as_str()]);
            disable_engine_fetch_on_page(inside, &popup_page_id);
            let r2 = cdp_navigate(&mut ws, &mut next_id, &popup_session, &url_popup);
            assert!(
                r2["result"]["errorText"].is_null(),
                "ungated popup nav should load: {r2}"
            );

            // 3. Page created by the library via `Target.createTarget`: wait
            //    for Session adoption, turn off engine Fetch, navigate -> ungated & recorded.
            let create_id = next_id;
            next_id += 1;
            let (created, _) = ws.call(
                create_id,
                None,
                "Target.createTarget",
                &json!({ "url": "about:blank" }),
            );
            let created_target = created["result"]["targetId"]
                .as_str()
                .unwrap_or_else(|| panic!("Target.createTarget failed: {created}"))
                .to_owned();
            let attach_id = next_id;
            next_id += 1;
            let (attached, _) = ws.call(
                attach_id,
                None,
                "Target.attachToTarget",
                &json!({ "targetId": created_target, "flatten": true }),
            );
            let created_session = attached["result"]["sessionId"].as_str().unwrap().to_owned();
            let created_page_id = wait_for_new_session_page(
                inside,
                &session_id,
                &[lent_page_id.as_str(), popup_page_id.as_str()],
            );
            disable_engine_fetch_on_page(inside, &created_page_id);
            let r3 = cdp_navigate(&mut ws, &mut next_id, &created_session, &url_created);
            assert!(
                r3["result"]["errorText"].is_null(),
                "ungated created-tab nav should load: {r3}"
            );

            page_ids = vec![lent_page_id, popup_page_id, created_page_id];
            let close_id = next_id;
            let (closed, _) = ws.call(close_id, None, "Browser.close", &json!({}));
            assert!(closed.get("result").is_some(), "{closed}");
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    let ungated_entries: Vec<Value> =
        read_trace_lines(&env, "lend-ungated-all-three", RUN_TRACE_REQUESTS)
            .into_iter()
            .filter(|entry| entry["event"] == "page.ungated_request")
            .collect();

    assert_eq!(report["result"]["lifecycle"], json!("finished"));
    assert_eq!(
        (
            requested(&proving_ground, ROBOTS_HOST, "/private/catalog/1"),
            requested(&proving_ground, ROBOTS_HOST, "/private/catalog/2"),
            requested(&proving_ground, ROBOTS_HOST, "/private/catalog/3"),
        ),
        (1, 1, 1),
        "all three requests must have gone ungated to the site once Fetch was disabled"
    );
    let has_ungated = |expected_page_id: &str, expected_url: &str| {
        ungated_entries.iter().any(|entry| {
            entry["data"]["page_id"] == json!(expected_page_id)
                && entry["data"]["url"] == json!(expected_url)
                && entry["data"]["ungated"] == json!(true)
                && entry["data"]["reason"] == json!("interception_missed")
        })
    };
    assert_eq!(
        (
            has_ungated(&page_ids[0], &url_lent),
            has_ungated(&page_ids[1], &url_popup),
            has_ungated(&page_ids[2], &url_created),
        ),
        (true, true, true),
        "expected page.ungated_request on lent page ({}), popup ({}), and created tab ({}) in {ungated_entries:?}",
        page_ids[0],
        page_ids[1],
        page_ids[2],
    );
}

/// Minimal local HTTP server used to observe paused-request and paused-worker
/// release on real Chrome for Testing when a work item's lease expires.
struct LeaseReleaseSite {
    port: u16,
    stop: Arc<AtomicBool>,
    paused_fetch_hits: Arc<AtomicUsize>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LeaseReleaseSite {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let paused_fetch_hits = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&paused_fetch_hits);
        let thread = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0_u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (content_type, body) = match path {
                    "/paused-fetch" => {
                        hits.fetch_add(1, Ordering::SeqCst);
                        ("text/plain", "released".to_owned())
                    }
                    "/host" => (
                        "text/html; charset=utf-8",
                        r#"<!doctype html><html><body>
<script>
window.startFetch = () => {
  window.__fetchPromise = fetch('/paused-fetch')
    .then(r => r.text())
    .then(text => {
      if (text === 'released') {
        document.cookie = 'fetch_resumed=1; path=/';
      }
    })
    .catch(() => {
      document.cookie = 'fetch_aborted=1; path=/';
    });
};
window.startWorker = () => {
  const blob = new Blob(["self.postMessage('resumed');"], { type: 'application/javascript' });
  const w = new Worker(URL.createObjectURL(blob));
  w.onmessage = (ev) => {
    if (ev.data === 'resumed') {
      document.cookie = 'worker_resumed=1; path=/';
    }
  };
  window.__worker = w;
};
</script>
</body></html>"#
                            .to_owned(),
                    ),
                    _ => (
                        "text/html; charset=utf-8",
                        "<html><body>ok</body></html>".to_owned(),
                    ),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        Self {
            port,
            stop,
            paused_fetch_hits,
            thread: Some(thread),
        }
    }

    fn paused_fetch_hits(&self) -> usize {
        self.paused_fetch_hits.load(Ordering::SeqCst)
    }

    fn url(&self, path: &str) -> String {
        format!("http://lease-release.test:{}{path}", self.port)
    }

    fn settings(extra: Value) -> Value {
        let mut s = json!({
            "fetch": { "tier": "http" },
            "network": { "resolve": { "lease-release.test": ["127.0.0.1"] } },
            "egress": { "private_ranges": ["lease-release.test"] },
            "politeness": { "domain": { "delay": 0 } },
            "site_preferences": { "respect_robots_txt": false },
        });
        if let (Some(obj), Value::Object(extra_obj)) = (s.as_object_mut(), extra) {
            obj.extend(extra_obj);
        }
        s
    }
}

impl Drop for LeaseReleaseSite {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// When a handler's work-item lease expires (`lease_lost`), the Lent attach is
/// cut with `attach_ended` (failing in-flight commands and closing the
/// WebSocket with `lease_lost`) and releases BOTH a request paused by the
/// library's `Fetch.enable` AND a dedicated-worker child target paused by the
/// library's `Target.setAutoAttach(waitForDebuggerOnStart: true)` on real
/// Chrome for Testing (ADRs 0003 and 0089; #775).
///
/// Covers: `story:5-113`, `setting:timeout.handler`, `operation:page.lend`, `operation:page.goto`, `operation:session.cookies`, `operation:run.new_page`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end real-Chromium lease-cut test verifying attach_ended, Fetch.requestPaused release, and waitingForDebugger worker release"
)]
fn lease_end_cuts_attach_with_attach_ended_and_releases_paused_requests_and_child_targets() {
    let env = TestEnv::new();
    let site = LeaseReleaseSite::start();
    let mut engine = engine(&env);
    let warm_seed = site.url("/warm");
    let leased_seed = site.url("/leased");
    let tail_seed = site.url("/tail");

    let mut warmed = false;
    let mut saw_attach_ended = false;
    let mut close_reason = None;
    let mut fetch_cookie_before_cut = true;
    let mut fetch_cookie_after_cut = false;
    let mut worker_cookie_before_cut = true;
    let mut worker_cookie_after_cut = false;
    let mut others = Vec::new();

    let report = crawl_with(
        &mut engine,
        "lend-lease-release",
        &[
            json!({ "url": warm_seed, "label": "page" }),
            json!({ "url": leased_seed, "label": "page" }),
            json!({ "url": tail_seed, "label": "page" }),
        ],
        &LeaseReleaseSite::settings(json!({
            "timeout": { "handler": 1_500 },
            "crawl": { "retry": { "max": 0 } },
        })),
        &mut |inside, handle| {
            if handle["crawl_request"]["url"] == warm_seed && !warmed {
                warmed = true;
                warm_up_the_browser(inside, handle);
                return json!({ "result": {} });
            }
            if handle["crawl_request"]["url"] != leased_seed {
                return json!({ "result": {} });
            }
            let (page_id, session_id) = new_page_and_session(inside, handle);
            let went = inside.call(
                "page.goto",
                &json!({ "page_id": page_id, "url": site.url("/host") }),
            );
            assert!(went.get("result").is_some(), "goto /host failed: {went}");
            let (_eid, ws_url, auth) = lend_page(inside, &page_id);
            let mut ws = CdpWs::connect(&ws_url, &auth).expect("lent WS connects");
            let mut next_id = 1_u64;
            let (_tid, sid) = attach_lent_page(&mut ws, &mut next_id);

            // Pause `/paused-fetch` at Response stage via Fetch.enable (so the
            // HTTP request leaves while the lease holds, respecting #761, and
            // its response stays stalled in `Fetch.requestPaused` until the
            // lease cut disables `Fetch`) and pause child workers via
            // `Target.setAutoAttach(waitForDebuggerOnStart: true)`.
            let id_fetch = next_id;
            next_id += 1;
            let (f_on, _) = ws.call(
                id_fetch,
                Some(&sid),
                "Fetch.enable",
                &json!({
                    "patterns": [{ "urlPattern": "*paused-fetch*", "requestStage": "Response" }]
                }),
            );
            assert!(f_on.get("result").is_some(), "Fetch.enable failed: {f_on}");

            let id_auto = next_id;
            next_id += 1;
            let (a_on, _) = ws.call(
                id_auto,
                Some(&sid),
                "Target.setAutoAttach",
                &json!({
                    "autoAttach": true,
                    "waitForDebuggerOnStart": true,
                    "flatten": true,
                }),
            );
            assert!(
                a_on.get("result").is_some(),
                "Target.setAutoAttach failed: {a_on}"
            );

            // Trigger both the paused fetch and the paused dedicated worker.
            let id_eval = next_id;
            next_id += 1;
            let (started, events) = ws.call(
                id_eval,
                Some(&sid),
                "Runtime.evaluate",
                &json!({ "expression": "window.startFetch(); window.startWorker(); true" }),
            );
            assert!(started.get("result").is_some(), "{started}");

            let mut saw_paused_req = events.iter().any(|e| e["method"] == "Fetch.requestPaused");
            let mut saw_paused_worker = events.iter().any(|e| {
                e["method"] == "Target.attachedToTarget"
                    && e["params"]["waitingForDebugger"] == json!(true)
            });
            let pause_deadline = Instant::now() + Duration::from_secs(5);
            while (!saw_paused_req || !saw_paused_worker) && Instant::now() < pause_deadline {
                let (opcode, payload) = ws
                    .read_frame()
                    .expect("WS closed before pause events arrived");
                if opcode != 0x1 {
                    continue;
                }
                let parsed: Value = serde_json::from_slice(&payload).unwrap();
                if parsed["method"] == "Fetch.requestPaused" {
                    saw_paused_req = true;
                } else if parsed["method"] == "Target.attachedToTarget"
                    && parsed["params"]["waitingForDebugger"] == json!(true)
                {
                    saw_paused_worker = true;
                }
            }
            assert!(
                saw_paused_req && saw_paused_worker,
                "expected both Fetch.requestPaused ({saw_paused_req}) and waitingForDebugger child worker ({saw_paused_worker})"
            );

            // Confirm neither the paused fetch response nor the paused worker
            // completed before the cut.
            let before_cookies =
                inside.call("session.cookies", &json!({ "session_id": session_id }));
            let has_cookie = |reply: &Value, name: &str| {
                reply["result"]["cookies"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|c| c["name"] == name)
            };
            fetch_cookie_before_cut = has_cookie(&before_cookies, "fetch_resumed");
            worker_cookie_before_cut = has_cookie(&before_cookies, "worker_resumed");

            // Keep one in-flight command pending so we also observe `attach_ended` on it.
            let pending_id = next_id;
            ws.send_cmd(
                pending_id,
                Some(&sid),
                "Runtime.evaluate",
                &json!({ "expression": "new Promise(() => {})", "awaitPromise": true }),
            );

            // Wait for the work item's lease to expire and cut the attach!
            let (frames, reason) = ws.wait_for_close_and_frames();
            close_reason = reason;
            saw_attach_ended = frames.iter().any(|f| {
                f.get("id") == Some(&json!(pending_id))
                    && f["error"]["data"]["code"] == json!("attach_ended")
                    && f["error"]["data"]["reason"] == json!("lease_lost")
            });

            // Immediately after the lease cut, both the paused Fetch response
            // AND the paused child worker must have been released by teardown!
            let eng = inside.engine();
            let release_deadline = Instant::now() + Duration::from_secs(5);
            let mut poll = 0_u64;
            while Instant::now() < release_deadline {
                poll += 1;
                let req_id = format!("cookies-after-{poll}");
                eng.send(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "session.cookies",
                    "params": { "session_id": session_id },
                }));
                let cookies = answer_to(eng, &req_id, &mut others);
                fetch_cookie_after_cut = has_cookie(&cookies, "fetch_resumed");
                worker_cookie_after_cut = has_cookie(&cookies, "worker_resumed");
                if fetch_cookie_after_cut && worker_cookie_after_cut {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }

            // Answer any tail seed delivered meanwhile so the Run finishes cleanly.
            for delivered in others
                .iter()
                .filter(|other| other["method"] == "crawl_request.handle")
            {
                eng.send(&json!({
                    "jsonrpc": "2.0", "id": delivered["id"], "result": {},
                }));
            }
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    let cleanup_failures: Vec<Value> =
        read_trace_lines(&env, "lend-lease-release", RUN_TRACE_PROVENANCE)
            .into_iter()
            .filter(|entry| entry["action"] == "lent_cleanup_failed")
            .collect();

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            saw_attach_ended,
            close_reason.as_deref(),
            fetch_cookie_before_cut,
            worker_cookie_before_cut,
            fetch_cookie_after_cut,
            worker_cookie_after_cut,
            cleanup_failures.is_empty(),
        ),
        (
            &json!("finished"),
            true,
            Some("lease_lost"),
            false,
            false,
            true,
            true,
            true,
        ),
        "fetch_after={fetch_cookie_after_cut} worker_after={worker_cookie_after_cut} cleanup_failures={cleanup_failures:?}"
    );
}

/// With `crawl.browser.page_reuse` on (default), a browser-tier handler's page
/// lent during its attempt is closed rather than released as a Spare page,
/// even when the lend ended cleanly (`cdp_endpoint.close`) before the handler
/// returned (ADRs 0089 and 0143; #775 / #2182).
///
/// Covers: `story:5-113`, `setting:crawl.browser.page_reuse`, `setting:browser.cdp_command_log`, `operation:page.lend`, `operation:cdp_endpoint.close`
#[test]
fn a_handler_page_lent_and_closed_cleanly_under_page_reuse_is_closed_not_reused() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let url_1 = proving_ground.url(CATALOG_HOST, "/catalog/1");
    let url_2 = proving_ground.url(CATALOG_HOST, "/catalog/2");
    let run_settings = settings(
        &proving_ground,
        &json!({
            "fetch": { "tier": "browser" },
            "browser": { "cdp_command_log": true },
            "crawl": {
                "handler": { "concurrency": 1 },
                "browser": { "page_reuse": true },
            },
            "session": {
                "pool": {
                    "max_size": 1,
                    "session_concurrency": 1,
                    "growth": "on_demand",
                }
            },
            "politeness": { "domain": { "delay": 0 } },
            "site_preferences": { "respect_robots_txt": false },
        }),
    );

    let mut sessions = Vec::new();
    let report = crawl_with(
        &mut engine,
        "lend-no-reuse",
        &[
            json!({ "url": url_1, "label": "page" }),
            json!({ "url": url_2, "label": "page" }),
        ],
        &run_settings,
        &mut |inside, handle| {
            let sid = handle["session"]["id"].as_str().unwrap().to_owned();
            sessions.push(sid);
            if handle["crawl_request"]["url"] == url_1 {
                let page_id = handle["page_id"].as_str().unwrap();
                let (eid, _ws_url, _auth) = lend_page(inside, page_id);
                // End the lend cleanly BEFORE the handler returns.
                let closed = inside.call("cdp_endpoint.close", &json!({ "cdp_endpoint_id": eid }));
                assert!(
                    closed.get("result").is_some(),
                    "cdp_endpoint.close failed: {closed}"
                );
            }
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    let cdp_methods: Vec<String> = read_trace_lines(&env, "lend-no-reuse", RUN_TRACE_CDP_COMMANDS)
        .into_iter()
        .filter_map(|line| line["method"].as_str().map(str::to_owned))
        .collect();
    let create_targets = cdp_methods
        .iter()
        .filter(|m| m.as_str() == "Target.createTarget")
        .count();
    let close_targets = cdp_methods
        .iter()
        .filter(|m| m.as_str() == "Target.closeTarget")
        .count();

    assert_eq!(report["result"]["lifecycle"], json!("finished"));
    assert_eq!(sessions.len(), 2, "{sessions:?}");
    assert_ne!(
        sessions[0], sessions[1],
        "Session whose page was lent must stay out of the pool: {sessions:?}"
    );
    assert!(
        create_targets >= 2 && close_targets >= 1,
        "lent page must be closed (`Target.closeTarget`) and second seed must open a fresh target rather than reusing a Spare page (create={create_targets}, close={close_targets})"
    );
}

/// When a library pauses a request using `Fetch.enable`'s default
/// `requestStage: "Request"` (Playwright's `page.route()` default) and the
/// work item's lease expires (`lease_lost`), teardown sends `Fetch.disable` on
/// the library's session, Chromium forwards the paused request to the engine's
/// `Fetch` session, and the engine aborts it locally via unleased
/// `Fetch.failRequest` (`Aborted`) so `fetch()` settles as rejected/aborted
/// immediately with ZERO bytes reaching the site (#761, #775, ADRs 0003, 0089).
///
/// Covers: `story:5-113`, `setting:timeout.handler`, `operation:page.lend`, `operation:page.goto`, `operation:session.cookies`, `operation:run.new_page`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end real-Chromium lease-cut test for default Request-stage Fetch.enable pause and zero network bytes after lease end"
)]
fn lease_end_releases_default_request_stage_fetch_pause_locally_without_hitting_site() {
    let env = TestEnv::new();
    let site = LeaseReleaseSite::start();
    let mut engine = engine(&env);
    let warm_seed = site.url("/warm");
    let leased_seed = site.url("/leased");
    let tail_seed = site.url("/tail");

    let mut warmed = false;
    let mut saw_attach_ended = false;
    let mut close_reason = None;
    let mut fetch_aborted_before_cut = true;
    let mut fetch_resumed_before_cut = true;
    let mut worker_before_cut = true;
    let mut fetch_aborted_after_cut = false;
    let mut fetch_resumed_after_cut = true;
    let mut worker_after_cut = false;
    let mut others = Vec::new();

    let report = crawl_with(
        &mut engine,
        "lend-lease-request-stage",
        &[
            json!({ "url": warm_seed, "label": "page" }),
            json!({ "url": leased_seed, "label": "page" }),
            json!({ "url": tail_seed, "label": "page" }),
        ],
        &LeaseReleaseSite::settings(json!({
            "timeout": { "handler": 1_500 },
            "crawl": { "retry": { "max": 0 } },
        })),
        &mut |inside, handle| {
            if handle["crawl_request"]["url"] == warm_seed && !warmed {
                warmed = true;
                warm_up_the_browser(inside, handle);
                return json!({ "result": {} });
            }
            if handle["crawl_request"]["url"] != leased_seed {
                return json!({ "result": {} });
            }
            let (page_id, session_id) = new_page_and_session(inside, handle);
            let went = inside.call(
                "page.goto",
                &json!({ "page_id": page_id, "url": site.url("/host") }),
            );
            assert!(went.get("result").is_some(), "goto /host failed: {went}");
            let (_eid, ws_url, auth) = lend_page(inside, &page_id);
            let mut ws = CdpWs::connect(&ws_url, &auth).expect("lent WS connects");
            let mut next_id = 1_u64;
            let (_tid, sid) = attach_lent_page(&mut ws, &mut next_id);

            // Default `requestStage: "Request"` (Playwright `page.route()` default):
            // Chromium runs library Fetch before engine Fetch (LIFO), so after
            // `Fetch.disable` on lease cut the request enters the engine's Fetch
            // session and must settle via unleased `Fetch.failRequest` without
            // hitting `/paused-fetch`.
            let id_fetch = next_id;
            next_id += 1;
            let (f_on, _) = ws.call(
                id_fetch,
                Some(&sid),
                "Fetch.enable",
                &json!({ "patterns": [{ "urlPattern": "*paused-fetch*" }] }),
            );
            assert!(f_on.get("result").is_some(), "Fetch.enable failed: {f_on}");

            let id_auto = next_id;
            next_id += 1;
            let (a_on, _) = ws.call(
                id_auto,
                Some(&sid),
                "Target.setAutoAttach",
                &json!({
                    "autoAttach": true,
                    "waitForDebuggerOnStart": true,
                    "flatten": true,
                }),
            );
            assert!(
                a_on.get("result").is_some(),
                "Target.setAutoAttach failed: {a_on}"
            );

            let id_eval = next_id;
            next_id += 1;
            let (started, events) = ws.call(
                id_eval,
                Some(&sid),
                "Runtime.evaluate",
                &json!({ "expression": "window.startFetch(); window.startWorker(); true" }),
            );
            assert!(started.get("result").is_some(), "{started}");

            let mut saw_paused_req = events.iter().any(|e| e["method"] == "Fetch.requestPaused");
            let mut saw_paused_worker = events.iter().any(|e| {
                e["method"] == "Target.attachedToTarget"
                    && e["params"]["waitingForDebugger"] == json!(true)
            });
            let pause_deadline = Instant::now() + Duration::from_secs(5);
            while (!saw_paused_req || !saw_paused_worker) && Instant::now() < pause_deadline {
                let (opcode, payload) = ws
                    .read_frame()
                    .expect("WS closed before pause events arrived");
                if opcode != 0x1 {
                    continue;
                }
                let parsed: Value = serde_json::from_slice(&payload).unwrap();
                if parsed["method"] == "Fetch.requestPaused" {
                    saw_paused_req = true;
                } else if parsed["method"] == "Target.attachedToTarget"
                    && parsed["params"]["waitingForDebugger"] == json!(true)
                {
                    saw_paused_worker = true;
                }
            }
            assert!(
                saw_paused_req && saw_paused_worker,
                "expected both default Request-stage Fetch.requestPaused ({saw_paused_req}) and paused worker ({saw_paused_worker})"
            );

            let before_cookies =
                inside.call("session.cookies", &json!({ "session_id": session_id }));
            let has_cookie = |reply: &Value, name: &str| {
                reply["result"]["cookies"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|c| c["name"] == name)
            };
            fetch_aborted_before_cut = has_cookie(&before_cookies, "fetch_aborted");
            fetch_resumed_before_cut = has_cookie(&before_cookies, "fetch_resumed");
            worker_before_cut = has_cookie(&before_cookies, "worker_resumed");

            let pending_id = next_id;
            ws.send_cmd(
                pending_id,
                Some(&sid),
                "Runtime.evaluate",
                &json!({ "expression": "new Promise(() => {})", "awaitPromise": true }),
            );

            let (frames, reason) = ws.wait_for_close_and_frames();
            close_reason = reason;
            saw_attach_ended = frames.iter().any(|f| {
                f.get("id") == Some(&json!(pending_id))
                    && f["error"]["data"]["code"] == json!("attach_ended")
                    && f["error"]["data"]["reason"] == json!("lease_lost")
            });

            // Immediately after lease cut, `fetch('/paused-fetch')` must settle
            // as aborted/rejected (`fetch_aborted=1`, NOT `fetch_resumed=1`)
            // and the paused worker must resume (`worker_resumed=1`).
            let eng = inside.engine();
            let release_deadline = Instant::now() + Duration::from_secs(5);
            let mut poll = 0_u64;
            while Instant::now() < release_deadline {
                poll += 1;
                let req_id = format!("cookies-reqstage-{poll}");
                eng.send(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "session.cookies",
                    "params": { "session_id": session_id },
                }));
                let cookies = answer_to(eng, &req_id, &mut others);
                fetch_aborted_after_cut = has_cookie(&cookies, "fetch_aborted");
                fetch_resumed_after_cut = has_cookie(&cookies, "fetch_resumed");
                worker_after_cut = has_cookie(&cookies, "worker_resumed");
                if fetch_aborted_after_cut && worker_after_cut {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }

            for delivered in others
                .iter()
                .filter(|other| other["method"] == "crawl_request.handle")
            {
                eng.send(&json!({
                    "jsonrpc": "2.0", "id": delivered["id"], "result": {},
                }));
            }
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    let cleanup_failures: Vec<Value> =
        read_trace_lines(&env, "lend-lease-request-stage", RUN_TRACE_PROVENANCE)
            .into_iter()
            .filter(|entry| entry["action"] == "lent_cleanup_failed")
            .collect();

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            saw_attach_ended,
            close_reason.as_deref(),
            fetch_aborted_before_cut,
            fetch_resumed_before_cut,
            worker_before_cut,
            fetch_aborted_after_cut,
            fetch_resumed_after_cut,
            worker_after_cut,
            site.paused_fetch_hits(),
            cleanup_failures.is_empty(),
        ),
        (
            &json!("finished"),
            true,
            Some("lease_lost"),
            false,
            false,
            false,
            true,
            false,
            true,
            0,
            true,
        ),
        "aborted_after={fetch_aborted_after_cut} resumed_after={fetch_resumed_after_cut} worker_after={worker_after_cut} hits={} cleanup_failures={cleanup_failures:?}",
        site.paused_fetch_hits()
    );
}

/// `Target.createTarget({ url })` awaiting a Politeness permit does not
/// head-of-line block follow-up commands on the Lent WebSocket: a
/// `Runtime.evaluate` sent while `Target.createTarget({ url })` is waiting on
/// its permit replies before `Target.createTarget` finishes, and the created
/// tab still passes the navigation gate once (ADRs 0086, 0089; #775).
///
/// Covers: `story:5-113`, `setting:politeness.domain.delay`, `setting:timeout.action`, `operation:page.lend`, `operation:session.pages`, `operation:run.new_page`
#[test]
fn create_target_with_url_does_not_hol_block_followup_commands_during_permit_wait() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let permit_delay_ms = 3_000_u64;
    let more = json!({
        "fetch": { "tier": "http" },
        "politeness": { "domain": { "delay": permit_delay_ms } },
        "site_preferences": { "respect_robots_txt": false },
        "timeout": { "action": 800 },
    });

    let url_1 = proving_ground.url(CATALOG_HOST, "/catalog/1");
    let url_2 = proving_ground.url(CATALOG_HOST, "/catalog/2");

    let mut going = None;
    let mut eval_reply = Value::Null;
    let mut create_reply = Value::Null;
    let mut eval_replied_before_create = false;

    let report = crawl_with(
        &mut engine,
        "lend-create-target-nonblocking",
        &[json!({ "url": proving_ground.url(HISTORY, "/"), "label": "page" })],
        &settings(&proving_ground, &more),
        &mut |inside, handle| {
            let (page_id, session_id) = new_page_and_session(inside, handle);
            let (_eid, ws_url, auth) = lend_page(inside, &page_id);
            let mut ws = CdpWs::connect(&ws_url, &auth).expect("lent WS connects");
            let mut next_id = 1_u64;
            let (_tid, sid) = attach_lent_page(&mut ws, &mut next_id);

            // Navigation 1 starts the 3 s Politeness window on CATALOG_HOST.
            going = Some(jiff::Timestamp::now());
            let nav1 = cdp_navigate(&mut ws, &mut next_id, &sid, &url_1);
            assert!(nav1["result"]["errorText"].is_null(), "nav1 failed: {nav1}");

            // Start `Target.createTarget({ url: url_2 })` without awaiting its
            // reply; wait until the created tab is adopted into `session.pages`
            // (confirming Phase 1 finished and Phase 2 `Page.navigate` is now
            // waiting on the 3 s Politeness permit).
            let create_id = next_id;
            next_id += 1;
            ws.send_cmd(
                create_id,
                None,
                "Target.createTarget",
                &json!({ "url": url_2 }),
            );
            let _created_page_id = wait_for_new_session_page(inside, &session_id, &[&page_id]);

            // Send follow-up `Runtime.evaluate("1 + 1")` on the lent page while
            // `Target.createTarget({ url })` is still awaiting its permit.
            let eval_id = next_id;
            next_id += 1;
            ws.send_cmd(
                eval_id,
                Some(&sid),
                "Runtime.evaluate",
                &json!({ "expression": "1 + 1" }),
            );

            while eval_reply.is_null() || create_reply.is_null() {
                let (opcode, payload) = ws
                    .read_frame()
                    .expect("WS stayed open for eval and createTarget replies");
                if opcode != 0x1 {
                    continue;
                }
                let parsed: Value = serde_json::from_slice(&payload).unwrap();
                if parsed.get("id") == Some(&json!(eval_id)) {
                    eval_replied_before_create = create_reply.is_null();
                    eval_reply = parsed;
                } else if parsed.get("id") == Some(&json!(create_id)) {
                    create_reply = parsed;
                }
            }

            let close_id = next_id;
            let (closed, _) = ws.call(close_id, None, "Browser.close", &json!({}));
            assert!(closed.get("result").is_some(), "{closed}");
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    let arrived = arrivals(&proving_ground, CATALOG_HOST, &["/catalog/1", "/catalog/2"]);
    let admitted = admitted(&env, CATALOG_HOST);
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            eval_reply["result"]["result"]["value"].clone(),
            eval_replied_before_create,
            create_reply["result"]["targetId"].is_string(),
            arrived.len(),
            admitted.len(),
            admitted_too_soon(
                &admitted,
                going.unwrap(),
                Duration::from_millis(permit_delay_ms),
            ),
        ),
        (&json!("finished"), json!(2), true, true, 2, 2, 0,),
        "eval={eval_reply} create={create_reply} admitted={admitted:?}"
    );
}

/// When a handler's lease ends (`lease_released`) while `Target.createTarget({ url })`
/// is awaiting a Politeness permit after creating and adopting its tab, the
/// WebSocket receives `attach_ended` (`lease_released`), teardown closes the
/// newly created tab (`Target.closeTarget`), `session.pages` returns to its
/// pre-create set (zero tab leak), and zero requests reach `/catalog/2`
/// (ADRs 0003, 0089; #775).
///
/// Covers: `story:5-113`, `setting:politeness.domain.delay`, `setting:browser.cdp_command_log`, `operation:page.lend`, `operation:session.pages`, `operation:run.new_page`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end real-Chromium lease-cut regression verifying zero tab leak when Target.createTarget({ url }) is cut mid-permit-wait"
)]
fn lease_cut_during_create_target_url_permit_wait_closes_created_tab_without_leak() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let more = json!({
        "fetch": { "tier": "http" },
        "browser": { "cdp_command_log": true },
        "politeness": { "domain": { "delay": 5_000 } },
        "site_preferences": { "respect_robots_txt": false },
        "crawl": { "handler": { "concurrency": 1 } },
    });

    let seed_1 = proving_ground.url(HISTORY, "/");
    let seed_2 = proving_ground.url(ROBOTS_HOST, "/catalog/1");
    let url_1 = proving_ground.url(CATALOG_HOST, "/catalog/1");
    let url_2 = proving_ground.url(CATALOG_HOST, "/catalog/2");

    let mut held_ws: Option<(CdpWs, u64)> = None;
    let mut session_id = String::new();
    let mut pages_before: Vec<String> = Vec::new();
    let mut pages_during_wait: Vec<String> = Vec::new();
    let mut pages_after_cut: Vec<String> = Vec::new();
    let mut saw_attach_ended = false;
    let mut close_reason = None;

    let report = crawl_with(
        &mut engine,
        "lend-create-target-lease-cut",
        &[
            json!({ "url": seed_1, "label": "page" }),
            json!({ "url": seed_2, "label": "page" }),
        ],
        &settings(&proving_ground, &more),
        &mut |inside, handle| {
            let current_url = handle["crawl_request"]["url"].as_str().unwrap_or_default();
            if current_url == seed_1 {
                let (page_id, sid_val) = new_page_and_session(inside, handle);
                session_id = sid_val;
                pages_before = inside
                    .call("session.pages", &json!({ "session_id": session_id }))["result"]["pages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();

                let (_eid, ws_url, auth) = lend_page(inside, &page_id);
                let mut ws = CdpWs::connect(&ws_url, &auth).expect("lent WS connects");
                let mut next_id = 1_u64;
                let (_tid, cdp_sid) = attach_lent_page(&mut ws, &mut next_id);

                // Navigation 1 starts the 5 s Politeness window on CATALOG_HOST.
                let nav1 = cdp_navigate(&mut ws, &mut next_id, &cdp_sid, &url_1);
                assert!(nav1["result"]["errorText"].is_null(), "nav1 failed: {nav1}");

                // Issue `Target.createTarget({ url: url_2 })` and wait until
                // the tab is created and adopted into `session.pages` while
                // Phase 2 `Page.navigate` waits on the 5 s Politeness permit.
                let create_id = next_id;
                ws.send_cmd(
                    create_id,
                    None,
                    "Target.createTarget",
                    &json!({ "url": url_2 }),
                );
                let before_refs: Vec<&str> = pages_before.iter().map(String::as_str).collect();
                let created_page_id = wait_for_new_session_page(inside, &session_id, &before_refs);
                pages_during_wait = pages_before.clone();
                pages_during_wait.push(created_page_id);

                // Keep `ws` open and return from seed_1 handler immediately so
                // `LeaseReleased` cuts the attach mid-permit-wait.
                held_ws = Some((ws, create_id));
                return json!({ "result": {} });
            }

            // In seed_2 (after seed_1's handler returned and LeaseReleased
            // fired), read the cut frames from `held_ws` and verify `session.pages`
            // has returned to `pages_before` with zero leaked tab.
            if let Some((mut ws, create_id)) = held_ws.take() {
                let (frames, reason) = ws.wait_for_close_and_frames();
                close_reason = reason;
                saw_attach_ended = frames.iter().any(|f| {
                    f.get("id") == Some(&json!(create_id))
                        && f["error"]["data"]["code"] == json!("attach_ended")
                        && f["error"]["data"]["reason"] == json!("lease_released")
                });
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                pages_after_cut = inside
                    .call("session.pages", &json!({ "session_id": session_id }))["result"]["pages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                if pages_after_cut == pages_before || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    let close_targets =
        read_trace_lines(&env, "lend-create-target-lease-cut", RUN_TRACE_CDP_COMMANDS)
            .into_iter()
            .filter(|line| line["method"] == "Target.closeTarget")
            .count();
    let cleanup_failures: Vec<Value> =
        read_trace_lines(&env, "lend-create-target-lease-cut", RUN_TRACE_PROVENANCE)
            .into_iter()
            .filter(|entry| entry["action"] == "lent_cleanup_failed")
            .collect();

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            saw_attach_ended,
            close_reason.as_deref(),
            pages_during_wait.len() == pages_before.len() + 1,
            pages_after_cut == pages_before,
            close_targets >= 1,
            requested(&proving_ground, CATALOG_HOST, "/catalog/2"),
            cleanup_failures.is_empty(),
        ),
        (
            &json!("finished"),
            true,
            Some("lease_released"),
            true,
            true,
            true,
            0,
            true,
        ),
        "before={pages_before:?} during={pages_during_wait:?} after={pages_after_cut:?} close_targets={close_targets} cleanup_failures={cleanup_failures:?}"
    );
}

/// When a lent library intercepts a gated main-frame navigation via its own
/// `Fetch.enable` + `Fetch.fulfillRequest` (LIFO before engine `Fetch`, zero
/// network bytes sent), Chromium reports a local response with no network
/// transport (`connectionId == 0`, no peer IP/port); `from_the_network` treats
/// it as non-network so zero false-positive `page.ungated_request` entries are
/// recorded in `trace/requests.jsonl` (ADRs 0047, 0089; #775).
///
/// Covers: `story:5-113`, `operation:page.lend`, `operation:run.new_page`
#[test]
fn lent_library_fetch_fulfill_on_gated_navigation_records_zero_ungated_requests() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let more = json!({
        "fetch": { "tier": "http" },
        "site_preferences": { "respect_robots_txt": false },
        "crawl": { "handler": { "concurrency": 1 } },
    });

    let seed = proving_ground.url(HISTORY, "/");
    let mocked_url = proving_ground.url(CATALOG_HOST, "/catalog/mocked-local");
    let mut observed_title = String::new();

    let report = crawl_with(
        &mut engine,
        "lend-local-fetch-fulfill",
        &[json!({ "url": seed, "label": "page" })],
        &settings(&proving_ground, &more),
        &mut |inside, handle| {
            let (page_id, _sid) = new_page_and_session(inside, handle);
            let (_eid, ws_url, auth) = lend_page(inside, &page_id);
            let mut ws = CdpWs::connect(&ws_url, &auth).expect("lent WS connects");
            let mut next_id = 1_u64;
            let (_tid, cdp_sid) = attach_lent_page(&mut ws, &mut next_id);

            let (pe, _) = ws.call(next_id, Some(&cdp_sid), "Page.enable", &json!({}));
            next_id += 1;
            assert!(pe.get("result").is_some(), "Page.enable failed: {pe}");

            let (fe, _) = ws.call(
                next_id,
                Some(&cdp_sid),
                "Fetch.enable",
                &json!({
                    "patterns": [{ "urlPattern": "*catalog/mocked-local*", "requestStage": "Request" }],
                }),
            );
            next_id += 1;
            assert!(fe.get("result").is_some(), "Fetch.enable failed: {fe}");

            let nav_id = next_id;
            next_id += 1;
            ws.send_cmd(
                nav_id,
                Some(&cdp_sid),
                "Page.navigate",
                &json!({ "url": mocked_url }),
            );

            // Wait for the library's `Fetch.requestPaused`, fulfill locally with HTML,
            // and wait for `Page.navigate` + `Page.loadEventFired` before reading `document.title`.
            let mut fulfilled = false;
            let mut nav_done = false;
            let mut loaded = false;
            let mut fulfill_id = 0_u64;
            let body_b64 = "PGh0bWw+PGhlYWQ+PHRpdGxlPk1vY2tlZExvY2FsPC90aXRsZT48L2hlYWQ+PGJvZHk+b2s8L2JvZHk+PC9odG1sPg==";
            while !(fulfilled && nav_done && loaded) {
                let (opcode, payload) =
                    ws.read_frame().expect("ws stayed open during mock fulfill");
                if opcode != 0x1 {
                    continue;
                }
                let parsed: Value = serde_json::from_slice(&payload).unwrap();
                if parsed["method"] == "Fetch.requestPaused"
                    && parsed["params"]["request"]["url"] == json!(mocked_url)
                {
                    let req_id = parsed["params"]["requestId"].as_str().unwrap().to_owned();
                    fulfill_id = next_id;
                    next_id += 1;
                    ws.send_cmd(
                        fulfill_id,
                        Some(&cdp_sid),
                        "Fetch.fulfillRequest",
                        &json!({
                            "requestId": req_id,
                            "responseCode": 200,
                            "responseHeaders": [{ "name": "content-type", "value": "text/html" }],
                            "body": body_b64,
                        }),
                    );
                } else if fulfill_id != 0 && parsed.get("id") == Some(&json!(fulfill_id)) {
                    assert!(
                        parsed.get("result").is_some(),
                        "fulfillRequest failed: {parsed}"
                    );
                    fulfilled = true;
                } else if parsed.get("id") == Some(&json!(nav_id)) {
                    assert!(
                        parsed["result"]["errorText"].is_null(),
                        "mocked Page.navigate failed: {parsed}"
                    );
                    nav_done = true;
                } else if parsed.get("sessionId").and_then(Value::as_str) == Some(cdp_sid.as_str())
                    && parsed["method"] == "Page.loadEventFired"
                {
                    loaded = true;
                }
            }

            let eval_id = next_id;
            next_id += 1;
            let (eval, _) = ws.call(
                eval_id,
                Some(&cdp_sid),
                "Runtime.evaluate",
                &json!({ "expression": "document.title", "returnByValue": true }),
            );
            observed_title = eval["result"]["result"]["value"]
                .as_str()
                .unwrap_or_default()
                .to_owned();

            let (closed, _) = ws.call(next_id, None, "Browser.close", &json!({}));
            assert!(closed.get("result").is_some(), "{closed}");
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    let ungated: Vec<Value> =
        read_trace_lines(&env, "lend-local-fetch-fulfill", RUN_TRACE_REQUESTS)
            .into_iter()
            .filter(|entry| entry["event"] == "page.ungated_request")
            .collect();

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            observed_title.as_str(),
            requested(&proving_ground, CATALOG_HOST, "/catalog/mocked-local"),
            ungated.len(),
        ),
        (&json!("finished"), "MockedLocal", 0, 0),
        "local Fetch.fulfillRequest must not record false-positive page.ungated_request: {ungated:?}"
    );
}

/// When a lent library intercepts a gated main-frame navigation via its own
/// `Fetch.enable` and rewrites the URL with `Fetch.continueRequest({ url })`
/// (LIFO before engine `Fetch`), the rewritten URL passes the engine's
/// navigation gate and reaches the site while real Chrome still reports the
/// original URL on `Network.responseReceived`; `GatedNavs` attributes the
/// initial hop without recording a false-positive `page.ungated_request`
/// (`interception_missed`) (ADRs 0047, 0089; #775).
///
/// Covers: `story:5-113`, `operation:page.lend`, `operation:run.new_page`
#[test]
fn lent_library_fetch_continue_url_rewrite_on_gated_navigation_records_zero_ungated_requests() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let more = json!({
        "fetch": { "tier": "http" },
        "site_preferences": { "respect_robots_txt": false },
        "crawl": { "handler": { "concurrency": 1 } },
    });

    let seed = proving_ground.url(HISTORY, "/");
    let original_url = proving_ground.url(CATALOG_HOST, "/catalog/1");
    let rewritten_url = proving_ground.url(CATALOG_HOST, "/catalog/2");

    let report = crawl_with(
        &mut engine,
        "lend-lifo-url-rewrite",
        &[json!({ "url": seed, "label": "page" })],
        &settings(&proving_ground, &more),
        &mut |inside, handle| {
            let (page_id, _sid) = new_page_and_session(inside, handle);
            let (_eid, ws_url, auth) = lend_page(inside, &page_id);
            let mut ws = CdpWs::connect(&ws_url, &auth).expect("lent WS connects");
            let mut next_id = 1_u64;
            let (_tid, cdp_sid) = attach_lent_page(&mut ws, &mut next_id);

            let (pe, _) = ws.call(next_id, Some(&cdp_sid), "Page.enable", &json!({}));
            next_id += 1;
            assert!(pe.get("result").is_some(), "Page.enable failed: {pe}");

            let (fe, _) = ws.call(
                next_id,
                Some(&cdp_sid),
                "Fetch.enable",
                &json!({
                    "patterns": [{ "urlPattern": "*catalog/1*", "requestStage": "Request" }],
                }),
            );
            next_id += 1;
            assert!(fe.get("result").is_some(), "Fetch.enable failed: {fe}");

            let nav_id = next_id;
            next_id += 1;
            ws.send_cmd(
                nav_id,
                Some(&cdp_sid),
                "Page.navigate",
                &json!({ "url": original_url }),
            );

            let mut continued = false;
            let mut nav_done = false;
            let mut loaded = false;
            let mut continue_id = 0_u64;
            while !(continued && nav_done && loaded) {
                let (opcode, payload) = ws
                    .read_frame()
                    .expect("ws stayed open during LIFO URL rewrite");
                if opcode != 0x1 {
                    continue;
                }
                let parsed: Value = serde_json::from_slice(&payload).unwrap();
                if parsed["method"] == "Fetch.requestPaused"
                    && parsed["params"]["request"]["url"] == json!(original_url)
                {
                    let req_id = parsed["params"]["requestId"].as_str().unwrap().to_owned();
                    continue_id = next_id;
                    next_id += 1;
                    ws.send_cmd(
                        continue_id,
                        Some(&cdp_sid),
                        "Fetch.continueRequest",
                        &json!({
                            "requestId": req_id,
                            "url": rewritten_url,
                        }),
                    );
                } else if continue_id != 0 && parsed.get("id") == Some(&json!(continue_id)) {
                    assert!(
                        parsed.get("result").is_some(),
                        "Fetch.continueRequest rewrite failed: {parsed}"
                    );
                    continued = true;
                } else if parsed.get("id") == Some(&json!(nav_id)) {
                    assert!(
                        parsed["result"]["errorText"].is_null(),
                        "rewritten Page.navigate failed: {parsed}"
                    );
                    nav_done = true;
                } else if parsed.get("sessionId").and_then(Value::as_str) == Some(cdp_sid.as_str())
                    && parsed["method"] == "Page.loadEventFired"
                {
                    loaded = true;
                }
            }

            let (closed, _) = ws.call(next_id, None, "Browser.close", &json!({}));
            assert!(closed.get("result").is_some(), "{closed}");
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    let ungated: Vec<Value> = read_trace_lines(&env, "lend-lifo-url-rewrite", RUN_TRACE_REQUESTS)
        .into_iter()
        .filter(|entry| entry["event"] == "page.ungated_request")
        .collect();

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            requested(&proving_ground, CATALOG_HOST, "/catalog/1"),
            requested(&proving_ground, CATALOG_HOST, "/catalog/2"),
            ungated.len(),
        ),
        (&json!("finished"), 0, 1, 0),
        "LIFO Fetch.continueRequest({{ url }}) rewrite must hit rewritten URL once, original URL zero times, and record zero false-positive page.ungated_request: {ungated:?}"
    );
}
