//! Resumed crawl pool Session revalidation and lost-login recovery (spec #581,
//! ticket #2393; ADRs 0002, 0006, 0092 and 0093): on the first page a resumed
//! pool Session serves (`revalidate: true`), a revoked login on `login.test`
//! is judged by `session.page_check` (or the built-in detector when the
//! Session holds a login) and sent through the recovery ladder, raising the
//! Human pause (`session.recovery.human_pause: true`) or ending `logged_out`
//! and retiring the Session for a fresh replacement (`human_pause: false`), on
//! both the Run's pool and a Label's own pool, across browser and non-browser
//! tiers, while a page with `revalidate: false` skips the extra revalidation
//! path.

use std::collections::BTreeSet;
use std::io::{Read, Write};

use goodfetch_test_support::{ProvingGround, TestEnv};
use serde_json::{Value, json};

use crate::{cli_engine, send_progress_poll};

/// Proving ground seed for `login/3` (`3.login.test`).
const SEED: u64 = 773;
const LOGIN_HOST: &str = "3.login.test";
const PUBLIC_HOST: &str = "access.test";

/// Sends a raw HTTP/1.1 request to `proving_ground`'s loopback address and
/// returns `(headers, body)`.
#[expect(
    clippy::disallowed_types,
    reason = "integration test helper opening a local loopback socket to the Proving ground"
)]
fn http_exchange(proving_ground: &ProvingGround, request: &str) -> (String, String) {
    let mut stream = std::net::TcpStream::connect(proving_ground.address()).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (headers, body) = raw
        .split_once("\r\n\r\n")
        .expect("HTTP response has header/body separator");
    (headers.to_owned(), body.to_owned())
}

/// Reads the `(username, password)` of `login/3` from `GET /tasks`.
fn login3_credentials(proving_ground: &ProvingGround) -> (String, String) {
    let (_, body) = http_exchange(
        proving_ground,
        &format!(
            "GET /tasks HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            proving_ground.address()
        ),
    );
    let parsed: Value = serde_json::from_str(&body).unwrap();
    let task = parsed["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "login/3")
        .expect("login/3 task listed");
    let account = &task["account"];
    (
        account["username"].as_str().unwrap().to_owned(),
        account["password"].as_str().unwrap().to_owned(),
    )
}

/// Logs into `3.login.test` via `POST /login` at the Proving ground's current
/// time step and returns the `session=<token>` cookie pair.
fn login3_cookie(proving_ground: &ProvingGround, username: &str, password: &str) -> String {
    let form = format!("username={username}&password={password}");
    let request = format!(
        "POST /login HTTP/1.1\r\nHost: {LOGIN_HOST}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{form}",
        form.len()
    );
    let (headers, _) = http_exchange(proving_ground, &request);
    headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("set-cookie")
                .then(|| value.trim().split(';').next().unwrap().to_owned())
        })
        .expect("POST /login sets session cookie")
}

/// Base settings reaching every Proving ground host with `durability: full`,
/// handler concurrency 1, and room in the Run pool for 1 browser Session plus
/// 1 site-file transport Session (`#2422`).
fn base_settings(proving_ground: &ProvingGround, tier: &str) -> Value {
    let resolve: serde_json::Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), json!([address])))
        .collect();
    json!({
        "network": { "resolve": resolve },
        "egress": { "private_ranges": resolve.keys().collect::<Vec<_>>() },
        "fetch": { "tier": tier },
        "run_state": { "durability": "full" },
        "crawl": { "handler": { "concurrency": 1 } },
        "session": {
            "pool": { "max_size": 2 },
        },
    })
}

fn cookie_source(cookie: &str) -> Value {
    json!({
        "kind": "cookie_header",
        "header": cookie,
        "domain": LOGIN_HOST,
    })
}

fn order_seed(proving_ground: &ProvingGround, order: &str, label: &str) -> Value {
    json!({
        "url": proving_ground.url(LOGIN_HOST, &format!("/account/orders/{order}")),
        "label": label,
    })
}

/// Starts a crawl and kills the engine as soon as the `kill_at`-th
/// `crawl_request.handle` arrives (before answering it), committing Records
/// for every earlier page.
fn start_and_kill_at(
    env: &TestEnv,
    run_id: &str,
    seeds: &[Value],
    labels: &Value,
    settings: &Value,
    kill_at: usize,
) -> Vec<Value> {
    let mut killed = cli_engine(env);
    killed.send(&json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": {
            "run_id": run_id,
            "seeds": seeds,
            "labels": labels,
            "settings": settings,
            "datasets": [{ "name": "items" }],
        },
    }));

    let mut handled = Vec::new();
    while handled.len() < kill_at {
        let message = killed.next().unwrap();
        if message["method"] == "crawl_request.handle" {
            let params = &message["params"];
            let url = params["response"]["url"]
                .as_str()
                .or_else(|| params["crawl_request"]["url"].as_str())
                .unwrap_or_default()
                .to_owned();
            handled.push(json!({
                "session": params["session"].clone(),
                "url": url,
                "tier": params["tier"].clone(),
            }));
            if handled.len() < kill_at {
                let order = url.rsplit('/').next().unwrap_or_default().to_owned();
                let push_id = format!("push-{}", handled.len());
                killed.send(&json!({
                    "jsonrpc": "2.0",
                    "id": push_id,
                    "method": "crawl_request.push",
                    "params": {
                        "run_id": params["run_id"],
                        "crawl_request_id": params["crawl_request"]["id"],
                        "lease_epoch": params["lease_epoch"],
                        "dataset": "items",
                        "records": [{ "order": order }],
                    },
                }));
                loop {
                    let reply = killed.next().unwrap();
                    if reply["id"] == push_id {
                        assert!(reply.get("result").is_some(), "push failed: {reply}");
                        break;
                    }
                }
                killed.send(&json!({
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {},
                }));
            }
        }
    }
    killed.kill();
    handled
}

/// Resumes `run_id`, optionally logging in on any engine-raised Human pause
/// (using `credentials`, or declining when `None`), commits one Record per
/// handled page, and returns `(finished_result, pauses_seen, handled_pages)`.
#[expect(
    clippy::too_many_lines,
    reason = "integration test event loop driving run.resume, run.progress, login pause handling, crawl_request.push, and run.finish"
)]
fn resume_and_finish(
    env: &TestEnv,
    run_id: &str,
    settings: &Value,
    credentials: Option<(&str, &str)>,
) -> (Value, Vec<Value>, Vec<Value>) {
    let mut engine = cli_engine(env);
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "resume",
        "method": "run.resume",
        "params": { "run_id": run_id, "settings": settings },
    }));

    let mut progress_seq = 0_u64;
    let mut pause_calls = 0_u64;
    let mut answered_pages: BTreeSet<String> = BTreeSet::new();
    let mut pauses_seen: Vec<Value> = Vec::new();
    let mut pending_login: Option<(String, String)> = None;
    let mut pending_wait: Option<(String, String)> = None;
    let mut pending_push: Option<(String, Value)> = None;
    let mut handled: Vec<Value> = Vec::new();
    let mut progress_started = false;
    let mut finish_sent = false;

    loop {
        let message = engine.next().unwrap();
        if message["id"] == "resume" {
            assert!(
                message.get("error").is_none(),
                "run.resume failed: {message}"
            );
            if !progress_started {
                progress_started = true;
                send_progress_poll(&mut engine, run_id, &mut progress_seq, None);
            }
            if !finish_sent {
                finish_sent = true;
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "finish",
                    "method": "run.finish",
                    "params": { "run_id": run_id },
                }));
            }
            continue;
        }
        if message["id"] == "finish" {
            assert!(
                message.get("error").is_none(),
                "run.finish failed: {message}"
            );
            assert!(engine.finished());
            return (message, pauses_seen, handled);
        }
        if message["method"] == "crawl_request.handle" {
            if !progress_started {
                progress_started = true;
                send_progress_poll(&mut engine, run_id, &mut progress_seq, None);
            }
            let params = &message["params"];
            let url = params["response"]["url"]
                .as_str()
                .or_else(|| params["crawl_request"]["url"].as_str())
                .unwrap_or_default()
                .to_owned();
            let order = url.rsplit('/').next().unwrap_or_default().to_owned();
            handled.push(json!({
                "session": params["session"].clone(),
                "label": params["crawl_request"]["label"].clone(),
                "tier": params["tier"].clone(),
                "url": url,
            }));
            let push_id = format!("push-{}", handled.len());
            engine.send(&json!({
                "jsonrpc": "2.0",
                "id": push_id,
                "method": "crawl_request.push",
                "params": {
                    "run_id": params["run_id"],
                    "crawl_request_id": params["crawl_request"]["id"],
                    "lease_epoch": params["lease_epoch"],
                    "dataset": "items",
                    "records": [{ "order": order }],
                },
            }));
            pending_push = Some((push_id, message["id"].clone()));
            continue;
        }
        if let Some(id) = message["id"].as_str() {
            if id.starts_with("progress-")
                && let Some(result) = message.get("result")
            {
                if let Some(pauses) = result.get("pauses").and_then(Value::as_array) {
                    for pause in pauses {
                        if let Some(page_id) = pause.get("page").and_then(Value::as_str)
                            && answered_pages.insert(page_id.to_owned())
                        {
                            pauses_seen.push(pause.clone());
                            pause_calls += 1;
                            if let Some((username, password)) = credentials {
                                let eval_id = format!("login-eval-{pause_calls}");
                                engine.send(&json!({
                                    "jsonrpc": "2.0",
                                    "id": eval_id,
                                    "method": "page.evaluate",
                                    "params": {
                                        "page_id": page_id,
                                        "function": "([u, p]) => { document.querySelector('input[name=username]').value = u; document.querySelector('input[name=password]').value = p; document.querySelector('form').submit(); }",
                                        "arg": [username, password],
                                    },
                                }));
                                pending_login = Some((eval_id, page_id.to_owned()));
                            } else {
                                engine.send(&json!({
                                    "jsonrpc": "2.0",
                                    "id": format!("answer-{pause_calls}"),
                                    "method": "page.pause_answer",
                                    "params": { "page_id": page_id, "answer": "decline" },
                                }));
                            }
                        }
                    }
                }
                if let Some(position) = result.get("position").and_then(Value::as_u64) {
                    send_progress_poll(&mut engine, run_id, &mut progress_seq, Some(position));
                }
            } else if let Some((eval_id, page_id)) = pending_login.clone()
                && id == eval_id
            {
                assert!(
                    message.get("error").is_none(),
                    "login submit evaluate failed: {message}"
                );
                pending_login = None;
                let wait_id = format!("login-wait-{pause_calls}");
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": wait_id,
                    "method": "page.wait_for_url",
                    "params": {
                        "page_id": page_id,
                        "url": { "kind": "glob", "pattern": "**/account" },
                    },
                }));
                pending_wait = Some((wait_id, page_id));
            } else if let Some((wait_id, page_id)) = pending_wait.clone()
                && id == wait_id
            {
                assert!(
                    message.get("error").is_none(),
                    "wait_for_url after login failed: {message}"
                );
                pending_wait = None;
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": format!("answer-{pause_calls}"),
                    "method": "page.pause_answer",
                    "params": { "page_id": page_id, "answer": "done" },
                }));
            } else if let Some((push_id, req_id)) = pending_push.clone()
                && id == push_id
            {
                assert!(
                    message.get("result").is_some(),
                    "crawl_request.push failed: {message}"
                );
                pending_push = None;
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {},
                }));
            } else if id.starts_with("answer-") {
                assert_eq!(
                    message["result"]["accepted"],
                    json!(true),
                    "page.pause_answer failed: {message}"
                );
            }
        }
    }
}

/// Reads all committed `"order"` values from the `"items"` dataset in `run_id`'s
/// run file.
fn committed_orders(env: &TestEnv, run_id: &str) -> Vec<String> {
    let conn = crate::run_file(env, run_id);
    let mut stmt = conn
        .prepare_cached("SELECT data FROM records WHERE dataset = 'items' ORDER BY number")
        .unwrap();
    stmt.query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|raw| {
            let value: Value = serde_json::from_str(&raw.unwrap()).unwrap();
            value["order"].as_str().unwrap().to_owned()
        })
        .collect()
}

/// Reads `(pool, position, retired_because)` rows from `pool_sessions`.
fn pool_session_rows(env: &TestEnv, run_id: &str) -> Vec<(String, i64, Option<String>)> {
    let conn = crate::run_file(env, run_id);
    let mut stmt = conn
        .prepare_cached(
            "SELECT pool, position, retired_because FROM pool_sessions ORDER BY pool, position",
        )
        .unwrap();
    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Case (a) + (b) + (d): A crawl on `3.login.test` using a `cookie_header`
/// Session source (without explicit `session.page_check`, exercising the
/// built-in login detector on a Session holding a login) is killed and resumed
/// after the portal revokes the Session's login (`set_time_step(1)`).
///
/// The first page after resume (`revalidate: true`) detects the login page and
/// enters the recovery ladder, raising Human pause (`EngineStep::LoginRecovery`).
/// Logging in during the pause re-establishes the login, reloads the target
/// order page, and commits its Record once; the second page after resume runs
/// with `revalidate: false` and no extra recovery pause.
///
/// Covers: story:6-255
#[test]
fn resumed_pool_session_recovers_revoked_login_via_ladder_and_commits_record_once() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let (username, password) = login3_credentials(&proving_ground);
    let step0_cookie = login3_cookie(&proving_ground, &username, &password);

    let mut settings = base_settings(&proving_ground, "browser");
    settings["session"]["source"] = cookie_source(&step0_cookie);
    settings["session"]["recovery"] = json!({ "human_pause": true });

    let seeds = [
        order_seed(&proving_ground, "O-01", "order"),
        order_seed(&proving_ground, "O-02", "order"),
        order_seed(&proving_ground, "O-03", "order"),
    ];
    let labels = json!({ "order": {} });

    let before = start_and_kill_at(&env, "reval-recover", &seeds, &labels, &settings, 2);
    assert_eq!(before.len(), 2);
    assert_eq!(before[0]["session"]["revalidate"], json!(false));

    // Portal revokes the step-0 login while the crawl is down.
    proving_ground.set_time_step(1).unwrap();

    let (finished, pauses, after) = resume_and_finish(
        &env,
        "reval-recover",
        &settings,
        Some((&username, &password)),
    );

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(
        pauses.len(),
        1,
        "expected exactly 1 LoginRecovery Human pause: {pauses:?}"
    );
    assert_eq!(
        pauses[0]["raised_by"],
        json!({ "by": "engine", "step": "login_recovery" })
    );
    assert_eq!(after.len(), 2, "handled after resume: {after:?}");
    assert_eq!(after[0]["session"]["id"], json!("session-1"));
    assert_eq!(after[0]["session"]["revalidate"], json!(true));
    assert!(
        after[0]["url"]
            .as_str()
            .unwrap()
            .ends_with("/account/orders/O-02"),
        "expected recovered order page, got: {}",
        after[0]["url"]
    );
    assert_eq!(after[1]["session"]["id"], json!("session-1"));
    assert_eq!(after[1]["session"]["revalidate"], json!(false));
    assert!(
        after[1]["url"]
            .as_str()
            .unwrap()
            .ends_with("/account/orders/O-03")
    );
    assert_eq!(
        committed_orders(&env, "reval-recover"),
        vec!["O-01", "O-02", "O-03"]
    );
}

/// Case (c): With `session.recovery.human_pause: false` and no earlier recovery
/// step able to restore the revoked login, the first page after resume ends
/// `logged_out` and the pool retires the Session (`retired_because =
/// "logged_out"`), opening a replacement Session for the next request.
///
/// Covers: story:6-255
#[test]
fn resumed_pool_session_with_human_pause_false_ends_logged_out_and_retires_for_replacement() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let (username, password) = login3_credentials(&proving_ground);
    let step0_cookie = login3_cookie(&proving_ground, &username, &password);
    proving_ground.set_time_step(1).unwrap();
    let step1_cookie = login3_cookie(&proving_ground, &username, &password);
    proving_ground.set_time_step(0).unwrap();

    let mut settings = base_settings(&proving_ground, "browser");
    settings["session"]["pool"] = json!({
        "max_size": 2,
        "sources": [cookie_source(&step0_cookie), cookie_source(&step1_cookie)],
    });
    settings["session"]["page_check"] = json!({
        "login_page": { "kind": "glob", "pattern": "**/login" },
    });
    settings["session"]["recovery"] = json!({ "human_pause": false });

    let seeds = [
        order_seed(&proving_ground, "O-01", "order"),
        order_seed(&proving_ground, "O-02", "order"),
        order_seed(&proving_ground, "O-03", "order"),
    ];
    let labels = json!({ "order": {} });

    let _before = start_and_kill_at(&env, "reval-retire", &seeds, &labels, &settings, 2);

    // Revoke step-0 login; step-1 cookie (sources[1]) becomes valid for replacement.
    proving_ground.set_time_step(1).unwrap();

    let (finished, pauses, after) = resume_and_finish(&env, "reval-retire", &settings, None);

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert!(pauses.is_empty(), "expected no Human pause: {pauses:?}");
    // O-02 failed `logged_out` and retired session-1; O-03 succeeded on replacement browser Session.
    assert_eq!(after.len(), 1, "handled after resume: {after:?}");
    assert_ne!(after[0]["session"]["id"], json!("session-1"));
    assert_eq!(after[0]["session"]["revalidate"], json!(false));
    assert!(
        after[0]["url"]
            .as_str()
            .unwrap()
            .ends_with("/account/orders/O-03")
    );
    assert_eq!(committed_orders(&env, "reval-retire"), vec!["O-01", "O-03"]);

    let rows = pool_session_rows(&env, "reval-retire");
    assert!(
        rows.iter().any(|(pool, pos, reason)| pool.is_empty()
            && *pos == 1
            && reason.as_deref() == Some("logged_out")),
        "expected session-1 retired with logged_out: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|(pool, pos, reason)| pool.is_empty() && *pos > 1 && reason.is_none()),
        "expected replacement Session opened: {rows:?}"
    );
}

/// Case (a) + (d) on a non-browser tier (`browser_fetch`): on the first page
/// after resume (`revalidate: true`), a login page escalates from
/// `browser_fetch` to the browser recovery ladder; once recovered, the next
/// page runs with `revalidate: false` without extra revalidation escalation.
///
/// Covers: story:6-255
#[test]
fn resumed_browser_fetch_session_escalates_on_revalidate_and_skips_extra_check_when_false() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let (username, password) = login3_credentials(&proving_ground);
    let step0_cookie = login3_cookie(&proving_ground, &username, &password);

    let mut settings = base_settings(&proving_ground, "browser_fetch");
    settings["session"]["source"] = cookie_source(&step0_cookie);
    settings["session"]["page_check"] = json!({
        "login_page": { "kind": "glob", "pattern": "**/login" },
    });
    settings["session"]["recovery"] = json!({ "human_pause": true });

    let seeds = [
        order_seed(&proving_ground, "O-01", "order"),
        order_seed(&proving_ground, "O-02", "order"),
        order_seed(&proving_ground, "O-03", "order"),
    ];
    let labels = json!({ "order": {} });

    let before = start_and_kill_at(&env, "reval-bfetch", &seeds, &labels, &settings, 2);
    assert_eq!(before[0]["tier"], json!("browser_fetch"));

    // Revoke step-0 login while down.
    proving_ground.set_time_step(1).unwrap();

    let (finished, pauses, after) = resume_and_finish(
        &env,
        "reval-bfetch",
        &settings,
        Some((&username, &password)),
    );

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(
        pauses.len(),
        1,
        "expected 1 LoginRecovery pause after browser_fetch escalation: {pauses:?}"
    );
    assert_eq!(
        pauses[0]["raised_by"],
        json!({ "by": "engine", "step": "login_recovery" })
    );
    assert_eq!(after.len(), 2, "handled after resume: {after:?}");
    // O-02 escalated to browser and recovered; O-03 ran with revalidate: false on browser_fetch.
    assert_eq!(after[0]["tier"], json!("browser"));
    assert_eq!(after[0]["session"]["revalidate"], json!(true));
    assert!(
        after[0]["url"]
            .as_str()
            .unwrap()
            .ends_with("/account/orders/O-02")
    );
    assert_eq!(after[1]["tier"], json!("browser_fetch"));
    assert_eq!(after[1]["session"]["revalidate"], json!(false));
    assert!(
        after[1]["url"]
            .as_str()
            .unwrap()
            .ends_with("/account/orders/O-03")
    );
    assert_eq!(
        committed_orders(&env, "reval-bfetch"),
        vec!["O-01", "O-02", "O-03"]
    );
}

/// Case (d): On a non-browser tier (`browser_fetch`), once a resumed Session's
/// first page has cleared `revalidate`, a subsequent page with
/// `revalidate: false` does not enter the revalidation escalation path when
/// its login is later revoked (it ends `logged_out` without escalating to the
/// browser recovery ladder or raising a Human pause).
///
/// Covers: story:6-255
#[test]
fn non_revalidating_browser_fetch_session_skips_revalidation_escalation() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let (username, password) = login3_credentials(&proving_ground);
    let step0_cookie = login3_cookie(&proving_ground, &username, &password);

    let mut settings = base_settings(&proving_ground, "browser_fetch");
    settings["session"]["source"] = cookie_source(&step0_cookie);
    settings["session"]["page_check"] = json!({
        "login_page": { "kind": "glob", "pattern": "**/login" },
    });
    settings["session"]["recovery"] = json!({ "human_pause": true });

    let seeds = [
        order_seed(&proving_ground, "O-01", "order"),
        order_seed(&proving_ground, "O-02", "order"),
        order_seed(&proving_ground, "O-03", "order"),
    ];
    let labels = json!({ "order": {} });

    let _before = start_and_kill_at(&env, "reval-skip", &seeds, &labels, &settings, 2);

    // Resume while step-0 login is still valid so O-02 succeeds and clears `revalidate`.
    // Inside the handler for O-02 (before answering it), revoke the login so O-03
    // runs with `revalidate: false` against the revoked session.
    let mut engine = cli_engine(&env);
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "resume",
        "method": "run.resume",
        "params": { "run_id": "reval-skip", "settings": settings },
    }));

    let mut handled = Vec::new();
    let mut finish_sent = false;
    let finished = loop {
        let message = engine.next().unwrap();
        if message["id"] == "resume" {
            assert!(
                message.get("error").is_none(),
                "run.resume failed: {message}"
            );
            if !finish_sent {
                finish_sent = true;
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "finish",
                    "method": "run.finish",
                    "params": { "run_id": "reval-skip" },
                }));
            }
            continue;
        }
        if message["id"] == "finish" {
            assert!(
                message.get("error").is_none(),
                "run.finish failed: {message}"
            );
            assert!(engine.finished());
            break message;
        }
        if message["method"] == "crawl_request.handle" {
            let params = &message["params"];
            let url = params["response"]["url"]
                .as_str()
                .or_else(|| params["crawl_request"]["url"].as_str())
                .unwrap_or_default()
                .to_owned();
            let order = url.rsplit('/').next().unwrap_or_default().to_owned();
            handled.push(json!({
                "session": params["session"].clone(),
                "tier": params["tier"].clone(),
                "url": url,
            }));
            // Revoke after the first resumed page (revalidate: true) succeeded,
            // so the next page runs with revalidate: false.
            if handled.len() == 1 {
                proving_ground.set_time_step(1).unwrap();
            }
            engine.send(&json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": {
                    "records": [{ "dataset": "items", "record": { "order": order } }]
                },
            }));
        }
    };

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(handled.len(), 1, "expected only O-02 handled: {handled:?}");
    assert_eq!(handled[0]["session"]["revalidate"], json!(true));
    assert_eq!(handled[0]["tier"], json!("browser_fetch"));
    // O-03 ran with revalidate: false on browser_fetch -> failed logged_out directly
    // (no browser escalation, no Human pause) and retired session-1.
    let rows = pool_session_rows(&env, "reval-skip");
    assert!(
        rows.iter().any(|(pool, pos, reason)| pool.is_empty()
            && *pos == 1
            && reason.as_deref() == Some("logged_out")),
        "expected session-1 retired with logged_out on non-revalidating page: {rows:?}"
    );
}

/// Case (e): A Label's own pool (created by its own `session.source`) takes
/// the exact same revalidation and recovery path on resume, leaving the Run's
/// pool unaffected.
///
/// Covers: story:6-255
#[test]
fn resumed_label_own_pool_session_takes_same_revalidation_and_recovery_path() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let (username, password) = login3_credentials(&proving_ground);
    let step0_cookie = login3_cookie(&proving_ground, &username, &password);

    let mut settings = base_settings(&proving_ground, "browser");
    settings["session"]["recovery"] = json!({ "human_pause": true });

    let seeds = [
        order_seed(&proving_ground, "O-01", "account"),
        json!({
            "url": proving_ground.url(PUBLIC_HOST, "/corpus/article"),
            "label": "public",
        }),
        order_seed(&proving_ground, "O-02", "account"),
    ];
    let labels = json!({
        "account": {
            "settings": {
                "session": {
                    "source": cookie_source(&step0_cookie),
                }
            }
        },
        "public": {},
    });

    // Kill when the 3rd request (account O-02) arrives.
    let before = start_and_kill_at(&env, "reval-label", &seeds, &labels, &settings, 3);
    assert_eq!(before[0]["session"]["id"], json!("account.session-1"));

    // Revoke step-0 login while down.
    proving_ground.set_time_step(1).unwrap();

    let (finished, pauses, after) =
        resume_and_finish(&env, "reval-label", &settings, Some((&username, &password)));

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(
        pauses.len(),
        1,
        "expected 1 LoginRecovery pause for Label pool: {pauses:?}"
    );
    assert_eq!(
        pauses[0]["raised_by"],
        json!({ "by": "engine", "step": "login_recovery" })
    );
    assert_eq!(after.len(), 1, "handled after resume: {after:?}");
    assert_eq!(after[0]["label"], json!("account"));
    assert_eq!(after[0]["session"]["id"], json!("account.session-1"));
    assert_eq!(after[0]["session"]["revalidate"], json!(true));
    assert!(
        after[0]["url"]
            .as_str()
            .unwrap()
            .ends_with("/account/orders/O-02")
    );
    assert_eq!(
        committed_orders(&env, "reval-label"),
        vec!["O-01", "article", "O-02"]
    );
}

/// Case (f): When a `state_file` source is refreshed on disk while the crawl is
/// down, the recovery ladder's automated Step 2 (`reimport`) re-establishes the
/// revoked login ahead of `human_pause`, committing every Record once with zero
/// Human pauses.
///
/// Covers: story:6-255
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test writes temporary state_file storageState JSON from outside any async worker"
)]
fn resumed_session_recovers_automatically_via_state_file_reimport_without_human_pause() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let (username, password) = login3_credentials(&proving_ground);
    let step0_cookie = login3_cookie(&proving_ground, &username, &password);

    let write_state_file = |path: &std::path::Path, cookie_pair: &str| {
        let (name, value) = cookie_pair
            .split_once('=')
            .expect("session cookie pair contains '='");
        std::fs::write(
            path,
            serde_json::to_vec(&json!({
                "cookies": [{
                    "name": name,
                    "value": value,
                    "domain": LOGIN_HOST,
                    "path": "/",
                }],
                "origins": [],
            }))
            .unwrap(),
        )
        .unwrap();
    };

    let state_dir = tempfile::tempdir().unwrap();
    let state_path = state_dir.path().join("state.json");
    write_state_file(&state_path, &step0_cookie);

    let mut settings = base_settings(&proving_ground, "browser");
    settings["session"]["source"] = json!({
        "kind": "state_file",
        "path": state_path,
        "domains": ["login.test"],
    });
    settings["session"]["recovery"] = json!({ "human_pause": true });

    let seeds = [
        order_seed(&proving_ground, "O-01", "account"),
        order_seed(&proving_ground, "O-02", "account"),
        order_seed(&proving_ground, "O-03", "account"),
    ];
    let labels = json!({ "account": {} });

    let before = start_and_kill_at(&env, "reval-reimport", &seeds, &labels, &settings, 2);
    assert_eq!(before.len(), 2, "before kill: {before:?}");

    // Revoke step-0 login and refresh the state_file on disk with a step-1 cookie.
    proving_ground.set_time_step(1).unwrap();
    let step1_cookie = login3_cookie(&proving_ground, &username, &password);
    write_state_file(&state_path, &step1_cookie);

    let (finished, pauses, after) = resume_and_finish(&env, "reval-reimport", &settings, None);

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert!(
        pauses.is_empty(),
        "Step 2 (reimport) must recover before human_pause: {pauses:?}"
    );
    assert_eq!(after.len(), 2, "handled after resume: {after:?}");
    assert_eq!(after[0]["session"]["id"], json!("session-1"));
    assert_eq!(after[0]["session"]["revalidate"], json!(true));
    assert_eq!(after[1]["session"]["id"], json!("session-1"));
    assert_eq!(after[1]["session"]["revalidate"], json!(false));
    assert_eq!(
        committed_orders(&env, "reval-reimport"),
        vec!["O-01", "O-02", "O-03"]
    );
}
