//! End-to-end integration tests for per-domain learned Challenge steps and
//! site-condition boundaries on Collie's browser page path (ADRs 0004, 0035,
//! 0045, 0048 and 0052; spec #599, ticket #1071):
//! - the step that cleared a Challenge is learned per ADR 0004 domain key in
//!   run state, so later Challenges on the domain (including sibling
//!   subdomains) start at that step;
//! - resuming from a Checkpoint preserves the learned step, while a second Run
//!   does not share it;
//! - a Challenge (403 interstitial or 200 CAPTCHA) on a Wall allowance refetch
//!   never runs the Challenge ladder and ends as the refetch's refusal;
//! - a Challenge met later by a Session that cleared the site's data ends
//!   refetching on the domain across the Run and still goes down the ladder;
//! - `payment_required` and `consent_required` never enter the Challenge
//!   ladder, even on a domain that already learned a Challenge step.
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "integration tests bind a local loopback HTTP server, read Run trace files, and poll on the test thread (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_protocol::page::PageId;
use goodfetch_test_client::{DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{DaemonEndpoint, ProvingGround, TestEnv, browser_cache};
use serde_json::{Value, json};

use super::challenge_ladder::{
    SEED, ladder_trace_entries, solve_proving_ground_turnstile, start_daemon,
    start_daemon_with_extra_config, wait_for_human_pause_item,
};
use crate::page::opened;

const PAYWALL_SHORT_HTML: &str = "<!DOCTYPE html>\
<html lang=\"en\"><head><meta charset=\"utf-8\"><title>Short paywall</title></head>\
<body><div class=\"paywall-overlay\" style=\"position:fixed;inset:0;width:100vw;height:100vh\">Subscribe now.</div>\
<main><article><h1>Short preview</h1><p>Only a short teaser is served here.</p></article></main></body></html>";

const CLOUDFLARE_403_HTML: &str = "<!DOCTYPE html>\
<html lang=\"en\"><head><meta charset=\"utf-8\"><title>Just a moment...</title></head>\
<body><h1>Checking your browser</h1></body></html>";

const AUTO_RELOAD_CLOUDFLARE_403_HTML: &str = "<!DOCTYPE html>\
<html lang=\"en\"><head><meta charset=\"utf-8\"><title>Just a moment...</title></head>\
<body><h1>Checking your browser</h1><script>setTimeout(() => location.reload(), 150);</script></body></html>";

const ANUBIS_200_HTML: &str = "<!DOCTYPE html>\
<html lang=\"en\"><head><meta charset=\"utf-8\"><title>Making sure you're not a bot!</title>\
<script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script></head>\
<body><h1>Making sure you're not a bot!</h1><p>Solving proof-of-work challenge...</p></body></html>";

const CAPTCHA_200_HTML: &str = "<!DOCTYPE html>\
<html lang=\"en\"><head><meta charset=\"utf-8\"><title>Verify</title></head>\
<body><h1>Verify you are human</h1><div class=\"cf-turnstile\" data-sitekey=\"test\"></div></body></html>";

const CONSENT_WALL_HTML: &str = "<!DOCTYPE html>\
<html lang=\"en\"><head><meta charset=\"utf-8\"><title>Consent wall</title></head>\
<body><div id=\"consent-wall\" style=\"position:fixed;inset:0;background:#fff;z-index:1000;padding:48px\" role=\"dialog\" aria-modal=\"true\">\
<p>We use cookies and similar technologies to personalise content and ads. To read this site, accept our use of cookies.</p>\
<button data-answer=\"accept\" data-closes=\"#consent-wall\">Accept all</button></div>\
<main><article><h1>Behind wall</h1></article></main></body></html>";

fn full_article_html() -> String {
    let words = "article ".repeat(200);
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Full article</title></head>\
        <body><main><article><h1>Full article</h1><p>{words}</p></article></main></body></html>"
    )
}

/// Reads all Provenance entries written to `run_id`'s Run trace.
fn provenance_entries(env: &TestEnv, run_id: &str) -> Vec<Value> {
    let path = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PROVENANCE);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

/// Spawns a background `page.goto` call against `endpoint` so the test thread
/// can answer a Challenge Human pause on `person` concurrently.
fn spawn_goto(
    endpoint: &DaemonEndpoint,
    token: &str,
    page_id: &PageId,
    url: &str,
) -> std::thread::JoinHandle<Value> {
    let endpoint = endpoint.clone();
    let token = token.to_owned();
    let page_id = page_id.clone();
    let url = url.to_owned();
    std::thread::spawn(move || {
        let mut caller = DaemonClient::opened(
            &endpoint,
            &Hello::needing(Product::Collie)
                .surface(Surface::Rust)
                .token(&token),
        );
        caller.call(1, "page.goto", &json!({ "page_id": page_id, "url": url }))
    })
}

/// Polls `needs_you.list` until a `wall_refetch_stopped` item for `domain` appears.
fn wait_for_refetch_stopped_item(
    person: &mut DaemonClient,
    next_id: &mut i64,
    domain: &str,
) -> Value {
    let start = Instant::now();
    let mut last = Value::Null;
    while start.elapsed() < Duration::from_secs(30) {
        *next_id += 1;
        let listed = person.call(
            *next_id,
            "needs_you.list",
            &json!({ "kinds": ["wall_refetch_stopped"] }),
        );
        last = listed.clone();
        if let Some(items) = listed["result"]["items"].as_array()
            && let Some(found) = items
                .iter()
                .find(|item| item["details"]["domain"] == json!(domain))
        {
            return found.clone();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for wall_refetch_stopped for {domain}; last list: {last}");
}

struct ScriptedResponse {
    status: &'static str,
    extra_headers: String,
    body: String,
}

type StreamingReply = (ScriptedResponse, Option<(Duration, String)>);
type StreamingResponder = dyn Fn(&str, &str, usize, u16) -> StreamingReply + Send + Sync;

/// Minimal loopback HTTP server for Wall allowance + Challenge condition tests,
/// counting every request per `(host, path)`.
struct LoopbackSite {
    port: u16,
    counts: Arc<Mutex<BTreeMap<(String, String), usize>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl LoopbackSite {
    fn start(
        respond: impl Fn(&str, &str, usize, u16) -> ScriptedResponse + Send + Sync + 'static,
    ) -> Self {
        Self::start_streaming(move |host, path, n, port| (respond(host, path, n, port), None))
    }

    fn start_streaming(
        respond: impl Fn(&str, &str, usize, u16) -> StreamingReply + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback test server");
        let port = listener.local_addr().expect("local addr").port();
        listener.set_nonblocking(true).expect("set nonblocking");
        let counts: Arc<Mutex<BTreeMap<(String, String), usize>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let counts_bg = Arc::clone(&counts);
        let stop_bg = Arc::clone(&stop);
        let respond = Arc::new(respond);
        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let counts_req = Arc::clone(&counts_bg);
                        let respond_req = Arc::clone(&respond);
                        std::thread::spawn(move || {
                            serve_one(stream, &counts_req, port, &*respond_req);
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            counts,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, host: &str, path: &str) -> String {
        format!("http://{host}:{}{path}", self.port)
    }

    fn count(&self, host: &str, path: &str) -> usize {
        self.counts
            .lock()
            .unwrap()
            .get(&(host.to_owned(), path.to_owned()))
            .copied()
            .unwrap_or(0)
    }
}

impl Drop for LoopbackSite {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve_one(
    mut stream: TcpStream,
    counts: &Mutex<BTreeMap<(String, String), usize>>,
    port: u16,
    respond: &StreamingResponder,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut head = Vec::new();
    let mut buf = [0u8; 4096];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.lines();
    let request_line = lines.next().unwrap_or("");
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_owned();
    let mut host = String::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("host")
        {
            host = value
                .trim()
                .split(':')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            break;
        }
    }
    let n = {
        let mut guard = counts.lock().unwrap();
        let entry = guard.entry((host.clone(), path.clone())).or_insert(0);
        *entry += 1;
        *entry
    };
    let (reply, delayed_chunk) = respond(&host, &path, n, port);
    if let Some((delay, second)) = delayed_chunk {
        let head = format!(
            "HTTP/1.1 {}\r\nContent-Type: text/html; charset=utf-8\r\n{}Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n",
            reply.status,
            reply.extra_headers,
            reply.body.len(),
            reply.body
        );
        if stream.write_all(head.as_bytes()).is_err() || stream.flush().is_err() {
            return;
        }
        std::thread::sleep(delay);
        let tail = format!("{:x}\r\n{}\r\n0\r\n\r\n", second.len(), second);
        let _ = stream.write_all(tail.as_bytes());
        let _ = stream.flush();
    } else {
        let raw = format!(
            "HTTP/1.1 {}\r\nContent-Type: text/html; charset=utf-8\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
            reply.status,
            reply.extra_headers,
            reply.body.len(),
            reply.body
        );
        let _ = stream.write_all(raw.as_bytes());
        let _ = stream.flush();
    }
}

/// After `HumanPause` clears a Challenge on `3.protection.test/turnstile`, the
/// clearing step is learned under ADR 0004's registrable domain key
/// (`protection.test`) in run state:
/// - the next Challenge on a sibling subdomain (`2.protection.test/turnstile`)
///   in the same Run starts directly at `human_pause` (skipping a 60 s
///   `timed_wait`);
/// - stopping the Run after `run.checkpoint`, deleting its local run folder,
///   and resuming via `run.resume` from that Checkpoint keeps the learned step;
/// - a second fresh Run on the same Daemon does not inherit it and runs
///   `timed_wait` first.
///
/// Covers: `story:8-76`, `operation:run.checkpoint`, `operation:run.resume`, `error:challenge_unsolved`
#[test]
fn learned_challenge_step_starts_there_across_subdomains_survives_checkpoint_and_never_crosses_runs()
 {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);

    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Cli)
            .token(&token),
    );
    let mut person_id = 0_i64;

    let mut setup = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Rust)
            .token(&token),
    );
    let run1_settings = json!({
        "egress": { "offline": true },
        "timeout": { "challenge_wait": 60_000, "challenge": 120_000, "human_pause": 60_000 },
        "session": { "recovery": { "human_pause": true } },
    });
    let started1 = setup.call(
        1,
        "run.start",
        &json!({ "run_id": "learn-run-1", "settings": run1_settings }),
    );
    assert!(started1["error"].is_null(), "run.start failed: {started1}");

    // 1. Session 1 uses a short per-Session `challenge_wait` (120 ms) so
    //    `timed_wait` times out quickly and `human_pause` clears Turnstile on
    //    `3.protection.test/turnstile`, learning `human_pause` for
    //    `protection.test`.
    let session1 = setup.call(
        2,
        "run.new_session",
        &json!({
            "run_id": "learn-run-1",
            "settings": { "timeout": { "challenge_wait": 120 } },
        }),
    )["result"]["session_id"]
        .as_str()
        .expect("session1 id")
        .to_owned();
    let page1 = opened(&setup.call(3, "session.new_page", &json!({ "session_id": session1 })));

    let turnstile_host3 = proving_ground.url("3.protection.test", "/turnstile");
    let nav1 = spawn_goto(&endpoint, &token, &page1.page_id, &turnstile_host3);

    let _ = wait_for_human_pause_item(&mut person, &mut person_id, "learn-initial", |item| {
        item["details"]["page"] == json!(page1.page_id)
            && item["details"]["step"] == json!("challenge")
    });
    let cookie = solve_proving_ground_turnstile(&proving_ground);
    let added = setup.call(
        4,
        "session.add_cookies",
        &json!({
            "session_id": session1,
            "cookies": [{
                "name": "turnstile",
                "value": cookie,
                "url": proving_ground.url("3.protection.test", "/"),
            }]
        }),
    );
    assert!(added["error"].is_null(), "add_cookies failed: {added}");
    person_id += 1;
    let ans1 = person.call(
        person_id,
        "page.pause_answer",
        &json!({ "page_id": page1.page_id, "answer": "done" }),
    );
    assert_eq!(ans1["result"]["accepted"], json!(true), "{ans1}");
    let reply1 = nav1.join().expect("nav1 joins");
    assert_eq!(
        reply1["result"]["response"]["status"],
        json!(200),
        "first Challenge must clear via HumanPause: {reply1}"
    );

    // 2. Session 2 in Run 1 inherits the 60 s `challenge_wait` and visits a
    //    sibling subdomain (`2.protection.test/turnstile`, same ADR 0004
    //    registrable domain `protection.test`). Because `human_pause` is
    //    learned, it enters `human_pause` at once with ZERO `timed_wait` step.
    let session2 = setup.call(5, "run.new_session", &json!({ "run_id": "learn-run-1" }))["result"]
        ["session_id"]
        .as_str()
        .expect("session2 id")
        .to_owned();
    let page2 = opened(&setup.call(6, "session.new_page", &json!({ "session_id": session2 })));
    let turnstile_host2 = proving_ground.url("2.protection.test", "/turnstile");
    let nav2 = spawn_goto(&endpoint, &token, &page2.page_id, &turnstile_host2);
    let _ = wait_for_human_pause_item(&mut person, &mut person_id, "learned-same-run", |item| {
        item["details"]["page"] == json!(page2.page_id)
            && item["details"]["step"] == json!("challenge")
    });
    person_id += 1;
    let ans2 = person.call(
        person_id,
        "page.pause_answer",
        &json!({ "page_id": page2.page_id, "answer": "decline" }),
    );
    assert_eq!(ans2["result"]["accepted"], json!(true), "{ans2}");
    let reply2 = nav2.join().expect("nav2 joins");
    assert_eq!(
        reply2["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{reply2}"
    );
    let steps2 = reply2["error"]["data"]["steps"]
        .as_array()
        .expect("steps2 present");
    assert_eq!(
        steps2.len(),
        1,
        "second Challenge on learned domain must start directly at human_pause with no timed_wait: {steps2:?}"
    );
    assert_eq!(steps2[0]["step"], json!("human_pause"), "{steps2:?}");

    // 3. Take a Checkpoint, stop Run 1, delete its local run folder, and resume
    //    strictly from the Checkpoint: the resumed Run keeps the learned step.
    let checkpoint_location = env
        .folder()
        .join("learn-run-1.checkpoint.sqlite")
        .display()
        .to_string();
    let cp = setup.call(
        7,
        "run.checkpoint",
        &json!({ "run_id": "learn-run-1", "location": checkpoint_location }),
    );
    assert!(cp["error"].is_null(), "run.checkpoint failed: {cp}");
    let stopped = setup.call(8, "run.stop", &json!({ "run_id": "learn-run-1" }));
    assert!(stopped["error"].is_null(), "run.stop failed: {stopped}");

    let run_folder = HomeLayout::of(env.home()).run_folder("learn-run-1");
    if run_folder.exists() {
        std::fs::remove_dir_all(&run_folder).expect("remove local run folder");
    }

    let resumed = setup.call(
        9,
        "run.resume",
        &json!({
            "run_id": "learn-run-1",
            "checkpoint": checkpoint_location,
            "settings": run1_settings,
        }),
    );
    assert!(resumed["error"].is_null(), "run.resume failed: {resumed}");
    assert_eq!(
        resumed["result"]["started_as"],
        json!("resumed"),
        "{resumed}"
    );

    let session3 = setup.call(10, "run.new_session", &json!({ "run_id": "learn-run-1" }))["result"]
        ["session_id"]
        .as_str()
        .expect("session3 id")
        .to_owned();
    let page3 = opened(&setup.call(11, "session.new_page", &json!({ "session_id": session3 })));
    let nav3 = spawn_goto(&endpoint, &token, &page3.page_id, &turnstile_host2);
    let _ = wait_for_human_pause_item(&mut person, &mut person_id, "learned-resumed", |item| {
        item["details"]["page"] == json!(page3.page_id)
            && item["details"]["step"] == json!("challenge")
    });
    person_id += 1;
    let ans3 = person.call(
        person_id,
        "page.pause_answer",
        &json!({ "page_id": page3.page_id, "answer": "decline" }),
    );
    assert_eq!(ans3["result"]["accepted"], json!(true), "{ans3}");
    let reply3 = nav3.join().expect("nav3 joins");
    assert_eq!(
        reply3["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{reply3}"
    );
    let steps3 = reply3["error"]["data"]["steps"]
        .as_array()
        .expect("steps3 present");
    assert_eq!(
        steps3.len(),
        1,
        "resumed Run from Checkpoint must keep learned human_pause step: {steps3:?}"
    );
    assert_eq!(steps3[0]["step"], json!("human_pause"), "{steps3:?}");

    let _ = setup.call(12, "run.finish", &json!({ "run_id": "learn-run-1" }));

    // 4. A second Run on the same Daemon does NOT inherit Run 1's learned step:
    //    it starts from `timed_wait` first before reaching `human_pause`.
    let started2 = setup.call(
        13,
        "run.start",
        &json!({
            "run_id": "learn-run-2",
            "settings": {
                "egress": { "offline": true },
                "timeout": { "challenge_wait": 120, "challenge": 30_000, "human_pause": 60_000 },
                "session": { "recovery": { "human_pause": true } },
            },
        }),
    );
    assert!(started2["error"].is_null(), "run2 start failed: {started2}");
    let page_r2 = opened(&setup.call(14, "run.new_page", &json!({ "run_id": "learn-run-2" })));
    let nav_r2 = spawn_goto(&endpoint, &token, &page_r2.page_id, &turnstile_host2);
    let _ = wait_for_human_pause_item(&mut person, &mut person_id, "run2-no-share", |item| {
        item["details"]["page"] == json!(page_r2.page_id)
            && item["details"]["step"] == json!("challenge")
    });
    person_id += 1;
    let ans_r2 = person.call(
        person_id,
        "page.pause_answer",
        &json!({ "page_id": page_r2.page_id, "answer": "decline" }),
    );
    assert_eq!(ans_r2["result"]["accepted"], json!(true), "{ans_r2}");
    let reply_r2 = nav_r2.join().expect("nav_r2 joins");
    assert_eq!(
        reply_r2["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{reply_r2}"
    );
    let steps_r2 = reply_r2["error"]["data"]["steps"]
        .as_array()
        .expect("steps_r2 present");
    assert_eq!(
        steps_r2.len(),
        2,
        "second Run must NOT inherit learned step and must run timed_wait then human_pause: {steps_r2:?}"
    );
    assert_eq!(steps_r2[0]["step"], json!("timed_wait"), "{steps_r2:?}");
    assert_eq!(steps_r2[0]["outcome"], json!("timed_out"), "{steps_r2:?}");
    assert_eq!(steps_r2[1]["step"], json!("human_pause"), "{steps_r2:?}");

    let _ = setup.call(15, "run.finish", &json!({ "run_id": "learn-run-2" }));
}

/// A Challenge (static 403 Cloudflare Challenge, auto-reloading 403
/// `cf-mitigated: challenge`, and 200 CAPTCHA) returned on a Wall allowance
/// refetch never enters the Challenge ladder, ends as the refetch's refusal
/// (`refetch_stopped` with the Block cause + `wall_refetch_stopped` in
/// "Needs you"), stops loading and restores the first-served page (destroying
/// scheduled Challenge auto-reloads), does not trigger the ladder on the
/// page's next call, and stops later refetches on the domain for the rest of
/// the Run (ADR 0052; #1071).
///
/// Covers: `story:8-79`, `setting:wall.domains`, `setting:wall.refetch_domains`, `operation:needs_you.list`
#[test]
fn wall_allowance_refetch_challenge_never_runs_ladder_and_stops_refetching() {
    const CHAL_HOST: &str = "refetch-chal.test";
    const AUTO_CHAL_HOST: &str = "refetch-auto-chal.test";
    const CAP_HOST: &str = "refetch-cap.test";

    let site = LoopbackSite::start(|host, path, n, _port| match (host, path, n) {
        (CHAL_HOST | AUTO_CHAL_HOST | CAP_HOST, "/article-1", 1) | (CHAL_HOST, "/article-2", _) => {
            ScriptedResponse {
                status: "200 OK",
                extra_headers: String::new(),
                body: PAYWALL_SHORT_HTML.to_owned(),
            }
        }
        (CHAL_HOST, "/article-1", _) => ScriptedResponse {
            status: "403 Forbidden",
            extra_headers: "cf-mitigated: challenge\r\n".to_owned(),
            body: CLOUDFLARE_403_HTML.to_owned(),
        },
        (AUTO_CHAL_HOST, "/article-1", _) => ScriptedResponse {
            status: "403 Forbidden",
            extra_headers: "cf-mitigated: challenge\r\n".to_owned(),
            body: AUTO_RELOAD_CLOUDFLARE_403_HTML.to_owned(),
        },
        (CAP_HOST, "/article-1", _) => ScriptedResponse {
            status: "200 OK",
            extra_headers: String::new(),
            body: CAPTCHA_200_HTML.to_owned(),
        },
        _ => ScriptedResponse {
            status: "404 Not Found",
            extra_headers: String::new(),
            body: String::new(),
        },
    });

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let extra = format!(
        "wall.domains = [\"{CHAL_HOST}\", \"{AUTO_CHAL_HOST}\", \"{CAP_HOST}\"]\n\
         wall.refetch_domains = [\"{CHAL_HOST}\", \"{AUTO_CHAL_HOST}\", \"{CAP_HOST}\"]"
    );
    let (_stops, endpoint, token) =
        start_daemon_with_extra_config(&env, &cache, &proving_ground, &extra);

    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Cli)
            .token(&token),
    );
    let mut person_id = 0_i64;

    let mut client = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Rust)
            .token(&token),
    );
    let started = client.call(
        1,
        "run.start",
        &json!({
            "run_id": "wall-refetch-chal",
            "settings": {
                "egress": {
                    "offline": true,
                    "private_ranges": [CHAL_HOST, AUTO_CHAL_HOST, CAP_HOST],
                },
                "network": {
                    "resolve": {
                        CHAL_HOST: ["127.0.0.1"],
                        AUTO_CHAL_HOST: ["127.0.0.1"],
                        CAP_HOST: ["127.0.0.1"],
                    },
                },
                "timeout": { "challenge_wait": 10_000, "human_pause": 60_000 },
                "session": { "recovery": { "human_pause": true } },
            },
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");
    let page = opened(&client.call(2, "run.new_page", &json!({ "run_id": "wall-refetch-chal" })));

    // 1. Static 403 Challenge on Wall refetch: returns first-served 200,
    //    restores the first-served document ("Short paywall"), and never runs
    //    the Challenge ladder or opens a Human pause.
    let goto1 = client.call(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url(CHAL_HOST, "/article-1") }),
    );
    assert_eq!(
        goto1["result"]["response"]["status"],
        json!(200),
        "Wall refetch Challenge must end as refetch refusal and keep first-served page: {goto1}"
    );
    assert_eq!(
        site.count(CHAL_HOST, "/article-1"),
        2,
        "expected initial paywall fetch plus one uncached refetch"
    );

    // Next call on the same page must see the restored first-served document
    // and NOT trigger `judge_unjudged` -> Challenge ladder.
    let eval1 = client.call(
        4,
        "page.evaluate",
        &json!({ "page_id": page.page_id, "function": "() => document.title" }),
    );
    assert!(
        eval1["error"].is_null(),
        "next call after refused Wall refetch must not run Challenge ladder: {eval1}"
    );
    assert_eq!(
        eval1["result"]["value"],
        json!("Short paywall"),
        "refused 403 Challenge refetch must restore first-served document instead of leaving Challenge live: {eval1}"
    );

    let stopped_item = wait_for_refetch_stopped_item(&mut person, &mut person_id, CHAL_HOST);
    assert_eq!(
        stopped_item["kind"],
        json!("wall_refetch_stopped"),
        "{stopped_item}"
    );

    // Second paywall page on `CHAL_HOST` must not refetch now that the domain is stopped.
    let goto2 = client.call(
        5,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url(CHAL_HOST, "/article-2") }),
    );
    assert_eq!(goto2["result"]["response"]["status"], json!(200), "{goto2}");
    assert_eq!(
        site.count(CHAL_HOST, "/article-2"),
        1,
        "stopped domain must not refetch on a later paywall page"
    );

    // 2. Auto-reloading 403 `cf-mitigated: challenge` refetch (`setTimeout(() => location.reload(), 150)`):
    //    must stop loading, restore "Short paywall", destroy the reload timer
    //    (zero extra hits after 400 ms), and never enter the Challenge ladder
    //    on the next `page.evaluate`.
    let goto_auto = client.call(
        6,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url(AUTO_CHAL_HOST, "/article-1") }),
    );
    assert_eq!(
        goto_auto["result"]["response"]["status"],
        json!(200),
        "auto-reloading Challenge on Wall refetch must keep first-served page: {goto_auto}"
    );
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        site.count(AUTO_CHAL_HOST, "/article-1"),
        2,
        "scheduled Challenge auto-reload must be destroyed and never fire a 3rd request"
    );
    let eval_auto = client.call(
        7,
        "page.evaluate",
        &json!({ "page_id": page.page_id, "function": "() => document.title" }),
    );
    assert!(
        eval_auto["error"].is_null(),
        "next call after auto-reloading Challenge Wall refetch must not run Challenge ladder: {eval_auto}"
    );
    assert_eq!(
        eval_auto["result"]["value"],
        json!("Short paywall"),
        "refused auto-reloading Challenge refetch must restore first-served document: {eval_auto}"
    );
    let auto_stopped = wait_for_refetch_stopped_item(&mut person, &mut person_id, AUTO_CHAL_HOST);
    assert_eq!(
        auto_stopped["kind"],
        json!("wall_refetch_stopped"),
        "{auto_stopped}"
    );

    // 3. 200 CAPTCHA on Wall refetch on `CAP_HOST`: also refuses and restores
    //    first-served document without entering the ladder.
    let goto_cap = client.call(
        8,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url(CAP_HOST, "/article-1") }),
    );
    assert_eq!(
        goto_cap["result"]["response"]["status"],
        json!(200),
        "200 CAPTCHA on Wall refetch must end as refetch refusal: {goto_cap}"
    );
    assert_eq!(site.count(CAP_HOST, "/article-1"), 2);
    let eval_cap = client.call(
        9,
        "page.evaluate",
        &json!({ "page_id": page.page_id, "function": "() => document.title" }),
    );
    assert!(
        eval_cap["error"].is_null(),
        "next call after 200 CAPTCHA Wall refetch must not run Challenge ladder: {eval_cap}"
    );
    assert_eq!(
        eval_cap["result"]["value"],
        json!("Short paywall"),
        "refused 200 CAPTCHA refetch must restore first-served document: {eval_cap}"
    );

    let _ = client.call(10, "run.finish", &json!({ "run_id": "wall-refetch-chal" }));
    drop(client);
    drop(person);

    let ladder_entries = ladder_trace_entries(&env, "wall-refetch-chal");
    assert!(
        ladder_entries.is_empty(),
        "Wall allowance refetch Challenges must never enter the Challenge ladder: {ladder_entries:?}"
    );
    let prov = provenance_entries(&env, "wall-refetch-chal");
    assert!(
        prov.iter().any(|entry| {
            entry["action"] == json!("refetch_stopped")
                && entry["domain"] == json!(CHAL_HOST)
                && entry["cause"] == json!("challenge")
        }),
        "expected refetch_stopped with cause=challenge for {CHAL_HOST}: {prov:?}"
    );
    assert!(
        prov.iter().any(|entry| {
            entry["action"] == json!("refetch_stopped")
                && entry["domain"] == json!(AUTO_CHAL_HOST)
                && entry["cause"] == json!("challenge")
        }),
        "expected refetch_stopped with cause=challenge for {AUTO_CHAL_HOST}: {prov:?}"
    );
    assert!(
        prov.iter().any(|entry| {
            entry["action"] == json!("refetch_stopped")
                && entry["domain"] == json!(CAP_HOST)
                && entry["cause"] == json!("captcha")
        }),
        "expected refetch_stopped with cause=captcha for {CAP_HOST}: {prov:?}"
    );
    assert!(
        prov.iter().any(|entry| {
            entry["action"] == json!("refetch_skipped")
                && entry["domain"] == json!(CHAL_HOST)
                && entry["reason"] == json!("stopped_for_domain")
        }),
        "expected refetch_skipped(stopped_for_domain) for {CHAL_HOST}: {prov:?}"
    );
}

/// A withholding Consent wall (`consent_required`) returned by a Wall allowance
/// refetch stops refetching for the domain (`refetch_stopped` with
/// `cause = "consent_required"`, `wall_refetch_stopped` in "Needs you"),
/// restores the first-served document without raising `blocked(consent_required)`,
/// never enters the Challenge ladder, and prevents subsequent pages on the
/// domain from refetching (ADR 0052; #1071).
///
/// Covers: `story:8-79`, `setting:wall.domains`, `setting:wall.refetch_domains`, `operation:needs_you.list`
#[test]
fn wall_allowance_refetch_withholding_consent_wall_stops_refetching_and_restores() {
    const CONSENT_REFETCH_HOST: &str = "refetch-consent.test";

    let site = LoopbackSite::start(|host, path, n, _port| match (host, path, n) {
        (CONSENT_REFETCH_HOST, "/article-1", 1) | (CONSENT_REFETCH_HOST, "/article-2", _) => {
            ScriptedResponse {
                status: "200 OK",
                extra_headers: String::new(),
                body: PAYWALL_SHORT_HTML.to_owned(),
            }
        }
        (CONSENT_REFETCH_HOST, "/article-1", _) => ScriptedResponse {
            status: "200 OK",
            extra_headers: String::new(),
            body: CONSENT_WALL_HTML.to_owned(),
        },
        _ => ScriptedResponse {
            status: "404 Not Found",
            extra_headers: String::new(),
            body: String::new(),
        },
    });

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let extra = format!(
        "wall.domains = [\"{CONSENT_REFETCH_HOST}\"]\n\
         wall.refetch_domains = [\"{CONSENT_REFETCH_HOST}\"]"
    );
    let (_stops, endpoint, token) =
        start_daemon_with_extra_config(&env, &cache, &proving_ground, &extra);

    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Cli)
            .token(&token),
    );
    let mut person_id = 0_i64;

    let mut client = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Rust)
            .token(&token),
    );
    let started = client.call(
        1,
        "run.start",
        &json!({
            "run_id": "wall-refetch-consent",
            "settings": {
                "egress": {
                    "offline": true,
                    "private_ranges": [CONSENT_REFETCH_HOST],
                },
                "network": {
                    "resolve": {
                        CONSENT_REFETCH_HOST: ["127.0.0.1"],
                    },
                },
                "timeout": { "challenge_wait": 10_000, "human_pause": 60_000 },
                "session": { "recovery": { "human_pause": true } },
            },
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");
    let page = opened(&client.call(
        2,
        "run.new_page",
        &json!({ "run_id": "wall-refetch-consent" }),
    ));

    let goto1 = client.call(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url(CONSENT_REFETCH_HOST, "/article-1") }),
    );
    assert_eq!(
        goto1["result"]["response"]["status"],
        json!(200),
        "withholding Consent wall on Wall refetch must stop refetching and keep first-served page: {goto1}"
    );
    assert_eq!(
        site.count(CONSENT_REFETCH_HOST, "/article-1"),
        2,
        "expected initial paywall fetch plus one uncached refetch"
    );

    let eval1 = client.call(
        4,
        "page.evaluate",
        &json!({ "page_id": page.page_id, "function": "() => document.title" }),
    );
    assert!(
        eval1["error"].is_null(),
        "next call after withholding Consent wall refetch must not fail: {eval1}"
    );
    assert_eq!(
        eval1["result"]["value"],
        json!("Short paywall"),
        "refused Consent wall refetch must restore first-served document: {eval1}"
    );

    let stopped_item =
        wait_for_refetch_stopped_item(&mut person, &mut person_id, CONSENT_REFETCH_HOST);
    assert_eq!(
        stopped_item["kind"],
        json!("wall_refetch_stopped"),
        "{stopped_item}"
    );

    let goto2 = client.call(
        5,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url(CONSENT_REFETCH_HOST, "/article-2") }),
    );
    assert_eq!(goto2["result"]["response"]["status"], json!(200), "{goto2}");
    assert_eq!(
        site.count(CONSENT_REFETCH_HOST, "/article-2"),
        1,
        "subsequent page on domain stopped by Consent wall must not refetch"
    );

    let _ = client.call(
        6,
        "run.finish",
        &json!({ "run_id": "wall-refetch-consent" }),
    );
    drop(client);
    drop(person);

    let ladder_entries = ladder_trace_entries(&env, "wall-refetch-consent");
    assert!(
        ladder_entries.is_empty(),
        "withholding Consent wall on Wall refetch must never enter Challenge ladder: {ladder_entries:?}"
    );
    let prov = provenance_entries(&env, "wall-refetch-consent");
    assert!(
        prov.iter().any(|entry| {
            entry["action"] == json!("refetch_stopped")
                && entry["domain"] == json!(CONSENT_REFETCH_HOST)
                && entry["cause"] == json!("consent_required")
        }),
        "expected refetch_stopped with cause=consent_required: {prov:?}"
    );
    assert!(
        !prov.iter().any(|entry| {
            entry["action"] == json!("refetched_without_site_data")
                && entry["domain"] == json!(CONSENT_REFETCH_HOST)
        }),
        "withholding Consent wall refetch must NOT record refetched_without_site_data: {prov:?}"
    );
    assert!(
        prov.iter().any(|entry| {
            entry["action"] == json!("refetch_skipped")
                && entry["domain"] == json!(CONSENT_REFETCH_HOST)
                && entry["reason"] == json!("stopped_for_domain")
        }),
        "expected refetch_skipped(stopped_for_domain) on /article-2: {prov:?}"
    );
}

/// A Challenge met later by a Session that previously cleared the site's data
/// during a successful Wall refetch ends refetching on the domain for the rest
/// of the Run (across Sessions too) and still goes down the Challenge ladder
/// (ADR 0052; #1071).
///
/// Covers: `story:8-79`, `error:challenge_unsolved`, `operation:needs_you.list`
#[test]
fn challenge_after_session_cleared_site_data_ends_refetching_and_still_runs_ladder() {
    const SITE_HOST: &str = "cleared-then-chal.test";

    let site = LoopbackSite::start(|host, path, n, _port| match (host, path, n) {
        (SITE_HOST, "/paywall-1", 1) | (SITE_HOST, "/paywall-2", _) => ScriptedResponse {
            status: "200 OK",
            extra_headers: String::new(),
            body: PAYWALL_SHORT_HTML.to_owned(),
        },
        (SITE_HOST, "/paywall-1", _) => ScriptedResponse {
            status: "200 OK",
            extra_headers: String::new(),
            body: full_article_html(),
        },
        (SITE_HOST, "/challenge", _) => ScriptedResponse {
            status: "403 Forbidden",
            extra_headers: "cf-mitigated: challenge\r\n".to_owned(),
            body: CLOUDFLARE_403_HTML.to_owned(),
        },
        _ => ScriptedResponse {
            status: "404 Not Found",
            extra_headers: String::new(),
            body: String::new(),
        },
    });

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let extra =
        format!("wall.domains = [\"{SITE_HOST}\"]\nwall.refetch_domains = [\"{SITE_HOST}\"]");
    let (_stops, endpoint, token) =
        start_daemon_with_extra_config(&env, &cache, &proving_ground, &extra);

    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Cli)
            .token(&token),
    );
    let mut person_id = 0_i64;

    let mut client = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Rust)
            .token(&token),
    );
    let started = client.call(
        1,
        "run.start",
        &json!({
            "run_id": "cleared-then-chal",
            "settings": {
                "egress": {
                    "offline": true,
                    "private_ranges": [SITE_HOST],
                },
                "network": {
                    "resolve": {
                        SITE_HOST: ["127.0.0.1"],
                    },
                },
                "timeout": { "challenge_wait": 150, "challenge": 5_000 },
                "session": { "recovery": { "human_pause": false } },
            },
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");

    // 1. Session 1 triggers a successful Wall refetch on `/paywall-1`, clearing
    //    site data for `SITE_HOST`.
    let page1 = opened(&client.call(2, "run.new_page", &json!({ "run_id": "cleared-then-chal" })));
    let pw1 = client.call(
        3,
        "page.goto",
        &json!({ "page_id": page1.page_id, "url": site.url(SITE_HOST, "/paywall-1") }),
    );
    assert_eq!(pw1["result"]["response"]["status"], json!(200), "{pw1}");
    assert_eq!(
        site.count(SITE_HOST, "/paywall-1"),
        2,
        "expected initial fetch plus one successful uncached refetch"
    );

    // 2. Session 1 later hits a Challenge on `SITE_HOST`: refetching ends on
    //    `SITE_HOST` AND the Challenge still goes down the Challenge ladder.
    let chal = client.call(
        4,
        "page.goto",
        &json!({ "page_id": page1.page_id, "url": site.url(SITE_HOST, "/challenge") }),
    );
    assert_eq!(
        chal["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "later Challenge after data clear must still run the Challenge ladder: {chal}"
    );
    assert_eq!(
        chal["error"]["data"]["block_cause"],
        json!("challenge"),
        "{chal}"
    );
    let steps = chal["error"]["data"]["steps"]
        .as_array()
        .expect("challenge_unsolved steps");
    assert!(
        steps
            .iter()
            .any(|s| s["step"] == json!("timed_wait") && s["outcome"] == json!("timed_out")),
        "expected timed_wait step in ladder: {steps:?}"
    );

    let stopped_item = wait_for_refetch_stopped_item(&mut person, &mut person_id, SITE_HOST);
    assert_eq!(
        stopped_item["kind"],
        json!("wall_refetch_stopped"),
        "{stopped_item}"
    );

    // 3. A second Session in the same Run visiting `/paywall-2` must NOT refetch.
    let session2 = client.call(
        5,
        "run.new_session",
        &json!({ "run_id": "cleared-then-chal" }),
    )["result"]["session_id"]
        .as_str()
        .expect("session2 id")
        .to_owned();
    let page2 = opened(&client.call(6, "session.new_page", &json!({ "session_id": session2 })));
    let pw2 = client.call(
        7,
        "page.goto",
        &json!({ "page_id": page2.page_id, "url": site.url(SITE_HOST, "/paywall-2") }),
    );
    assert_eq!(pw2["result"]["response"]["status"], json!(200), "{pw2}");
    assert_eq!(
        site.count(SITE_HOST, "/paywall-2"),
        1,
        "refetching must stay stopped across Sessions of the Run after post-clear Challenge"
    );

    let _ = client.call(8, "run.finish", &json!({ "run_id": "cleared-then-chal" }));
    drop(client);
    drop(person);

    let prov = provenance_entries(&env, "cleared-then-chal");
    assert!(
        prov.iter().any(|entry| {
            entry["action"] == json!("refetched_without_site_data")
                && entry["domain"] == json!(SITE_HOST)
        }),
        "expected initial refetched_without_site_data: {prov:?}"
    );
    assert!(
        prov.iter().any(|entry| {
            entry["action"] == json!("refetch_stopped")
                && entry["domain"] == json!(SITE_HOST)
                && entry["cause"] == json!("challenge")
        }),
        "expected refetch_stopped with cause=challenge: {prov:?}"
    );
    assert!(
        prov.iter().any(|entry| {
            entry["action"] == json!("challenge_ladder") && entry["step"] == json!("timed_wait")
        }),
        "expected challenge_ladder Provenance entry: {prov:?}"
    );
    assert!(
        prov.iter().any(|entry| {
            entry["action"] == json!("refetch_skipped")
                && entry["domain"] == json!(SITE_HOST)
                && entry["reason"] == json!("stopped_for_domain")
        }),
        "expected refetch_skipped(stopped_for_domain) on Session 2: {prov:?}"
    );
}

/// A post-data-clear Challenge reached through a cross-domain HTTP 302
/// redirect (`cleared-redir.test` -> `challenge-edge.test`) checks
/// `response.redirect_chain` hops too, stopping refetching on the cleared
/// origin domain across Sessions of the Run while still running the Challenge
/// ladder (ADR 0052; #1071).
///
/// Covers: `story:8-79`, `error:challenge_unsolved`, `operation:needs_you.list`
#[test]
fn post_clear_cross_domain_redirect_challenge_stops_refetching_on_cleared_domain() {
    const CLEARED_HOST: &str = "cleared-redir.test";
    const EDGE_HOST: &str = "challenge-edge.test";

    let site = LoopbackSite::start(|host, path, n, port| match (host, path, n) {
        (CLEARED_HOST, "/paywall-1", 1) | (CLEARED_HOST, "/paywall-2", _) => ScriptedResponse {
            status: "200 OK",
            extra_headers: String::new(),
            body: PAYWALL_SHORT_HTML.to_owned(),
        },
        (CLEARED_HOST, "/paywall-1", _) => ScriptedResponse {
            status: "200 OK",
            extra_headers: String::new(),
            body: full_article_html(),
        },
        (CLEARED_HOST, "/gated", _) => ScriptedResponse {
            status: "302 Found",
            extra_headers: format!("Location: http://{EDGE_HOST}:{port}/verify\r\n"),
            body: String::new(),
        },
        (EDGE_HOST, "/verify", _) => ScriptedResponse {
            status: "403 Forbidden",
            extra_headers: "cf-mitigated: challenge\r\n".to_owned(),
            body: CLOUDFLARE_403_HTML.to_owned(),
        },
        _ => ScriptedResponse {
            status: "404 Not Found",
            extra_headers: String::new(),
            body: String::new(),
        },
    });

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let extra = format!(
        "wall.domains = [\"{CLEARED_HOST}\"]\n\
         wall.refetch_domains = [\"{CLEARED_HOST}\"]"
    );
    let (_stops, endpoint, token) =
        start_daemon_with_extra_config(&env, &cache, &proving_ground, &extra);

    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Cli)
            .token(&token),
    );
    let mut person_id = 0_i64;

    let mut client = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Rust)
            .token(&token),
    );
    let started = client.call(
        1,
        "run.start",
        &json!({
            "run_id": "cleared-redir-chal",
            "settings": {
                "egress": {
                    "offline": true,
                    "private_ranges": [CLEARED_HOST, EDGE_HOST],
                },
                "network": {
                    "resolve": {
                        CLEARED_HOST: ["127.0.0.1"],
                        EDGE_HOST: ["127.0.0.1"],
                    },
                },
                "timeout": { "challenge_wait": 150, "challenge": 5_000 },
                "session": { "recovery": { "human_pause": false } },
            },
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");

    // 1. Session 1 clears site data on `CLEARED_HOST` via a successful refetch.
    let page1 = opened(&client.call(
        2,
        "run.new_page",
        &json!({ "run_id": "cleared-redir-chal" }),
    ));
    let pw1 = client.call(
        3,
        "page.goto",
        &json!({ "page_id": page1.page_id, "url": site.url(CLEARED_HOST, "/paywall-1") }),
    );
    assert_eq!(pw1["result"]["response"]["status"], json!(200), "{pw1}");
    assert_eq!(site.count(CLEARED_HOST, "/paywall-1"), 2);

    // 2. Session 1 hits a cross-domain 302 redirect from `CLEARED_HOST/gated`
    //    to a 403 Challenge on `EDGE_HOST/verify`: ladder still runs AND
    //    refetching stops for `CLEARED_HOST`.
    let chal = client.call(
        4,
        "page.goto",
        &json!({ "page_id": page1.page_id, "url": site.url(CLEARED_HOST, "/gated") }),
    );
    assert_eq!(
        chal["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "post-clear cross-domain Challenge must still run the Challenge ladder: {chal}"
    );
    assert_eq!(
        chal["error"]["data"]["block_cause"],
        json!("challenge"),
        "{chal}"
    );

    let stopped_item = wait_for_refetch_stopped_item(&mut person, &mut person_id, CLEARED_HOST);
    assert_eq!(
        stopped_item["kind"],
        json!("wall_refetch_stopped"),
        "{stopped_item}"
    );

    // 3. Session 2 visiting `CLEARED_HOST/paywall-2` must NOT refetch.
    let session2 = client.call(
        5,
        "run.new_session",
        &json!({ "run_id": "cleared-redir-chal" }),
    )["result"]["session_id"]
        .as_str()
        .expect("session2 id")
        .to_owned();
    let page2 = opened(&client.call(6, "session.new_page", &json!({ "session_id": session2 })));
    let pw2 = client.call(
        7,
        "page.goto",
        &json!({ "page_id": page2.page_id, "url": site.url(CLEARED_HOST, "/paywall-2") }),
    );
    assert_eq!(pw2["result"]["response"]["status"], json!(200), "{pw2}");
    assert_eq!(
        site.count(CLEARED_HOST, "/paywall-2"),
        1,
        "refetching on cleared domain must stop across Sessions after cross-domain 302 Challenge"
    );

    let _ = client.call(8, "run.finish", &json!({ "run_id": "cleared-redir-chal" }));
    drop(client);
    drop(person);

    let prov = provenance_entries(&env, "cleared-redir-chal");
    assert!(
        prov.iter().any(|entry| {
            entry["action"] == json!("refetch_stopped")
                && entry["domain"] == json!(CLEARED_HOST)
                && entry["cause"] == json!("challenge")
        }),
        "expected refetch_stopped for {CLEARED_HOST}: {prov:?}"
    );
    assert!(
        prov.iter().any(|entry| {
            entry["action"] == json!("refetch_skipped")
                && entry["domain"] == json!(CLEARED_HOST)
                && entry["reason"] == json!("stopped_for_domain")
        }),
        "expected refetch_skipped(stopped_for_domain) for {CLEARED_HOST}: {prov:?}"
    );
}

/// `payment_required` (including HTTP 402 and `302 -> tollbit.<domain>`
/// landing on a `200` page carrying CAPTCHA/Challenge markers) and
/// `consent_required` never enter the Challenge ladder, never wait on
/// `timeout.challenge_wait`, and never trigger a Challenge Human pause —
/// including on a domain that already learned a Challenge step in the same Run
/// (ADRs 0045 and 0048; #1071).
///
/// Covers: `story:8-79`, `error:blocked`
#[test]
fn payment_required_and_consent_required_never_enter_challenge_ladder() {
    const MIXED_HOST: &str = "mixed-conditions.test";
    const TOLLBIT_HOST: &str = "tollbit.mixed-conditions.test";

    let site = LoopbackSite::start(|host, path, n, port| {
        match (host, path) {
        (MIXED_HOST, "/invisible-challenge") if n == 1 => ScriptedResponse {
            status: "403 Forbidden",
            extra_headers: "cf-mitigated: challenge\r\n".to_owned(),
            body: "<!DOCTYPE html><html><head><title>Challenge</title></head>\
                   <body><script>setTimeout(() => location.reload(), 250);</script></body></html>"
                .to_owned(),
        },
        (MIXED_HOST, "/invisible-challenge") => ScriptedResponse {
            status: "200 OK",
            extra_headers: String::new(),
            body: "<!DOCTYPE html><html><head><title>Cleared</title></head><body><main><p>Cleared.</p></main></body></html>"
                .to_owned(),
        },
        (MIXED_HOST, "/paid-402") => ScriptedResponse {
            status: "402 Payment Required",
            extra_headers: String::new(),
            body: "<!DOCTYPE html><html><head><title>Pay</title></head><body><h1>Payment Required</h1></body></html>"
                .to_owned(),
        },
        (MIXED_HOST, "/tollbit-captcha") => ScriptedResponse {
            status: "302 Found",
            extra_headers: format!("Location: http://{TOLLBIT_HOST}:{port}/paywall-captcha\r\n"),
            body: String::new(),
        },
        (TOLLBIT_HOST, "/paywall-captcha") => ScriptedResponse {
            status: "200 OK",
            extra_headers: String::new(),
            body: CAPTCHA_200_HTML.to_owned(),
        },
        (MIXED_HOST, "/tollbit-anubis") => ScriptedResponse {
            status: "302 Found",
            extra_headers: format!("Location: http://{TOLLBIT_HOST}:{port}/paywall-anubis\r\n"),
            body: String::new(),
        },
        (TOLLBIT_HOST, "/paywall-anubis") => ScriptedResponse {
            status: "200 OK",
            extra_headers: String::new(),
            body: ANUBIS_200_HTML.to_owned(),
        },
        (MIXED_HOST, "/consent-wall") => ScriptedResponse {
            status: "200 OK",
            extra_headers: String::new(),
            body: CONSENT_WALL_HTML.to_owned(),
        },
        _ => ScriptedResponse {
            status: "404 Not Found",
            extra_headers: String::new(),
            body: String::new(),
        },
    }
    });

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);

    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Cli)
            .token(&token),
    );
    let mut client = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Rust)
            .token(&token),
    );

    let mut private_ranges: Vec<String> = proving_ground
        .description()
        .resolve
        .keys()
        .cloned()
        .collect();
    private_ranges.push(MIXED_HOST.to_owned());
    private_ranges.push(TOLLBIT_HOST.to_owned());
    let mut resolve: serde_json::Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, addr)| (host.clone(), json!([addr])))
        .collect();
    resolve.insert(MIXED_HOST.to_owned(), json!(["127.0.0.1"]));
    resolve.insert(TOLLBIT_HOST.to_owned(), json!(["127.0.0.1"]));

    let started = client.call(
        1,
        "run.start",
        &json!({
            "run_id": "site-conditions",
            "settings": {
                "egress": {
                    "offline": true,
                    "private_ranges": private_ranges,
                },
                "network": {
                    "resolve": resolve,
                },
                "timeout": { "challenge_wait": 10_000, "human_pause": 60_000 },
                "session": { "recovery": { "human_pause": true } },
            },
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");
    let page = opened(&client.call(2, "run.new_page", &json!({ "run_id": "site-conditions" })));

    // 1. Clear an invisible Challenge on `MIXED_HOST` so the domain has a
    //    learned Challenge step in run state.
    let cleared = client.call(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url(MIXED_HOST, "/invisible-challenge") }),
    );
    assert_eq!(
        cleared["result"]["response"]["status"],
        json!(200),
        "invisible challenge should clear via timed_wait: {cleared}"
    );

    let mut assert_blocked = |id: i64, url: String, expected_cause: &str| {
        let reply = client.call(
            id,
            "page.goto",
            &json!({ "page_id": page.page_id, "url": url }),
        );
        assert_eq!(reply["error"]["data"]["code"], json!("blocked"), "{reply}");
        assert_eq!(
            reply["error"]["data"]["cause"],
            json!(expected_cause),
            "{reply}"
        );
    };

    // 2. `payment_required` on the Proving ground, on `MIXED_HOST` (402), AND
    //    via `302 -> tollbit.<domain>` landing on a 200 CAPTCHA or Anubis
    //    Challenge page: all raise `blocked(payment_required)` at once without
    //    entering the ladder.
    assert_blocked(
        4,
        proving_ground.url("5.access.test", "/corpus/payment"),
        "payment_required",
    );
    assert_blocked(5, site.url(MIXED_HOST, "/paid-402"), "payment_required");
    assert_blocked(
        6,
        site.url(MIXED_HOST, "/tollbit-captcha"),
        "payment_required",
    );
    assert_blocked(
        7,
        site.url(MIXED_HOST, "/tollbit-anubis"),
        "payment_required",
    );

    // 3. `consent_required` on the Proving ground (`consent.test/wall` and
    //    `/pay-or-accept`) AND on `MIXED_HOST`: all raise `blocked` with
    //    `consent_required` at once without entering the ladder.
    assert_blocked(
        8,
        proving_ground.url("consent.test", "/wall"),
        "consent_required",
    );
    assert_blocked(
        9,
        proving_ground.url("consent.test", "/pay-or-accept"),
        "consent_required",
    );
    assert_blocked(
        10,
        site.url(MIXED_HOST, "/consent-wall"),
        "consent_required",
    );

    // No Human pause was raised for any of those pages.
    let pauses = person.call(1, "needs_you.list", &json!({ "kinds": ["human_pause"] }));
    assert_eq!(pauses["result"]["items"], json!([]), "{pauses}");

    let _ = client.call(11, "run.finish", &json!({ "run_id": "site-conditions" }));
    drop(client);
    drop(person);

    // Only the initial `/invisible-challenge` URL entered the Challenge ladder;
    // none of the `payment_required` or `consent_required` URLs did.
    let ladder_entries = ladder_trace_entries(&env, "site-conditions");
    assert!(
        !ladder_entries.is_empty(),
        "expected ladder entry for /invisible-challenge"
    );
    assert!(
        ladder_entries.iter().all(|entry| {
            entry["url"]
                .as_str()
                .is_some_and(|u| u.ends_with("/invisible-challenge"))
        }),
        "payment_required and consent_required must never produce challenge_ladder entries: {ladder_entries:?}"
    );
}

/// Live Chromium regression proof for I1 + I2 (Blockers 1 & 2, S1–S8):
/// - `b1-replstate.test`: refused refetch calls `history.replaceState` +
///   `setTimeout(location.reload, 150)` -> restores `"Short paywall"` at
///   `/article-1`, 0 requests to `/challenged`, 0 ladder entries;
/// - `b1-hash.test`: refused refetch sets `location.hash = '#verify'` +
///   `setTimeout(location.reload, 150)` -> window-destroying restore back to
///   `/article-1` (no `#verify`), `count == 2`, 0 ladder entries;
/// - `b1-slowsub200.test` (with Filter lists OFF to prove `ensure_fetch()`
///   arms Fetch before reload!): 200 Anubis `PoW` Challenge with slow subresource
///   (250 ms) + `setTimeout(location.reload, 20)` -> 3rd request suppressed
///   (`count == 2`), restores `"Short paywall"` (NOT `"Full article"`),
///   `refetch_stopped(challenge)`, `/article-2` `count == 1`;
/// - `b1-slowsub403.test`: 403 `cf-mitigated: challenge` with slow subresource
///   + 20 ms reload -> `count == 2`, restores `"Short paywall"`;
/// - `b1-metarefresh.test`: 200 Anubis with `<meta http-equiv="refresh"
///   content="0;url=/next">` + slow subresource -> `count(/next) == 0`,
///   `count(/article-1) == 2`, restores `"Short paywall"`.
///
/// Covers: `story:8-79`, `setting:wall.domains`, `setting:wall.refetch_domains`
#[test]
fn wall_refetch_replace_state_hash_slow_subresource_and_meta_refresh_restore_cleanly() {
    const REPLSTATE: &str = "b1-replstate.test";
    const HASH: &str = "b1-hash.test";
    const SLOWSUB200: &str = "b1-slowsub200.test";
    const SLOWSUB403: &str = "b1-slowsub403.test";
    const METAREFRESH: &str = "b1-metarefresh.test";
    const ALL_HOSTS: &[&str] = &[REPLSTATE, HASH, SLOWSUB200, SLOWSUB403, METAREFRESH];

    let site = LoopbackSite::start(|host, path, n, _port| {
        if path == "/slow-img" {
            std::thread::sleep(Duration::from_millis(250));
            return ScriptedResponse {
                status: "200 OK",
                extra_headers: String::new(),
                body: String::new(),
            };
        }
        match (host, path, n) {
            (_, "/article-1", 1) | (_, "/article-2", _) => ScriptedResponse {
                status: "200 OK",
                extra_headers: String::new(),
                body: PAYWALL_SHORT_HTML.to_owned(),
            },
            (REPLSTATE, "/article-1", _) => ScriptedResponse {
                status: "403 Forbidden",
                extra_headers: "cf-mitigated: challenge\r\n".to_owned(),
                body: "<!DOCTYPE html><html><head><title>Challenged</title></head><body>\
                       <script>history.replaceState(null, '', '/challenged');\
                       setTimeout(() => location.reload(), 150);</script></body></html>"
                    .to_owned(),
            },
            (REPLSTATE, "/challenged", _) => ScriptedResponse {
                status: "403 Forbidden",
                extra_headers: "cf-mitigated: challenge\r\n".to_owned(),
                body: CLOUDFLARE_403_HTML.to_owned(),
            },
            (HASH, "/article-1", _) => ScriptedResponse {
                status: "403 Forbidden",
                extra_headers: "cf-mitigated: challenge\r\n".to_owned(),
                body: "<!DOCTYPE html><html><head><title>HashChallenged</title></head><body>\
                       <script>location.hash = '#verify';\
                       setTimeout(() => location.reload(), 150);</script></body></html>"
                    .to_owned(),
            },
            (SLOWSUB200, "/article-1", 2) => ScriptedResponse {
                status: "200 OK",
                extra_headers: String::new(),
                body: "<!DOCTYPE html><html><head><title>Making sure you're not a bot!</title>\
                       <script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script></head>\
                       <body><h1>Making sure you're not a bot!</h1>\
                       <img src=\"/slow-img\">\
                       <script>setTimeout(() => location.reload(), 20);</script></body></html>"
                    .to_owned(),
            },
            (SLOWSUB200, "/article-1", _) | (METAREFRESH, "/next", _) => ScriptedResponse {
                status: "200 OK",
                extra_headers: String::new(),
                body: full_article_html(),
            },
            (SLOWSUB403, "/article-1", _) => ScriptedResponse {
                status: "403 Forbidden",
                extra_headers: "cf-mitigated: challenge\r\n".to_owned(),
                body: "<!DOCTYPE html><html><head><title>Slow403</title></head><body>\
                       <img src=\"/slow-img\">\
                       <script>setTimeout(() => location.reload(), 20);</script></body></html>"
                    .to_owned(),
            },
            (METAREFRESH, "/article-1", _) => ScriptedResponse {
                status: "200 OK",
                extra_headers: String::new(),
                body: "<!DOCTYPE html><html><head>\
                       <meta http-equiv=\"refresh\" content=\"0;url=/next\">\
                       <title>Making sure you're not a bot!</title>\
                       <script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script></head>\
                       <body><h1>Making sure you're not a bot!</h1>\
                       <img src=\"/slow-img\"></body></html>"
                    .to_owned(),
            },
            _ => ScriptedResponse {
                status: "404 Not Found",
                extra_headers: String::new(),
                body: String::new(),
            },
        }
    });

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let host_list = ALL_HOSTS
        .iter()
        .map(|h| format!("\"{h}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let extra = format!("wall.domains = [{host_list}]\nwall.refetch_domains = [{host_list}]");
    let (_stops, endpoint, token) =
        start_daemon_with_extra_config(&env, &cache, &proving_ground, &extra);

    let mut client = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Rust)
            .token(&token),
    );
    let resolve: serde_json::Map<String, Value> = ALL_HOSTS
        .iter()
        .map(|h| ((*h).to_owned(), json!(["127.0.0.1"])))
        .collect();
    // Run with Filter lists OFF (`filter_lists.built_in: []`) to prove I1.1
    // arms CDP Fetch before Wall refetch reload even on clean relayed Sessions.
    let started = client.call(
        1,
        "run.start",
        &json!({
            "run_id": "wall-refetch-b1-r3",
            "settings": {
                "egress": {
                    "offline": true,
                    "private_ranges": ALL_HOSTS,
                },
                "network": { "resolve": resolve },
                "filter_lists": { "ads": false, "trackers": false, "annoyances": false },
                "timeout": { "challenge_wait": 10_000, "human_pause": 60_000 },
                "session": { "recovery": { "human_pause": false } },
            },
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");
    let page = opened(&client.call(
        2,
        "run.new_page",
        &json!({ "run_id": "wall-refetch-b1-r3" }),
    ));

    let mut req_id = 10_i64;
    for host in ALL_HOSTS {
        req_id += 1;
        let goto = client.call(
            req_id,
            "page.goto",
            &json!({ "page_id": page.page_id, "url": site.url(host, "/article-1") }),
        );
        assert_eq!(
            goto["result"]["response"]["status"],
            json!(200),
            "{host} goto must keep first-served 200: {goto}"
        );
        // Wait past the 150 ms timer window to prove refused timers were destroyed.
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            site.count(host, "/article-1"),
            2,
            "{host} must never fire a 3rd HTTP request on refetch"
        );
        req_id += 1;
        let eval = client.call(
            req_id,
            "page.evaluate",
            &json!({
                "page_id": page.page_id,
                "function": "() => [document.title, location.pathname, location.hash]",
            }),
        );
        assert!(eval["error"].is_null(), "{host} eval failed: {eval}");
        assert_eq!(
            eval["result"]["value"],
            json!(["Short paywall", "/article-1", ""]),
            "{host} must restore first-served document at exact /article-1 without hash: {eval}"
        );
    }

    assert_eq!(
        site.count(REPLSTATE, "/challenged"),
        0,
        "replaceState timer must never fire /challenged"
    );
    assert_eq!(
        site.count(METAREFRESH, "/next"),
        0,
        "meta refresh must be suppressed inline and never hit /next"
    );

    // Subsequent page on `SLOWSUB200` must NOT refetch now that domain is stopped.
    let goto2 = client.call(
        100,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url(SLOWSUB200, "/article-2") }),
    );
    assert_eq!(goto2["result"]["response"]["status"], json!(200), "{goto2}");
    assert_eq!(site.count(SLOWSUB200, "/article-2"), 1);

    let _ = client.call(
        101,
        "run.finish",
        &json!({ "run_id": "wall-refetch-b1-r3" }),
    );
    drop(client);

    let ladder_entries = ladder_trace_entries(&env, "wall-refetch-b1-r3");
    assert!(
        ladder_entries.is_empty(),
        "none of the refused refetches may enter the Challenge ladder: {ladder_entries:?}"
    );
    let prov = provenance_entries(&env, "wall-refetch-b1-r3");
    for host in ALL_HOSTS {
        assert!(
            prov.iter().any(|e| {
                e["action"] == json!("refetch_stopped")
                    && e["domain"] == json!(host)
                    && e["cause"] == json!("challenge")
            }),
            "expected refetch_stopped(challenge) for {host}: {prov:?}"
        );
        assert!(
            !prov.iter().any(|e| {
                e["action"] == json!("refetched_without_site_data") && e["domain"] == json!(host)
            }),
            "refused {host} must NOT record refetched_without_site_data: {prov:?}"
        );
    }
}

/// Live Chromium regression proof for I3 (Blocker 3 + S9–S10):
/// - `b2-iframe-oopif.test`: cross-origin OOPIF withholding Consent wall on
///   Wall refetch restores `"Short paywall"`, stops refetching with
///   `consent_required`, leaks zero `blocked(consent_required)` on the next
///   call, and stops `/article-2` (`count == 1`);
/// - `b2-iframe-same.test`: same-origin iframe withholding Consent wall on
///   Wall refetch does the same;
/// - `b2-iframe-ask.test`: OOPIF withholding Consent wall on Wall refetch with
///   `consent.on_wall = "ask"` raises ZERO Human pause, restores `"Short
///   paywall"`, and stops refetching;
/// - `b2-late-iframe.test`: after `/article-1` clears site data via a
///   successful refetch, a late dynamic CMP iframe injects a withholding
///   Consent wall -> next call raises `blocked(consent_required)` AND stops
///   refetching so `/article-2` has `count == 1`.
///
/// Covers: `story:8-79`, `setting:wall.domains`, `setting:wall.refetch_domains`, `setting:consent.on_wall`
#[test]
fn wall_refetch_iframe_oopif_ask_and_late_consent_walls_stop_refetching() {
    const OOPIF_HOST: &str = "b2-iframe-oopif.test";
    const SAME_HOST: &str = "b2-iframe-same.test";
    const ASK_HOST: &str = "b2-iframe-ask.test";
    const LATE_HOST: &str = "b2-late-iframe.test";
    const CMP_HOST: &str = "b2-cmp-frame.test";
    const ALL_HOSTS: &[&str] = &[OOPIF_HOST, SAME_HOST, ASK_HOST, LATE_HOST, CMP_HOST];

    let site = LoopbackSite::start(|host, path, n, port| {
        match (host, path, n) {
        (OOPIF_HOST | SAME_HOST | ASK_HOST | LATE_HOST, "/article-1", 1)
        | (OOPIF_HOST | SAME_HOST | ASK_HOST | LATE_HOST, "/article-2", _) => ScriptedResponse {
            status: "200 OK",
            extra_headers: String::new(),
            body: PAYWALL_SHORT_HTML.to_owned(),
        },
        (OOPIF_HOST | ASK_HOST, "/article-1", _) => ScriptedResponse {
            status: "200 OK",
            extra_headers: String::new(),
            body: format!(
                "<!DOCTYPE html><html><head><title>Refetched with OOPIF CMP</title></head><body>\
                 <iframe src=\"http://{CMP_HOST}:{port}/cmp-frame\" \
                 style=\"position:fixed;inset:0;width:100vw;height:100vh;border:0;z-index:9999\"></iframe>\
                 <main><article><h1>Behind wall</h1></article></main></body></html>"
            ),
        },
        (SAME_HOST, "/article-1", _) => ScriptedResponse {
            status: "200 OK",
            extra_headers: String::new(),
            body: "<!DOCTYPE html><html><head><title>Refetched with same-origin CMP</title></head><body>\
                   <iframe src=\"/cmp-frame\" \
                   style=\"position:fixed;inset:0;width:100vw;height:100vh;border:0;z-index:9999\"></iframe>\
                   <main><article><h1>Behind wall</h1></article></main></body></html>"
                .to_owned(),
        },
        (LATE_HOST, "/article-1", _) => ScriptedResponse {
            status: "200 OK",
            extra_headers: String::new(),
            // Withholding (< 150 words) page that initially has no Consent wall
            // so refetch succeeds & clears site data, then injects a full-viewport
            // withholding CMP iframe dynamically via `window.__injectCmp()`.
            body: format!(
                "<!DOCTYPE html><html><head><title>Short gated page</title></head><body>\
                 <main><article><h1>Behind wall</h1></article></main>\
                 <script>window.__injectCmp = () => {{\
                   const f = document.createElement('iframe');\
                   f.src = 'http://{CMP_HOST}:{port}/late-cmp-frame';\
                   f.style.cssText = 'position:fixed;inset:0;width:100vw;height:100vh;border:0;z-index:9999';\
                   document.body.appendChild(f);\
                 }};</script></body></html>"
            ),
        },
        (CMP_HOST | SAME_HOST, "/cmp-frame", _) | (CMP_HOST, "/late-cmp-frame", _) => {
            ScriptedResponse {
                status: "200 OK",
                extra_headers: String::new(),
                body: CONSENT_WALL_HTML.to_owned(),
            }
        }
        _ => ScriptedResponse {
            status: "404 Not Found",
            extra_headers: String::new(),
            body: String::new(),
        },
    }
    });

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let extra = format!(
        "wall.domains = [\"{OOPIF_HOST}\", \"{SAME_HOST}\", \"{ASK_HOST}\", \"{LATE_HOST}\"]\n\
         wall.refetch_domains = [\"{OOPIF_HOST}\", \"{SAME_HOST}\", \"{ASK_HOST}\", \"{LATE_HOST}\"]"
    );
    let (_stops, endpoint, token) =
        start_daemon_with_extra_config(&env, &cache, &proving_ground, &extra);

    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Cli)
            .token(&token),
    );
    let mut person_id = 0_i64;
    let mut client = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Rust)
            .token(&token),
    );
    let resolve: serde_json::Map<String, Value> = ALL_HOSTS
        .iter()
        .map(|h| ((*h).to_owned(), json!(["127.0.0.1"])))
        .collect();

    // Run 1: default `consent.on_wall = "block"` covering OOPIF, same-origin, and late dynamic CMP iframe.
    let started1 = client.call(
        1,
        "run.start",
        &json!({
            "run_id": "wall-refetch-b2-r3",
            "settings": {
                "egress": { "offline": true, "private_ranges": ALL_HOSTS },
                "network": { "resolve": resolve },
            },
        }),
    );
    assert!(started1["error"].is_null(), "run.start failed: {started1}");
    let page1 = opened(&client.call(
        2,
        "run.new_page",
        &json!({ "run_id": "wall-refetch-b2-r3" }),
    ));

    let mut req_id = 10_i64;
    for host in [OOPIF_HOST, SAME_HOST] {
        req_id += 1;
        let goto1 = client.call(
            req_id,
            "page.goto",
            &json!({ "page_id": page1.page_id, "url": site.url(host, "/article-1") }),
        );
        assert_eq!(
            goto1["result"]["response"]["status"],
            json!(200),
            "{host}: {goto1}"
        );
        assert_eq!(site.count(host, "/article-1"), 2, "{host} refetch count");

        req_id += 1;
        let eval1 = client.call(
            req_id,
            "page.evaluate",
            &json!({ "page_id": page1.page_id, "function": "() => document.title" }),
        );
        assert!(
            eval1["error"].is_null(),
            "{host} next call must NOT leak blocked(consent_required): {eval1}"
        );
        assert_eq!(
            eval1["result"]["value"],
            json!("Short paywall"),
            "{host} must restore Short paywall: {eval1}"
        );
        let _ = wait_for_refetch_stopped_item(&mut person, &mut person_id, host);

        req_id += 1;
        let goto2 = client.call(
            req_id,
            "page.goto",
            &json!({ "page_id": page1.page_id, "url": site.url(host, "/article-2") }),
        );
        assert_eq!(goto2["result"]["response"]["status"], json!(200), "{goto2}");
        assert_eq!(
            site.count(host, "/article-2"),
            1,
            "{host} /article-2 must not refetch after iframe consent wall refusal"
        );
    }

    // S10: Late dynamic CMP iframe injected AFTER `/article-1` cleared site data.
    let goto_late = client.call(
        40,
        "page.goto",
        &json!({ "page_id": page1.page_id, "url": site.url(LATE_HOST, "/article-1") }),
    );
    assert_eq!(
        goto_late["result"]["response"]["status"],
        json!(200),
        "{goto_late}"
    );
    assert_eq!(site.count(LATE_HOST, "/article-1"), 2);

    let injected = client.call(
        41,
        "page.evaluate",
        &json!({ "page_id": page1.page_id, "function": "() => { window.__injectCmp(); return true; }" }),
    );
    assert!(injected["error"].is_null(), "inject failed: {injected}");

    // Wait for the late CMP iframe to load and trigger `blocked(consent_required)`.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_consent_blocked = false;
    let mut poll_id = 42_i64;
    while Instant::now() < deadline {
        if site.count(CMP_HOST, "/late-cmp-frame") >= 1 {
            poll_id += 1;
            let probe = client.call(
                poll_id,
                "page.evaluate",
                &json!({ "page_id": page1.page_id, "function": "() => document.title" }),
            );
            if probe["error"]["data"]["code"] == json!("blocked")
                && probe["error"]["data"]["cause"] == json!("consent_required")
            {
                saw_consent_blocked = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        saw_consent_blocked,
        "late dynamic CMP iframe must surface blocked(consent_required)"
    );
    let _ = wait_for_refetch_stopped_item(&mut person, &mut person_id, LATE_HOST);

    let goto_late2 = client.call(
        90,
        "page.goto",
        &json!({ "page_id": page1.page_id, "url": site.url(LATE_HOST, "/article-2") }),
    );
    assert_eq!(
        goto_late2["result"]["response"]["status"],
        json!(200),
        "{goto_late2}"
    );
    assert_eq!(
        site.count(LATE_HOST, "/article-2"),
        1,
        "late iframe consent_required on cleared Session must stop subsequent /article-2 refetch"
    );
    let _ = client.call(91, "run.finish", &json!({ "run_id": "wall-refetch-b2-r3" }));

    // Run 2: `consent.on_wall = "ask"` with OOPIF CMP on refetch -> NO Human pause raised!
    let started2 = client.call(
        100,
        "run.start",
        &json!({
            "run_id": "wall-refetch-b2-ask-r3",
            "settings": {
                "egress": { "offline": true, "private_ranges": ALL_HOSTS },
                "network": { "resolve": resolve },
                "consent": { "on_wall": "ask" },
            },
        }),
    );
    assert!(started2["error"].is_null(), "run2 start failed: {started2}");
    let page2 = opened(&client.call(
        101,
        "run.new_page",
        &json!({ "run_id": "wall-refetch-b2-ask-r3" }),
    ));
    let goto_ask = client.call(
        102,
        "page.goto",
        &json!({ "page_id": page2.page_id, "url": site.url(ASK_HOST, "/article-1") }),
    );
    assert_eq!(
        goto_ask["result"]["response"]["status"],
        json!(200),
        "{goto_ask}"
    );
    let eval_ask = client.call(
        103,
        "page.evaluate",
        &json!({ "page_id": page2.page_id, "function": "() => document.title" }),
    );
    assert!(eval_ask["error"].is_null(), "{eval_ask}");
    assert_eq!(eval_ask["result"]["value"], json!("Short paywall"));
    person_id += 1;
    let pauses = person.call(
        person_id,
        "needs_you.list",
        &json!({ "kinds": ["human_pause"] }),
    );
    assert_eq!(
        pauses["result"]["items"],
        json!([]),
        "consent.on_wall=ask OOPIF on Wall refetch must NOT open a Human pause: {pauses}"
    );
    let goto_ask2 = client.call(
        104,
        "page.goto",
        &json!({ "page_id": page2.page_id, "url": site.url(ASK_HOST, "/article-2") }),
    );
    assert_eq!(
        goto_ask2["result"]["response"]["status"],
        json!(200),
        "{goto_ask2}"
    );
    assert_eq!(site.count(ASK_HOST, "/article-2"), 1);
    let _ = client.call(
        105,
        "run.finish",
        &json!({ "run_id": "wall-refetch-b2-ask-r3" }),
    );
    drop(client);
    drop(person);

    let prov1 = provenance_entries(&env, "wall-refetch-b2-r3");
    for host in [OOPIF_HOST, SAME_HOST, LATE_HOST] {
        assert!(
            prov1.iter().any(|e| {
                e["action"] == json!("refetch_stopped")
                    && e["domain"] == json!(host)
                    && e["cause"] == json!("consent_required")
            }),
            "expected refetch_stopped(consent_required) for {host}: {prov1:?}"
        );
    }
    for host in [OOPIF_HOST, SAME_HOST] {
        assert!(
            !prov1.iter().any(|e| {
                e["action"] == json!("refetched_without_site_data") && e["domain"] == json!(host)
            }),
            "{host} must NOT record refetched_without_site_data: {prov1:?}"
        );
    }
    let prov2 = provenance_entries(&env, "wall-refetch-b2-ask-r3");
    assert!(
        prov2.iter().any(|e| {
            e["action"] == json!("refetch_stopped")
                && e["domain"] == json!(ASK_HOST)
                && e["cause"] == json!("consent_required")
        }),
        "expected refetch_stopped(consent_required) for {ASK_HOST}: {prov2:?}"
    );
}

/// Live Chromium regression proof for I4 (FR(b) + S11):
/// After a domain learns `human_pause`, a subsequent challenged page whose
/// subresource was blocked by Filter lists runs ADR 0047's `filter_retry`
/// first; when `filter_retry` does not clear (`still_challenge`):
/// - on a Session with Human pause present, the ladder jumps directly to
///   `human_pause` with ZERO `timed_wait` (skipping a 60 s `challenge_wait`);
/// - on a headless Session (`human_pause: false`), the ladder skips directly
///   to `Unsolved` with `[filter_retry=not_cleared, human_pause=skipped("learned_step_absent")]`
///   and ZERO `timed_wait` (ADRs 0035, 0047 and 0128; #1071).
///
/// Covers: `story:8-76`, `error:challenge_unsolved`
#[test]
fn learned_human_pause_resumes_after_uncleared_filter_retry_without_timed_wait() {
    const FR_HOST: &str = "fr-uncleared.test";

    let site = LoopbackSite::start(|host, path, n, _port| match (host, path, n) {
        (FR_HOST, "/learn", 1) => ScriptedResponse {
            status: "403 Forbidden",
            extra_headers: "cf-mitigated: challenge\r\n".to_owned(),
            body: CLOUDFLARE_403_HTML.to_owned(),
        },
        (FR_HOST, "/learn", _) => ScriptedResponse {
            status: "200 OK",
            extra_headers: String::new(),
            body: full_article_html(),
        },
        (FR_HOST, "/blocked-uncleared" | "/blocked-uncleared-headless", _) => ScriptedResponse {
            status: "403 Forbidden",
            extra_headers: "cf-mitigated: challenge\r\n".to_owned(),
            body: "<!DOCTYPE html><html><head><title>Challenged</title>\
                   <script src=\"/js/adobe-analytics.js\"></script></head>\
                   <body><h1>Checking your browser</h1></body></html>"
                .to_owned(),
        },
        (FR_HOST, "/js/adobe-analytics.js", _) => ScriptedResponse {
            status: "200 OK",
            extra_headers: String::new(),
            body: "/* tracker */".to_owned(),
        },
        _ => ScriptedResponse {
            status: "404 Not Found",
            extra_headers: String::new(),
            body: String::new(),
        },
    });

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);

    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Cli)
            .token(&token),
    );
    let mut person_id = 0_i64;
    let mut setup = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Rust)
            .token(&token),
    );
    let started = setup.call(
        1,
        "run.start",
        &json!({
            "run_id": "fr-uncleared-r3",
            "settings": {
                "egress": { "offline": true, "private_ranges": [FR_HOST] },
                "network": { "resolve": { FR_HOST: ["127.0.0.1"] } },
                "timeout": { "challenge_wait": 60_000, "challenge": 120_000, "human_pause": 60_000 },
                "session": { "recovery": { "human_pause": true } },
            },
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");

    // 1. Learn `human_pause` on `FR_HOST` via a short per-Session `challenge_wait`.
    let s1 = setup.call(
        2,
        "run.new_session",
        &json!({
            "run_id": "fr-uncleared-r3",
            "settings": { "timeout": { "challenge_wait": 120 } },
        }),
    )["result"]["session_id"]
        .as_str()
        .expect("s1")
        .to_owned();
    let p1 = opened(&setup.call(3, "session.new_page", &json!({ "session_id": s1 })));
    let learn_url = site.url(FR_HOST, "/learn");
    let nav1 = spawn_goto(&endpoint, &token, &p1.page_id, &learn_url);
    let _ = wait_for_human_pause_item(&mut person, &mut person_id, "fr-learn", |item| {
        item["details"]["page"] == json!(p1.page_id)
            && item["details"]["step"] == json!("challenge")
    });
    person_id += 1;
    let ans1 = person.call(
        person_id,
        "page.pause_answer",
        &json!({ "page_id": p1.page_id, "answer": "done" }),
    );
    assert_eq!(ans1["result"]["accepted"], json!(true), "{ans1}");
    let reply1 = nav1.join().expect("nav1 joins");
    assert_eq!(
        reply1["result"]["response"]["status"],
        json!(200),
        "{reply1}"
    );

    // 2. Session 2 (60 s `challenge_wait`, `human_pause: true`) hits a challenged
    //    page with a Filter-list-blocked script whose `filter_retry` does NOT
    //    clear -> must jump directly to `human_pause` with ZERO `timed_wait`!
    let s2 = setup.call(
        4,
        "run.new_session",
        &json!({ "run_id": "fr-uncleared-r3" }),
    )["result"]["session_id"]
        .as_str()
        .expect("s2")
        .to_owned();
    let p2 = opened(&setup.call(5, "session.new_page", &json!({ "session_id": s2 })));
    let uncleared_url = site.url(FR_HOST, "/blocked-uncleared");
    let nav2 = spawn_goto(&endpoint, &token, &p2.page_id, &uncleared_url);
    let _ = wait_for_human_pause_item(&mut person, &mut person_id, "fr-uncleared", |item| {
        item["details"]["page"] == json!(p2.page_id)
            && item["details"]["step"] == json!("challenge")
    });
    person_id += 1;
    let ans2 = person.call(
        person_id,
        "page.pause_answer",
        &json!({ "page_id": p2.page_id, "answer": "decline" }),
    );
    assert_eq!(ans2["result"]["accepted"], json!(true), "{ans2}");
    let reply2 = nav2.join().expect("nav2 joins");
    assert_eq!(
        reply2["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{reply2}"
    );
    let steps2 = reply2["error"]["data"]["steps"]
        .as_array()
        .expect("steps2 present");
    assert_eq!(
        steps2.len(),
        2,
        "expected [filter_retry, human_pause] with 0 timed_wait: {steps2:?}"
    );
    assert_eq!(steps2[0]["step"], json!("filter_retry"), "{steps2:?}");
    assert_eq!(steps2[0]["outcome"], json!("not_cleared"), "{steps2:?}");
    assert_eq!(steps2[1]["step"], json!("human_pause"), "{steps2:?}");
    assert_eq!(steps2[1]["outcome"], json!("not_cleared"), "{steps2:?}");

    // 3. Session 3 (headless: `human_pause: false`, 60 s `challenge_wait`)
    //    hits the same uncleared `filter_retry` -> records `human_pause=skipped("learned_step_absent")`
    //    and returns `challenge_unsolved` immediately with ZERO `timed_wait`!
    let s3 = setup.call(
        6,
        "run.new_session",
        &json!({
            "run_id": "fr-uncleared-r3",
            "settings": { "session": { "recovery": { "human_pause": false } } },
        }),
    )["result"]["session_id"]
        .as_str()
        .expect("s3")
        .to_owned();
    let p3 = opened(&setup.call(7, "session.new_page", &json!({ "session_id": s3 })));
    let reply3 = setup.call(
        8,
        "page.goto",
        &json!({ "page_id": p3.page_id, "url": site.url(FR_HOST, "/blocked-uncleared-headless") }),
    );
    assert_eq!(
        reply3["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{reply3}"
    );
    let steps3 = reply3["error"]["data"]["steps"]
        .as_array()
        .expect("steps3 present");
    assert_eq!(
        steps3.len(),
        2,
        "expected [filter_retry=not_cleared, human_pause=skipped] with 0 timed_wait: {steps3:?}"
    );
    assert_eq!(steps3[0]["step"], json!("filter_retry"), "{steps3:?}");
    assert_eq!(steps3[0]["outcome"], json!("not_cleared"), "{steps3:?}");
    assert_eq!(steps3[1]["step"], json!("human_pause"), "{steps3:?}");
    assert_eq!(steps3[1]["outcome"], json!("skipped"), "{steps3:?}");
    assert_eq!(
        steps3[1]["reason"],
        json!("learned_step_absent"),
        "{steps3:?}"
    );

    let _ = setup.call(9, "run.finish", &json!({ "run_id": "fr-uncleared-r3" }));
}

/// Live Chromium regression proof for R3 blockers (S6 `about:blank`/`blob:`
/// on-load replacement, S7 `<head>` `window.stop()` and chunked `<head>`
/// `location.reload()`, and refusal teardown clearing `PageState.failure` so
/// 302 egress refusals and `data:` scheme refusals never leak `egress_refused`
/// into the restored page's next call; ADR 0052; #1071).
///
/// Covers: `story:8-79`, `setting:wall.domains`, `setting:wall.refetch_domains`
#[test]
fn wall_refetch_s6_s7_and_refusal_teardown_never_leak_or_miss_challenges() {
    const S6_BLANK: &str = "s6-blank-onload.test";
    const S6_BLOB: &str = "s6-blob-onload.test";
    const S7_STOP: &str = "s7-head-stop.test";
    const S7_CHUNKED: &str = "s7-head-chunked.test";
    const I1_EGRESS_302: &str = "i1-egress-302.test";
    const I1_BLOCKED_EDGE: &str = "i1-blocked-edge.test";
    const S6_DATA_ONLOAD: &str = "s6-data-onload.test";
    const S6_DATA_PRELOAD: &str = "s6-data-preload.test";
    const WALL_HOSTS: &[&str] = &[
        S6_BLANK,
        S6_BLOB,
        S7_STOP,
        S7_CHUNKED,
        I1_EGRESS_302,
        S6_DATA_ONLOAD,
        S6_DATA_PRELOAD,
    ];
    const RESOLVE_HOSTS: &[&str] = &[
        S6_BLANK,
        S6_BLOB,
        S7_STOP,
        S7_CHUNKED,
        I1_EGRESS_302,
        I1_BLOCKED_EDGE,
        S6_DATA_ONLOAD,
        S6_DATA_PRELOAD,
    ];

    let site = LoopbackSite::start_streaming(|host, path, n, port| {
        match (host, path, n) {
        (
            S6_BLANK | S6_BLOB | S7_STOP | S7_CHUNKED | I1_EGRESS_302 | S6_DATA_ONLOAD
            | S6_DATA_PRELOAD,
            "/article-1",
            1,
        )
        | (
            S6_BLANK | S6_BLOB | S7_STOP | S7_CHUNKED | I1_EGRESS_302 | S6_DATA_ONLOAD
            | S6_DATA_PRELOAD,
            "/article-2",
            _,
        ) => (
            ScriptedResponse {
                status: "200 OK",
                extra_headers: String::new(),
                body: PAYWALL_SHORT_HTML.to_owned(),
            },
            None,
        ),
        (S6_BLANK, "/article-1", _) => (
            ScriptedResponse {
                status: "200 OK",
                extra_headers: String::new(),
                body: "<!DOCTYPE html><html><head><title>Making sure you're not a bot!</title>\
                       <script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script>\
                       <script>window.addEventListener('load', () => location.replace('about:blank'));</script></head>\
                       <body><h1>Making sure you're not a bot!</h1></body></html>"
                    .to_owned(),
            },
            None,
        ),
        (S6_BLOB, "/article-1", _) => (
            ScriptedResponse {
                status: "200 OK",
                extra_headers: String::new(),
                body: "<!DOCTYPE html><html><head><title>Making sure you're not a bot!</title>\
                       <script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script>\
                       <script>window.addEventListener('load', () => location.replace(\
                         URL.createObjectURL(new Blob(['<html><head><title>CleanBlob</title></head><body>Clean</body></html>'], {type:'text/html'}))\
                       ));</script></head>\
                       <body><h1>Making sure you're not a bot!</h1></body></html>"
                    .to_owned(),
            },
            None,
        ),
        (S7_STOP, "/article-1", _) => (
            ScriptedResponse {
                status: "200 OK",
                extra_headers: String::new(),
                body: "<!DOCTYPE html><html><head><title>Early</title><script>window.stop();</script></head>\
                       <body><script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script>\
                       <h1>Making sure you're not a bot!</h1></body></html>"
                    .to_owned(),
            },
            None,
        ),
        (S7_CHUNKED, "/article-1", _) => (
            ScriptedResponse {
                status: "200 OK",
                extra_headers: String::new(),
                body: "<!DOCTYPE html><html><head><title>Early</title><script>location.reload();</script></head>"
                    .to_owned(),
            },
            Some((
                Duration::from_millis(150),
                "<body><script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script>\
                 <h1>Making sure you're not a bot!</h1></body></html>"
                    .to_owned(),
            )),
        ),
        (I1_EGRESS_302, "/article-1", _) => (
            ScriptedResponse {
                status: "302 Found",
                extra_headers: format!("Location: http://{I1_BLOCKED_EDGE}:{port}/chal\r\n"),
                body: String::new(),
            },
            None,
        ),
        (S6_DATA_ONLOAD, "/article-1", _) => (
            ScriptedResponse {
                status: "200 OK",
                extra_headers: String::new(),
                body: "<!DOCTYPE html><html><head><title>Making sure you're not a bot!</title>\
                       <script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script>\
                       <script>window.addEventListener('load', () => location.replace('data:text/html,<html><head><title>CleanData</title></head><body>Clean</body></html>'));</script></head>\
                       <body><h1>Making sure you're not a bot!</h1></body></html>"
                    .to_owned(),
            },
            None,
        ),
        (S6_DATA_PRELOAD, "/article-1", _) => (
            ScriptedResponse {
                status: "200 OK",
                extra_headers: String::new(),
                body: "<!DOCTYPE html><html><head><title>Making sure you're not a bot!</title>\
                       <script src=\"/.within.website/x/cmd/anubis/static/js/main.mjs\"></script>\
                       <script>location.replace('data:text/html,<html><head><title>CleanData</title></head><body>Clean</body></html>');</script></head>\
                       <body><h1>Making sure you're not a bot!</h1></body></html>"
                    .to_owned(),
            },
            None,
        ),
        _ => (
            ScriptedResponse {
                status: "404 Not Found",
                extra_headers: String::new(),
                body: String::new(),
            },
            None,
        ),
    }
    });

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let host_list = WALL_HOSTS
        .iter()
        .map(|h| format!("\"{h}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let extra = format!("wall.domains = [{host_list}]\nwall.refetch_domains = [{host_list}]");
    let (_stops, endpoint, token) =
        start_daemon_with_extra_config(&env, &cache, &proving_ground, &extra);

    let mut client = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Rust)
            .token(&token),
    );
    let resolve: serde_json::Map<String, Value> = RESOLVE_HOSTS
        .iter()
        .map(|h| ((*h).to_owned(), json!(["127.0.0.1"])))
        .collect();
    // Filter lists OFF, and `I1_BLOCKED_EDGE` intentionally omitted from
    // `egress.private_ranges` so the 302 triggers `egress_refused(private_address)`.
    let started = client.call(
        1,
        "run.start",
        &json!({
            "run_id": "wall-refetch-r4-edge-cases",
            "settings": {
                "egress": {
                    "offline": true,
                    "private_ranges": WALL_HOSTS,
                },
                "network": { "resolve": resolve },
                "filter_lists": { "ads": false, "trackers": false, "annoyances": false },
                "timeout": { "challenge_wait": 10_000, "human_pause": 60_000 },
                "session": { "recovery": { "human_pause": false } },
            },
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");
    let page = opened(&client.call(
        2,
        "run.new_page",
        &json!({ "run_id": "wall-refetch-r4-edge-cases" }),
    ));

    let expected_causes = [
        (S6_BLANK, "challenge"),
        (S6_BLOB, "challenge"),
        (S7_STOP, "challenge"),
        (S7_CHUNKED, "challenge"),
        (I1_EGRESS_302, "refetch_failed"),
        (S6_DATA_ONLOAD, "challenge"),
        (S6_DATA_PRELOAD, "challenge"),
    ];

    let mut req_id = 10_i64;
    for (host, _cause) in expected_causes {
        req_id += 1;
        let goto1 = client.call(
            req_id,
            "page.goto",
            &json!({ "page_id": page.page_id, "url": site.url(host, "/article-1") }),
        );
        assert_eq!(
            goto1["result"]["response"]["status"],
            json!(200),
            "{host} goto1 must keep first-served 200: {goto1}"
        );
        assert_eq!(
            site.count(host, "/article-1"),
            2,
            "{host} must send initial fetch + single refetch"
        );

        req_id += 1;
        let eval1 = client.call(
            req_id,
            "page.evaluate",
            &json!({
                "page_id": page.page_id,
                "function": "() => [document.title, location.pathname]",
            }),
        );
        assert!(
            eval1["error"].is_null(),
            "{host} next page.evaluate must not fail (e.g. leaked egress_refused): {eval1}"
        );
        assert_eq!(
            eval1["result"]["value"],
            json!(["Short paywall", "/article-1"]),
            "{host} must restore Short paywall at /article-1: {eval1}"
        );

        req_id += 1;
        let goto2 = client.call(
            req_id,
            "page.goto",
            &json!({ "page_id": page.page_id, "url": site.url(host, "/article-2") }),
        );
        assert_eq!(goto2["result"]["response"]["status"], json!(200), "{goto2}");
        assert_eq!(
            site.count(host, "/article-2"),
            1,
            "{host} /article-2 must NOT refetch once domain is stopped"
        );
    }

    let _ = client.call(
        100,
        "run.finish",
        &json!({ "run_id": "wall-refetch-r4-edge-cases" }),
    );
    drop(client);

    let ladder_entries = ladder_trace_entries(&env, "wall-refetch-r4-edge-cases");
    assert!(
        ladder_entries.is_empty(),
        "refused refetches must never enter Challenge ladder: {ladder_entries:?}"
    );
    let prov = provenance_entries(&env, "wall-refetch-r4-edge-cases");
    for (host, expected_cause) in expected_causes {
        assert!(
            prov.iter().any(|e| {
                e["action"] == json!("refetch_stopped")
                    && e["domain"] == json!(host)
                    && e["cause"] == json!(expected_cause)
            }),
            "expected refetch_stopped({expected_cause}) for {host}: {prov:?}"
        );
        assert!(
            !prov.iter().any(|e| {
                e["action"] == json!("refetched_without_site_data") && e["domain"] == json!(host)
            }),
            "refused {host} must NOT record refetched_without_site_data: {prov:?}"
        );
    }
}
