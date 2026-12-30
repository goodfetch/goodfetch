//! Approval Human pauses for a Client acting for a model, an Integration, and
//! a Recipe run through Collie's executable (issue #1079; ADRs 0006, 0056,
//! 0092 and 0149):
//! - Models (`Surface::Mcp`), Integrations (`Surface::HttpListener`), and
//!   Recipe runs (`tags: ["goodfetch.recipe:…"]`) wait in a `human_pause`
//!   listed in "Needs you" showing the `domains` asked for before importing,
//!   borrowing, saving, deleting, or exporting a login, navigating an unlisted
//!   domain on a bound source, or re-importing during login recovery;
//! - Answering via `needs-you answer` in a pseudo-terminal and via
//!   `human_pause.answer` (`approve`, `add_domain`, `approve_reimport`,
//!   `decline`) continues or ends the action as specified, and records
//!   `session_source_domains_widened` in the Audit log when widening domains;
//! - No agent or non-person surface can answer the pause (`person_required`).
//!
//! Size: end-to-end ADR 0056 approval pause integration tests for models,
//! Integrations, Recipe runs, re-import recovery, PTY prompts, and surface guards.
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "integration tests run a local Chrome, HTTP test site, and concurrent Daemon clients"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::too_many_lines,
    reason = "end-to-end ADR 0056 tests verify model, Integration, and Recipe approval pauses, PTY answers, and Audit records together"
)]

use std::collections::BTreeSet;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use goodfetch_engine::pinned_download::chromium_background_traffic_off;
use goodfetch_protocol::catalog::{Product, Reach};
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::page::pause::HUMAN_PAUSE_ANSWER;
use goodfetch_test_client::{DaemonClient, Hello};
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, Canaries, DaemonEndpoint, Output, Process, RuntimeFile, SecretKind,
    TestEnv, browser_cache, chrome_headless, cli, reported_debugging_port,
};
use serde_json::{Value, json};

use super::{COLLIE, QUIET};
#[cfg(unix)]
use super::{answering, talk};
use crate::daemon::{StopsTheDaemon, runtime_file};
use crate::page::opened;

const LOCALHOST: &str = "127.0.0.1";
const SITE: &str = "site.test";
const OTHER: &str = "other.test";
const THIRD: &str = "third.test";
const AGE_PUBLIC_KEY: &str = "age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kg5sfn9aqmcac8p";

struct TestSite {
    port: u16,
    hits: Arc<Mutex<Vec<(String, String)>>>,
}

impl TestSite {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&hits);
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let recorded = Arc::clone(&recorded);
                std::thread::spawn(move || serve_request(stream, &recorded));
            }
        });
        Self { port, hits }
    }

    fn url(&self, host: &str, path: &str) -> String {
        format!("http://{host}:{}{path}", self.port)
    }

    fn hosts(&self) -> Vec<String> {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .map(|(h, _)| h.clone())
            .collect()
    }
}

fn serve_request(mut stream: TcpStream, recorded: &Mutex<Vec<(String, String)>>) {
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
    let host = text
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("host").then(|| value.trim())
        })
        .unwrap_or_default();
    let host = host.rsplit_once(':').map_or(host, |(h, _)| h).to_owned();
    let cookie = text
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("cookie").then(|| value.trim())
        })
        .unwrap_or_default();
    let path = text.split(' ').nth(1).unwrap_or("/").to_owned();
    recorded.lock().unwrap().push((host.clone(), path.clone()));

    if path == "/account" && !cookie.contains("session=fresh") {
        let _ = write!(
            stream,
            "HTTP/1.1 302 Found\r\nLocation: /login\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return;
    }
    if path == "/set-cookie" {
        let body = format!("<!doctype html><html><body><h1>Cookie on {host}</h1></body></html>");
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nSet-Cookie: sid=live-{host}; Path=/\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        return;
    }
    let body = if path == "/login" {
        "<!doctype html><html><body><form><input type=\"password\" name=\"pw\"></form></body></html>"
            .to_owned()
    } else {
        format!("<!doctype html><html><body><h1>{host}{path}</h1></body></html>")
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

struct RunningChrome {
    process: Process,
    port: u16,
    ws_path: String,
}

impl RunningChrome {
    fn start(env: &TestEnv, cache: &Path, label: &str) -> Self {
        let profile = env.folder().join(label);
        let mut command = env.process_command(chrome_headless(cache));
        command
            .args(chromium_background_traffic_off())
            .args([
                "--headless",
                "--no-first-run",
                "--use-mock-keychain",
                "--password-store=basic",
                "--remote-debugging-port=0",
                "--host-resolver-rules=MAP * 127.0.0.1",
            ])
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("about:blank")
            .stderr(Stdio::null());
        let process = env.spawn(&mut command).unwrap();
        let port = reported_debugging_port(&profile);
        let file = std::fs::read_to_string(profile.join("DevToolsActivePort")).unwrap();
        let ws_path = file.lines().nth(1).unwrap().trim().to_owned();
        Self {
            process,
            port,
            ws_path,
        }
    }

    fn write_active_port(&self, dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("DevToolsActivePort"),
            format!("{}\n{}\n", self.port, self.ws_path),
        )
        .unwrap();
    }

    fn stop(self) {
        self.process.interrupt().unwrap();
        let _ = self.process.child().wait();
    }
}

fn error_code(answer: &Value) -> &str {
    answer["error"]["data"]["code"].as_str().unwrap_or("")
}

fn start_daemon<'a>(
    env: &'a TestEnv,
    cache: &Path,
) -> (StopsTheDaemon<'a>, DaemonEndpoint, String) {
    env.user_configuration(&format!(
        "{QUIET}daemon.idle_timeout = 60000\negress.private_ranges = [\"127.0.0.0/8\"]\n"
    ));
    let stops = StopsTheDaemon::of(env, COLLIE);
    let output = cli(env, COLLIE)
        .env(BROWSERS_PATH_VARIABLE, cache)
        .args(["daemon", "start", "--json"])
        .run()
        .unwrap();
    assert_eq!(output.exit, Some(0), "{}", output.stderr);
    let found = RuntimeFile::read(&runtime_file(env)).unwrap();
    (stops, found.endpoint, found.token)
}

fn wait_for_pause(
    person: &mut DaemonClient,
    pid: &mut i64,
    seen: &BTreeSet<String>,
    action: &str,
) -> Value {
    let start = Instant::now();
    let mut last = Value::Null;
    while start.elapsed() < Duration::from_secs(30) {
        *pid += 1;
        let listed = person.call(*pid, "needs_you.list", &json!({ "kinds": ["human_pause"] }));
        last = listed.clone();
        if let Some(items) = listed["result"]["items"].as_array()
            && let Some(found) = items.iter().find(|it| {
                it["details"]["action"] == json!(action)
                    && it["id"].as_str().is_some_and(|id| !seen.contains(id))
            })
        {
            assert_eq!(found["kind"], json!("human_pause"), "{found}");
            assert_eq!(found["actions"], json!(["human_pause.answer"]), "{found}");
            assert!(
                found["details"]["reason"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty()),
                "pause must include reason: {found}"
            );
            assert!(
                found["details"].get("domains").is_some(),
                "pause must include domains: {found}"
            );
            return found.clone();
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for human_pause ({action}); last list: {last}");
}

fn answer_rpc(
    person: &mut DaemonClient,
    pid: &mut i64,
    seen: &mut BTreeSet<String>,
    action: &str,
    answer: &str,
    note: Option<&str>,
) -> Value {
    let item = wait_for_pause(person, pid, seen, action);
    let id = item["id"].as_str().unwrap().to_owned();
    seen.insert(id.clone());
    *pid += 1;
    let mut params = json!({ "pause": id, "answer": answer });
    if let Some(text) = note {
        params["note"] = json!(text);
    }
    let reply = person.call(*pid, "human_pause.answer", &params);
    assert_eq!(reply["result"]["accepted"], json!(true), "{reply}");
    item
}

fn run_model_flow(endpoint: &DaemonEndpoint, token: &str, profile_path: &str, site: &TestSite) {
    let mut client = DaemonClient::opened(
        endpoint,
        &Hello::needing(Product::Collie)
            .token(token)
            .surface(Surface::Mcp),
    );
    let mut id: i64 = 1;
    let mut ask = |method: &str, params: Value| -> Value {
        id += 1;
        client.call(id, method, &params)
    };

    let started = ask(
        "run.start",
        json!({
            "run_id": "model-1079",
            "settings": {
                "network": { "resolve": { SITE: [LOCALHOST], OTHER: [LOCALHOST], THIRD: [LOCALHOST] } }
            }
        }),
    );
    assert!(started.get("result").is_some(), "{started}");

    // 1. Import Saved identity -> approved via PTY `needs-you answer`.
    let imp = ask(
        "identity.import",
        json!({
            "name": "m-id",
            "source": { "kind": "cookie_header", "header": "tok=v1", "domain": SITE }
        }),
    );
    assert!(imp.get("result").is_some(), "{imp}");

    // 2. Export Saved identity -> shows domains -> approved.
    let exp = ask(
        "identity.export",
        json!({ "name": "m-id", "public_key": AGE_PUBLIC_KEY }),
    );
    assert!(exp.get("result").is_some(), "{exp}");

    // 3. Delete Saved identity -> declined first, then approved.
    let del_no = ask("identity.delete", json!({ "name": "m-id" }));
    assert_eq!(error_code(&del_no), "human_pause_declined", "{del_no}");
    assert_eq!(
        del_no["error"]["data"]["note"],
        json!("keep login"),
        "{del_no}"
    );
    let del_yes = ask("identity.delete", json!({ "name": "m-id" }));
    assert_eq!(del_yes["result"]["deleted"], json!(true), "{del_yes}");

    // 4. Borrow running_browser -> approved -> navigate allowed, unlisted (add_domain), unlisted (declined).
    let borrowed = ask(
        "run.new_session",
        json!({
            "run_id": "model-1079",
            "source": {
                "kind": "running_browser",
                "browser": "chrome",
                "domains": [SITE],
                "path": profile_path,
            }
        }),
    );
    assert!(borrowed.get("result").is_some(), "{borrowed}");
    let borrowed_sid = borrowed["result"]["session_id"].clone();
    let borrowed_page = opened(&ask(
        "session.new_page",
        json!({ "session_id": borrowed_sid }),
    ))
    .page_id
    .0;
    let nav_add = ask(
        "page.goto",
        json!({ "page_id": borrowed_page, "url": site.url(OTHER, "/added") }),
    );
    assert_eq!(
        nav_add["result"]["response"]["status"],
        json!(200),
        "{nav_add}"
    );
    let nav_no = ask(
        "page.goto",
        json!({ "page_id": borrowed_page, "url": site.url(THIRD, "/blocked") }),
    );
    assert_eq!(error_code(&nav_no), "human_pause_declined", "{nav_no}");

    // 5. Save fresh Session with live cookies on SITE, then widen with OTHER.
    let fresh = ask("run.new_session", json!({ "run_id": "model-1079" }));
    let fresh_sid = fresh["result"]["session_id"].clone();
    let fresh_page = opened(&ask("session.new_page", json!({ "session_id": fresh_sid })))
        .page_id
        .0;
    let set1 = ask(
        "page.goto",
        json!({ "page_id": fresh_page, "url": site.url(SITE, "/set-cookie") }),
    );
    assert_eq!(set1["result"]["response"]["status"], json!(200), "{set1}");
    let save1 = ask(
        "session.save_identity",
        json!({ "session_id": fresh_sid, "name": "m-saved" }),
    );
    assert!(save1.get("result").is_some(), "{save1}");

    let set2 = ask(
        "page.goto",
        json!({ "page_id": fresh_page, "url": site.url(OTHER, "/set-cookie") }),
    );
    assert_eq!(set2["result"]["response"]["status"], json!(200), "{set2}");
    let save2 = ask(
        "session.save_identity",
        json!({ "session_id": fresh_sid, "name": "m-saved" }),
    );
    assert!(save2.get("result").is_some(), "{save2}");

    let _ = ask("run.finish", json!({ "run_id": "model-1079" }));
}

fn run_integration_and_recipe_flows(
    endpoint: &DaemonEndpoint,
    token: &str,
    profile_path: &str,
    state_file_path: &str,
) {
    // --- Integration (`Surface::HttpListener`) ---
    let mut integration = DaemonClient::opened(
        endpoint,
        &Hello::needing(Product::Collie)
            .token(token)
            .surface(Surface::HttpListener),
    );
    let mut id: i64 = 1;
    let mut iask = |method: &str, params: Value| -> Value {
        id += 1;
        integration.call(id, method, &params)
    };
    assert!(
        iask("run.start", json!({ "run_id": "integration-1079" }))
            .get("result")
            .is_some()
    );
    assert!(
        iask(
            "identity.import",
            json!({
                "name": "int-id",
                "source": { "kind": "cookie_header", "header": "tok=i1", "domain": SITE }
            })
        )
        .get("result")
        .is_some()
    );
    assert!(
        iask(
            "identity.export",
            json!({ "name": "int-id", "public_key": AGE_PUBLIC_KEY })
        )
        .get("result")
        .is_some()
    );
    assert_eq!(
        iask("identity.delete", json!({ "name": "int-id" }))["result"]["deleted"],
        json!(true)
    );
    assert!(
        iask(
            "run.new_session",
            json!({
                "run_id": "integration-1079",
                "source": {
                    "kind": "running_browser",
                    "browser": "chrome",
                    "domains": [SITE],
                    "path": profile_path,
                }
            })
        )
        .get("result")
        .is_some()
    );
    let isess = iask("run.new_session", json!({ "run_id": "integration-1079" }));
    assert!(
        iask(
            "session.save_identity",
            json!({ "session_id": isess["result"]["session_id"], "name": "int-saved" })
        )
        .get("result")
        .is_some()
    );
    let _ = iask("run.finish", json!({ "run_id": "integration-1079" }));

    // --- Recipe run (`tags: ["goodfetch.recipe:nightly"]`) ---
    let mut recipe = DaemonClient::opened(
        endpoint,
        &Hello::needing(Product::Collie)
            .token(token)
            .surface(Surface::SdkTypescript),
    );
    let mut rid: i64 = 1;
    let mut rask = |method: &str, params: Value| -> Value {
        rid += 1;
        recipe.call(rid, method, &params)
    };
    assert!(
        rask(
            "run.start",
            json!({ "run_id": "recipe-1079", "tags": ["goodfetch.recipe:nightly"] })
        )
        .get("result")
        .is_some()
    );
    assert!(
        rask(
            "run.new_session",
            json!({
                "run_id": "recipe-1079",
                "source": {
                    "kind": "state_file",
                    "path": state_file_path,
                    "domains": [SITE],
                }
            })
        )
        .get("result")
        .is_some()
    );
    assert!(
        rask(
            "run.new_session",
            json!({
                "run_id": "recipe-1079",
                "source": {
                    "kind": "running_browser",
                    "browser": "chrome",
                    "domains": [SITE],
                    "path": profile_path,
                }
            })
        )
        .get("result")
        .is_some()
    );
    let rsess = rask("run.new_session", json!({ "run_id": "recipe-1079" }));
    assert!(
        rask(
            "session.save_identity",
            json!({ "session_id": rsess["result"]["session_id"], "name": "recipe-saved" })
        )
        .get("result")
        .is_some()
    );
    let _ = rask("run.finish", json!({ "run_id": "recipe-1079" }));
}

/// Models, Integrations, and Recipe runs each wait in a `human_pause` listed
/// in "Needs you" showing the `domains` asked for before import, borrow, save,
/// delete, export, or unlisted-domain navigation; `needs-you answer` and
/// `human_pause.answer` approve, add a domain, or decline cleanly, and
/// domain widening is recorded in the Audit log.
///
/// Covers: story:12-93, operation:human_pause.answer, operation:needs_you.list, error:human_pause_declined
#[test]
fn model_integration_and_recipe_approval_pauses_show_domains_and_answer_in_needs_you() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let chrome = RunningChrome::start(&env, &cache, "approval-1079-chrome");
    let site = TestSite::start();

    let watched_profile = env.folder().join("running-browser");
    chrome.write_active_port(&watched_profile);
    let state_file = env.folder().join("recipe-state.json");
    std::fs::write(&state_file, r#"{"cookies":[],"origins":[]}"#).unwrap();

    let (_stops, endpoint, token) = start_daemon(&env, &cache);
    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::Cli),
    );
    let mut pid: i64 = 100;
    let mut seen = BTreeSet::new();

    // --- Part 1: Model flow (with PTY `needs-you answer` for import + add_domain) ---
    let ep1 = endpoint.clone();
    let tok1 = token.clone();
    let prof1 = watched_profile.display().to_string();
    let site_urls_port = site.port;
    let site_for_model = TestSite {
        port: site_urls_port,
        hits: Arc::clone(&site.hits),
    };
    let model_thread = std::thread::spawn(move || {
        run_model_flow(&ep1, &tok1, &prof1, &site_for_model);
    });

    // 1. Model import -> check domains & answer via PTY `needs-you answer` (Approve).
    let imp_item = wait_for_pause(&mut person, &mut pid, &seen, "import_login");
    assert_eq!(imp_item["details"]["domains"], json!([SITE]), "{imp_item}");
    let imp_id = imp_item["id"].as_str().unwrap().to_owned();
    seen.insert(imp_id.clone());
    #[cfg(unix)]
    {
        let mut pty = answering(&env, &[&imp_id, "--daemon"]);
        talk(
            &mut pty,
            &[
                ("Which answer? Its number, or Enter to end:", "1"),
                ("[y/N]", "y"),
            ],
        );
        let ended = pty.finish().unwrap();
        assert_eq!(ended.exit, Some(0), "{}", ended.stripped());
    }
    #[cfg(not(unix))]
    {
        pid += 1;
        let reply = person.call(
            pid,
            "human_pause.answer",
            &json!({ "pause": imp_id, "answer": "approve" }),
        );
        assert_eq!(reply["result"]["accepted"], json!(true), "{reply}");
    }

    // 2. Model export -> shows Saved identity's domains -> approve.
    let exp_item = answer_rpc(
        &mut person,
        &mut pid,
        &mut seen,
        "export_identity",
        "approve",
        None,
    );
    assert_eq!(exp_item["details"]["domains"], json!([SITE]), "{exp_item}");

    // 3a/3b. Model delete -> shows Saved identity's domains -> decline, then approve.
    let del_no = answer_rpc(
        &mut person,
        &mut pid,
        &mut seen,
        "delete_identity",
        "decline",
        Some("keep login"),
    );
    assert_eq!(del_no["details"]["domains"], json!([SITE]), "{del_no}");
    let _ = answer_rpc(
        &mut person,
        &mut pid,
        &mut seen,
        "delete_identity",
        "approve",
        None,
    );

    // 4a. Model borrow -> shows domains -> approve.
    let borrow_item = answer_rpc(
        &mut person,
        &mut pid,
        &mut seen,
        "borrow_login",
        "approve",
        None,
    );
    assert_eq!(
        borrow_item["details"]["domains"],
        json!([SITE]),
        "{borrow_item}"
    );

    // 4b. Unlisted domain OTHER -> mismatched `approve` fails without dropping pause -> PTY `Add domain`.
    let add_item = wait_for_pause(&mut person, &mut pid, &seen, "navigate_unlisted_domain");
    assert_eq!(
        add_item["details"]["target_domain"],
        json!(OTHER),
        "{add_item}"
    );
    assert_eq!(
        add_item["details"]["widens_domains"],
        json!(true),
        "{add_item}"
    );
    let add_id = add_item["id"].as_str().unwrap().to_owned();
    seen.insert(add_id.clone());
    pid += 1;
    let wrong = person.call(
        pid,
        "human_pause.answer",
        &json!({ "pause": add_id, "answer": "approve" }),
    );
    assert!(
        wrong.get("error").is_some(),
        "wrong choice must fail: {wrong}"
    );
    #[cfg(unix)]
    {
        let mut pty = answering(&env, &[&add_id, "--daemon"]);
        talk(
            &mut pty,
            &[("Which answer? Its number, or Enter to end:", "1")],
        );
        pty.expect("widens this Session source's `domains`")
            .unwrap();
        talk(&mut pty, &[("[y/N]", "y")]);
        let ended = pty.finish().unwrap();
        assert_eq!(ended.exit, Some(0), "{}", ended.stripped());
    }
    #[cfg(not(unix))]
    {
        pid += 1;
        let reply = person.call(
            pid,
            "human_pause.answer",
            &json!({ "pause": add_id, "answer": "add_domain" }),
        );
        assert_eq!(reply["result"]["accepted"], json!(true), "{reply}");
    }

    // 4c. Unlisted domain THIRD -> decline.
    let _ = answer_rpc(
        &mut person,
        &mut pid,
        &mut seen,
        "navigate_unlisted_domain",
        "decline",
        Some("blocked"),
    );

    // 5a. First save -> shows live SITE cookie domain -> approve.
    let save1 = answer_rpc(
        &mut person,
        &mut pid,
        &mut seen,
        "save_identity",
        "approve",
        None,
    );
    assert_eq!(save1["details"]["domains"], json!([SITE]), "{save1}");

    // 5b. Second save over `m-saved` adding OTHER -> flags domain widening -> approve.
    let save2 = answer_rpc(
        &mut person,
        &mut pid,
        &mut seen,
        "save_identity",
        "approve",
        None,
    );
    assert_eq!(save2["details"]["widens_domains"], json!(true), "{save2}");
    assert_eq!(save2["details"]["added_domains"], json!([OTHER]), "{save2}");

    model_thread.join().unwrap();
    assert!(
        !site.hosts().iter().any(|h| h == THIRD),
        "declined unlisted domain `{THIRD}` must receive zero requests"
    );

    // --- Part 2 & 3: Integration + Recipe flows ---
    let ep2 = endpoint.clone();
    let tok2 = token.clone();
    let prof2 = watched_profile.display().to_string();
    let sf_path = state_file.display().to_string();
    let other_thread = std::thread::spawn(move || {
        run_integration_and_recipe_flows(&ep2, &tok2, &prof2, &sf_path);
    });

    // Integration: import, export, delete, borrow, save (all showing domains).
    for (action, expect_site_domain) in [
        ("import_login", true),
        ("export_identity", true),
        ("delete_identity", true),
        ("borrow_login", true),
        ("save_identity", false),
    ] {
        let item = answer_rpc(&mut person, &mut pid, &mut seen, action, "approve", None);
        assert_eq!(item["details"]["actor"], json!("http_listener"), "{item}");
        if expect_site_domain {
            assert_eq!(item["details"]["domains"], json!([SITE]), "{item}");
        }
    }

    // Recipe: import, borrow, save (all showing domains).
    for (action, expect_site_domain) in [
        ("import_login", true),
        ("borrow_login", true),
        ("save_identity", false),
    ] {
        let item = answer_rpc(&mut person, &mut pid, &mut seen, action, "approve", None);
        assert!(
            item["details"]["actor"]
                .as_str()
                .is_some_and(|a| a.starts_with("recipe")),
            "expected recipe actor: {item}"
        );
        if expect_site_domain {
            assert_eq!(item["details"]["domains"], json!([SITE]), "{item}");
        }
    }

    other_thread.join().unwrap();

    // Verify Audit log recorded `session_source_domains_widened` for both session and saved_identity.
    pid += 1;
    let audit = person.call(pid, "audit.export", &json!({}));
    let entries = audit["result"]["entries"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e["kind"] == json!("session_source_domains_widened")
                && e["details"]["scope"] == json!("session")),
        "expected session widening audit entry: {entries:#?}"
    );
    assert!(
        entries
            .iter()
            .any(|e| e["kind"] == json!("session_source_domains_widened")
                && e["details"]["scope"] == json!("saved_identity")),
        "expected saved_identity widening audit entry: {entries:#?}"
    );

    chrome.stop();
}

/// When an imported login expires during a model's navigation, Step 2 re-import
/// pauses in "Needs you" (`reimport_login`): declining ends the call with
/// `human_pause_declined`, while `approve_reimport` re-imports fresh cookies
/// and completes the navigation.
///
/// Covers: story:12-93, operation:human_pause.answer, operation:needs_you.list, error:human_pause_declined
#[test]
fn reimport_recovery_waits_for_approval_and_continues_or_declines() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let site = TestSite::start();

    let state_file = env.folder().join("reimport-state.json");
    let write_state = |cookie_val: &str| {
        std::fs::write(
            &state_file,
            json!({
                "cookies": [{
                    "name": "session",
                    "value": cookie_val,
                    "domain": SITE,
                    "path": "/",
                    "expires": 2_000_000_000,
                    "httpOnly": false,
                    "secure": false,
                    "sameSite": "Lax"
                }],
                "origins": []
            })
            .to_string(),
        )
        .unwrap();
    };
    write_state("stale");

    let (_stops, endpoint, token) = start_daemon(&env, &cache);
    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::Cli),
    );
    let mut pid: i64 = 100;
    let mut seen = BTreeSet::new();

    let ep = endpoint.clone();
    let tok = token.clone();
    let sf = state_file.display().to_string();
    let sf_write = state_file.clone();
    let account_url = site.url(SITE, "/account");

    let model_thread = std::thread::spawn(move || {
        let mut model = DaemonClient::opened(
            &ep,
            &Hello::needing(Product::Collie)
                .token(&tok)
                .surface(Surface::Mcp),
        );
        let mut id: i64 = 1;
        let mut ask = |method: &str, params: Value| -> Value {
            id += 1;
            model.call(id, method, &params)
        };
        let started = ask(
            "run.start",
            json!({
                "run_id": "reimport-1079",
                "settings": {
                    "network": { "resolve": { SITE: [LOCALHOST] } },
                    "session": {
                        "page_check": {
                            "login_page": { "kind": "glob", "pattern": "**/login*" }
                        },
                        "recovery": {
                            "agent": false,
                            "human_pause": false
                        }
                    }
                }
            }),
        );
        assert!(started.get("result").is_some(), "{started}");

        // Session 1: stale cookie -> re-import approval declined -> ends with human_pause_declined.
        let s1 = ask(
            "run.new_session",
            json!({
                "run_id": "reimport-1079",
                "source": { "kind": "state_file", "path": sf, "domains": [SITE] }
            }),
        );
        assert!(s1.get("result").is_some(), "{s1}");
        let p1 = opened(&ask(
            "session.new_page",
            json!({ "session_id": s1["result"]["session_id"] }),
        ))
        .page_id
        .0;
        let declined = ask("page.goto", json!({ "page_id": p1, "url": account_url }));
        assert_eq!(error_code(&declined), "human_pause_declined", "{declined}");

        // Refresh state file on disk before Session 2 triggers re-import.
        std::fs::write(
            &sf_write,
            json!({
                "cookies": [{
                    "name": "session",
                    "value": "fresh",
                    "domain": SITE,
                    "path": "/",
                    "expires": 2_000_000_000,
                    "httpOnly": false,
                    "secure": false,
                    "sameSite": "Lax"
                }],
                "origins": []
            })
            .to_string(),
        )
        .unwrap();

        // Session 2: reuse stale session s1's page -> approve_reimport -> succeeds with 200!
        let recovered = ask("page.goto", json!({ "page_id": p1, "url": account_url }));
        assert_eq!(
            recovered["result"]["response"]["status"],
            json!(200),
            "approved re-import must recover login: {recovered}"
        );
        let _ = ask("run.finish", json!({ "run_id": "reimport-1079" }));
    });

    // 1. Initial import approval.
    let _ = answer_rpc(
        &mut person,
        &mut pid,
        &mut seen,
        "import_login",
        "approve",
        None,
    );
    // 2. First re-import pause -> decline.
    let reimp1 = answer_rpc(
        &mut person,
        &mut pid,
        &mut seen,
        "reimport_login",
        "decline",
        Some("not now"),
    );
    assert_eq!(reimp1["details"]["domains"], json!([SITE]), "{reimp1}");
    // 3. Second re-import pause -> approve via PTY `needs-you answer` (`Approve re-import`)!
    let reimp2 = wait_for_pause(&mut person, &mut pid, &seen, "reimport_login");
    assert_eq!(reimp2["details"]["domains"], json!([SITE]), "{reimp2}");
    let reimp2_id = reimp2["id"].as_str().unwrap().to_owned();
    seen.insert(reimp2_id.clone());
    #[cfg(unix)]
    {
        let mut pty = answering(&env, &[&reimp2_id, "--daemon"]);
        talk(
            &mut pty,
            &[
                ("Which answer? Its number, or Enter to end:", "1"),
                ("[y/N]", "y"),
            ],
        );
        let ended = pty.finish().unwrap();
        assert_eq!(ended.exit, Some(0), "{}", ended.stripped());
    }
    #[cfg(not(unix))]
    {
        pid += 1;
        let reply = person.call(
            pid,
            "human_pause.answer",
            &json!({ "pause": reimp2_id, "answer": "approve_reimport" }),
        );
        assert_eq!(reply["result"]["accepted"], json!(true), "{reply}");
    }

    model_thread.join().unwrap();
}

/// No agent or non-person surface can answer a Human pause (`person_required`),
/// `human_pause.answer` stays off every MCP profile, and `needs-you answer --json`
/// is refused with `person_required`.
///
/// Covers: story:12-93, operation:human_pause.answer, error:person_required
#[test]
fn no_agent_surface_can_answer_approval_pause() {
    assert_eq!(HUMAN_PAUSE_ANSWER.reach, Reach::PersonOnly);
    for profile in [
        goodfetch_mcp::profiles::ProfileName::Browser,
        goodfetch_mcp::profiles::ProfileName::Agent,
        goodfetch_mcp::profiles::ProfileName::Run,
        goodfetch_mcp::profiles::ProfileName::Code,
        goodfetch_mcp::profiles::ProfileName::Full,
    ] {
        let tools = goodfetch_mcp::profiles::ResolvedProfile::for_product(Product::Collie, profile)
            .list_tools();
        assert!(
            tools.iter().all(|t| {
                t.name.as_ref() != HUMAN_PAUSE_ANSWER.name && !t.name.contains("human_pause")
            }),
            "human_pause.answer must stay off MCP profile {profile:?}"
        );
    }

    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache);

    for (surface, choice) in [
        (Surface::Mcp, "approve"),
        (Surface::Worker, "add_domain"),
        (Surface::HttpListener, "approve_reimport"),
        (Surface::SdkTypescript, "approve"),
        (Surface::SdkPython, "add_domain"),
        (Surface::Rust, "decline"),
    ] {
        let mut client = DaemonClient::opened(
            &endpoint,
            &Hello::needing(Product::Collie)
                .token(&token)
                .surface(surface),
        );
        let refused = client.call(
            1,
            "human_pause.answer",
            &json!({ "pause": "approval-999", "answer": choice }),
        );
        assert_eq!(
            error_code(&refused),
            "person_required",
            "surface {surface:?} with {choice} must be refused: {refused}"
        );
    }

    let json_refused = cli(&env, COLLIE)
        .args(["needs-you", "answer", "--json"])
        .run()
        .unwrap();
    assert_ne!(json_refused.exit, Some(0));
    let parsed: Value = serde_json::from_str(&json_refused.stdout).unwrap();
    assert_eq!(
        parsed["error"]["code"],
        json!("person_required"),
        "{parsed}"
    );
}

fn send_rpc(client: &mut DaemonClient, id: i64, method: &str, params: &Value) {
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    }));
}

fn recv_reply_for(client: &mut DaemonClient, id: i64) -> Value {
    let target = json!(id);
    loop {
        let message = client.next().expect("engine closed before replying");
        if message.get("method").is_none() && message.get("id") == Some(&target) {
            return message;
        }
    }
}

fn wait_for_no_pending_pauses(person: &mut DaemonClient, pid: &mut i64) {
    let start = Instant::now();
    let mut last = Value::Null;
    while start.elapsed() < Duration::from_secs(10) {
        *pid += 1;
        let listed = person.call(*pid, "needs_you.list", &json!({ "kinds": ["human_pause"] }));
        last = listed.clone();
        if listed["result"]["items"]
            .as_array()
            .is_some_and(Vec::is_empty)
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for pending human_pause items to clear; last: {last}");
}

/// Spec #4875 / ticket #4939 (ADRs 0056 and 0092): on one shared `sdk_typescript`
/// Connection, an adapter login import pauses with the actual `operation`,
/// `actor`, and domain scope; forged arguments/styles cannot answer for the
/// person; decline and `$/cancel` leave existing Saved identities unchanged with
/// zero Secret resolution, zero external HTTP requests, and canary-free errors;
/// while authorized completion and concurrent direct program calls succeed.
///
/// Covers: story:12-93, operation:identity.import, operation:run.new_session, operation:human_pause.answer, operation:needs_you.list, error:human_pause_declined, error:person_required, error:call_cancelled, error:setting_locked
#[test]
fn shared_sdk_connection_keeps_login_approval_separate_from_adapter_requests() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let site = TestSite::start();
    let mut canaries = Canaries::new(env.seed());
    let cookie_canary = canaries.plant(SecretKind::SessionCookie).value().to_owned();
    let (_stops, endpoint, token) = start_daemon(&env, &cache);

    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::Cli),
    );
    let mut shared = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::SdkTypescript),
    );
    let mut pid: i64 = 1000;
    let mut seen = BTreeSet::new();
    let mut transcript = Vec::new();
    let tool_meta = json!({ "raw": true, "form": "tool", "acting_for_model": true });

    // Seed baseline Saved identity `acct` via direct program call (no approval pause).
    let baseline = shared.call(
        1,
        "identity.import",
        &json!({
            "name": "acct",
            "source": { "kind": "cookie_header", "header": "orig=v1", "domain": "orig.test" }
        }),
    );
    assert!(baseline.get("result").is_some(), "{baseline}");
    let baseline_updated_at = baseline["result"]["updated_at"].clone();
    assert!(baseline_updated_at.is_string(), "{baseline}");

    // 1. Model-supplied proxy binding override on `identity.import` is refused
    //    immediately with `setting_locked` before any approval pause.
    for (idx, field, val, expected_key) in [
        (
            2,
            "proxy_server",
            json!("http://evil.test:8080"),
            "proxy.server",
        ),
        (3, "proxy_country", json!("US"), "proxy.country"),
        (4, "proxy_kind", json!("residential"), "proxy.kind"),
    ] {
        let mut params = json!({
            "_meta": tool_meta,
            "name": "acct",
            "source": { "kind": "cookie_header", "header": "a=1", "domain": SITE },
        });
        params[field] = val;
        let refused = shared.call(idx, "identity.import", &params);
        assert_eq!(error_code(&refused), "setting_locked", "{refused}");
        assert_eq!(
            refused["error"]["data"]["key"],
            json!(expected_key),
            "{refused}"
        );
    }

    // 2. Forged model argument (`approved: true`) is rejected as invalid params.
    let forged_arg = shared.call(
        5,
        "identity.import",
        &json!({
            "_meta": tool_meta,
            "name": "acct",
            "approved": true,
            "source": { "kind": "cookie_header", "header": "a=1", "domain": SITE },
        }),
    );
    assert_eq!(forged_arg["error"]["code"], json!(-32602), "{forged_arg}");

    // 3. Adapter requests `identity.import` overwriting `acct` from an uploaded
    //    plaintext `storageState` with `domains` omitted: approval flow shows
    //    actual `operation`, `actor`, extracted `domains`, and `widens_domains`.
    let uploaded_state = json!({
        "cookies": [{
            "name": "session",
            "value": cookie_canary,
            "domain": format!(".sub.{SITE}"),
            "path": "/",
            "httpOnly": true,
            "secure": false
        }],
        "origins": [{
            "origin": format!("https://app.{OTHER}"),
            "localStorage": [{ "name": "tok", "value": cookie_canary }]
        }]
    })
    .to_string();
    send_rpc(
        &mut shared,
        10,
        "identity.import",
        &json!({
            "_meta": tool_meta,
            "name": "acct",
            "source": { "kind": "state_file", "upload": uploaded_state }
        }),
    );
    let pause1 = wait_for_pause(&mut person, &mut pid, &seen, "import_login");
    let pause1_id = pause1["id"].as_str().unwrap().to_owned();
    seen.insert(pause1_id.clone());
    assert_eq!(
        pause1["details"]["operation"],
        json!("identity.import"),
        "{pause1}"
    );
    assert_eq!(
        pause1["details"]["actor"],
        json!("model (sdk_typescript)"),
        "{pause1}"
    );
    assert_eq!(
        pause1["details"]["domains"],
        json!([OTHER, SITE]),
        "{pause1}"
    );
    assert_eq!(pause1["details"]["widens_domains"], json!(true), "{pause1}");
    assert_eq!(
        pause1["details"]["added_domains"],
        json!([OTHER, SITE]),
        "{pause1}"
    );
    transcript.extend_from_slice(pause1.to_string().as_bytes());

    // Neither the shared SDK Connection (with any forged style) nor a local
    // `cli` Connection carrying `acting_for_model: true` can answer the pause.
    for (idx, meta) in [
        (11, None),
        (12, Some(json!({ "raw": true, "form": "cli" }))),
        (
            13,
            Some(json!({ "raw": true, "form": "cli", "acting_for_model": true })),
        ),
    ] {
        let mut answer_params = json!({ "pause": pause1_id, "answer": "approve" });
        if let Some(m) = meta {
            answer_params["_meta"] = m;
        }
        send_rpc(&mut shared, idx, "human_pause.answer", &answer_params);
        let refused = recv_reply_for(&mut shared, idx);
        assert_eq!(error_code(&refused), "person_required", "{refused}");
    }
    pid += 1;
    let person_as_model_answer = person.call(
        pid,
        "human_pause.answer",
        &json!({
            "_meta": { "raw": true, "form": "cli", "acting_for_model": true },
            "pause": pause1_id,
            "answer": "approve",
        }),
    );
    assert_eq!(
        error_code(&person_as_model_answer),
        "person_required",
        "{person_as_model_answer}"
    );
    pid += 1;
    let person_as_model_legacy = person.call(
        pid,
        "needs_you.answer_approval",
        &json!({
            "_meta": { "raw": true, "form": "cli", "acting_for_model": true },
            "id": pause1_id,
            "approve": true,
        }),
    );
    assert_eq!(
        error_code(&person_as_model_legacy),
        "person_required",
        "{person_as_model_legacy}"
    );

    // Authorized person declines -> adapter receives `human_pause_declined` and
    // `acct` remains unchanged.
    pid += 1;
    let decline_ack = person.call(
        pid,
        "human_pause.answer",
        &json!({ "pause": pause1_id, "answer": "decline", "note": "keep existing acct" }),
    );
    assert_eq!(
        decline_ack["result"]["accepted"],
        json!(true),
        "{decline_ack}"
    );
    let declined = recv_reply_for(&mut shared, 10);
    assert_eq!(error_code(&declined), "human_pause_declined", "{declined}");
    assert_eq!(
        declined["error"]["data"]["note"],
        json!("keep existing acct"),
        "{declined}"
    );
    transcript.extend_from_slice(declined.to_string().as_bytes());

    let listed_after_decline = shared.call(14, "identity.list", &json!({}));
    let acct_after_decline = listed_after_decline["result"]["identities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "acct")
        .expect("acct must remain present");
    assert_eq!(acct_after_decline["domains"], json!(["orig.test"]));
    assert_eq!(acct_after_decline["updated_at"], baseline_updated_at);

    // 4. Encrypted `session_export` with unset Secret reference `env:MUST_NOT_RESOLVE_4939`:
    //    pauses without resolving the Secret; while paused, an independent direct
    //    program call on the SAME shared Connection succeeds immediately; then
    //    `$/cancel` cancels the waiting approval cleanly (`call_cancelled`,
    //    `by: "client"`), clears `needs_you.list`, and leaves `acct` unchanged.
    send_rpc(
        &mut shared,
        20,
        "identity.import",
        &json!({
            "_meta": tool_meta,
            "name": "acct",
            "source": {
                "kind": "state_file",
                "upload": "-----BEGIN AGE ENCRYPTED FILE-----\nYWJj\n-----END AGE ENCRYPTED FILE-----\n",
                "format": "session_export",
                "key": "env:MUST_NOT_RESOLVE_4939",
                "domains": [SITE]
            }
        }),
    );
    let pause2 = wait_for_pause(&mut person, &mut pid, &seen, "import_login");
    let pause2_id = pause2["id"].as_str().unwrap().to_owned();
    seen.insert(pause2_id);
    assert_eq!(
        pause2["details"]["operation"],
        json!("identity.import"),
        "{pause2}"
    );
    assert_eq!(pause2["details"]["domains"], json!([SITE]), "{pause2}");

    // Independent direct program call on the SAME shared Connection succeeds
    // while the adapter import waits for approval.
    send_rpc(
        &mut shared,
        21,
        "identity.import",
        &json!({
            "name": "direct-concurrent",
            "source": { "kind": "cookie_header", "header": "prog=ok", "domain": OTHER }
        }),
    );
    let direct_ok = recv_reply_for(&mut shared, 21);
    assert!(direct_ok.get("result").is_some(), "{direct_ok}");

    // Cancel the waiting adapter import via `$/cancel`.
    shared.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/cancel",
        "params": { "id": 20 }
    }));
    let cancelled = recv_reply_for(&mut shared, 20);
    assert_eq!(error_code(&cancelled), "call_cancelled", "{cancelled}");
    assert_eq!(
        cancelled["error"]["data"]["by"],
        json!("client"),
        "{cancelled}"
    );
    assert!(
        cancelled["error"]["data"].get("closed").is_none(),
        "{cancelled}"
    );
    wait_for_no_pending_pauses(&mut person, &mut pid);

    let listed_after_cancel = shared.call(22, "identity.list", &json!({}));
    let acct_after_cancel = listed_after_cancel["result"]["identities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "acct")
        .expect("acct must remain unchanged after cancel");
    assert_eq!(acct_after_cancel["domains"], json!(["orig.test"]));
    assert_eq!(acct_after_cancel["updated_at"], baseline_updated_at);

    // 5a. `run.new_session` with a loopback `cdp_url` pointing at our local
    //     HTTP counter and an unset Secret header is refused with
    //     `cdp_url_not_allowed`, zero HTTP hits, and zero Secret resolution.
    let started = shared.call(30, "run.start", &json!({ "run_id": "adapter-login-4939" }));
    assert!(started.get("result").is_some(), "{started}");
    let cdp_source = json!({
        "kind": "cdp_url",
        "url": format!("http://127.0.0.1:{}/json/version", site.port),
        "headers": { "Authorization": "env:MUST_NOT_RESOLVE_CDP_4939" },
        "domains": [SITE]
    });
    let cdp_refused = shared.call(
        31,
        "run.new_session",
        &json!({ "_meta": tool_meta, "run_id": "adapter-login-4939", "source": cdp_source }),
    );
    assert_eq!(
        error_code(&cdp_refused),
        "cdp_url_not_allowed",
        "{cdp_refused}"
    );
    assert!(
        site.hosts().is_empty(),
        "refused cdp_url must make zero external requests: {:?}",
        site.hosts()
    );

    // 5b. `run.new_session` with an encrypted `state_file` (`key: env:MUST_NOT_RESOLVE_SESSION_4939`)
    //     pauses with `operation: "run.new_session"` and `domains: [SITE]`;
    //     decline and `$/cancel` both succeed with zero Secret resolution and
    //     zero external requests.
    let session_source = json!({
        "kind": "state_file",
        "upload": "-----BEGIN AGE ENCRYPTED FILE-----\nYWJj\n-----END AGE ENCRYPTED FILE-----\n",
        "format": "session_export",
        "key": "env:MUST_NOT_RESOLVE_SESSION_4939",
        "domains": [SITE]
    });
    send_rpc(
        &mut shared,
        32,
        "run.new_session",
        &json!({ "_meta": tool_meta, "run_id": "adapter-login-4939", "source": session_source }),
    );
    let pause3 = wait_for_pause(&mut person, &mut pid, &seen, "import_login");
    let pause3_id = pause3["id"].as_str().unwrap().to_owned();
    seen.insert(pause3_id.clone());
    assert_eq!(
        pause3["details"]["operation"],
        json!("run.new_session"),
        "{pause3}"
    );
    assert_eq!(pause3["details"]["domains"], json!([SITE]), "{pause3}");
    pid += 1;
    let _ = person.call(
        pid,
        "human_pause.answer",
        &json!({ "pause": pause3_id, "answer": "decline", "note": "no session import" }),
    );
    let session_declined = recv_reply_for(&mut shared, 32);
    assert_eq!(
        error_code(&session_declined),
        "human_pause_declined",
        "{session_declined}"
    );

    send_rpc(
        &mut shared,
        33,
        "run.new_session",
        &json!({ "_meta": tool_meta, "run_id": "adapter-login-4939", "source": session_source }),
    );
    let pause3b = wait_for_pause(&mut person, &mut pid, &seen, "import_login");
    seen.insert(pause3b["id"].as_str().unwrap().to_owned());
    assert_eq!(
        pause3b["details"]["operation"],
        json!("run.new_session"),
        "{pause3b}"
    );
    shared.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/cancel",
        "params": { "id": 33 }
    }));
    let session_cancelled = recv_reply_for(&mut shared, 33);
    assert_eq!(
        error_code(&session_cancelled),
        "call_cancelled",
        "{session_cancelled}"
    );
    wait_for_no_pending_pauses(&mut person, &mut pid);
    assert!(
        site.hosts().is_empty(),
        "declined/cancelled session import must make zero external requests: {:?}",
        site.hosts()
    );

    // 6. Contrast authorized person approval completing the adapter import.
    send_rpc(
        &mut shared,
        40,
        "identity.import",
        &json!({
            "_meta": tool_meta,
            "name": "adapter-approved",
            "source": { "kind": "cookie_header", "header": "ok=approved", "domain": SITE }
        }),
    );
    let pause4 = wait_for_pause(&mut person, &mut pid, &seen, "import_login");
    let pause4_id = pause4["id"].as_str().unwrap().to_owned();
    seen.insert(pause4_id.clone());
    assert_eq!(
        pause4["details"]["operation"],
        json!("identity.import"),
        "{pause4}"
    );
    assert_eq!(pause4["details"]["domains"], json!([SITE]), "{pause4}");
    pid += 1;
    let approve_ack = person.call(
        pid,
        "human_pause.answer",
        &json!({ "pause": pause4_id, "answer": "approve" }),
    );
    assert_eq!(
        approve_ack["result"]["accepted"],
        json!(true),
        "{approve_ack}"
    );
    let approved = recv_reply_for(&mut shared, 40);
    assert_eq!(
        approved["result"]["name"],
        json!("adapter-approved"),
        "{approved}"
    );
    assert_eq!(approved["result"]["domains"], json!([SITE]), "{approved}");

    let _ = shared.call(41, "run.finish", &json!({ "run_id": "adapter-login-4939" }));

    let leaks = canaries
        .leaks(&[Output::Read {
            name: "model_and_approval_transcript",
            bytes: &transcript,
        }])
        .unwrap();
    assert!(
        leaks.is_empty(),
        "cookie canary leaked into approval/denial output: {leaks:?}"
    );
}

/// Regression tests for #4939 (B1 & B2):
/// - Whitespace-padded `cookie_header.domain` (`" evil.test "`, `"\tevil.test\n"`)
///   and `state_file.domains` (`[" sub.evil.test "]`) are rejected with
///   `setting_invalid` before any approval pause or identity mutation, while a
///   valid leading-dot subdomain normalizes and flags `widens_domains`.
/// - Malformed uploaded or disk-`path` `storageState` / `cdp_cookies` JSON
///   errors never echo raw string values / disk secrets back into tool replies.
///
/// Covers: story:12-93, operation:identity.import, operation:human_pause.answer, operation:needs_you.list, error:setting_invalid, error:human_pause_declined
#[test]
fn adapter_login_import_rejects_padded_domains_and_redacts_malformed_json_secrets() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let mut canaries = Canaries::new(env.seed());
    let storage_canary = canaries.plant(SecretKind::SessionCookie).value().to_owned();
    let cdp_canary = canaries.plant(SecretKind::SessionCookie).value().to_owned();
    let disk_canary = canaries.plant(SecretKind::SessionCookie).value().to_owned();
    let (_stops, endpoint, token) = start_daemon(&env, &cache);

    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::Cli),
    );
    let mut shared = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::SdkTypescript),
    );
    let mut pid: i64 = 2000;
    let mut seen = BTreeSet::new();
    let mut transcript = Vec::new();
    let tool_meta = json!({ "raw": true, "form": "tool", "acting_for_model": true });

    let baseline = shared.call(
        1,
        "identity.import",
        &json!({
            "name": "acct",
            "source": { "kind": "cookie_header", "header": "orig=v1", "domain": "orig.test" }
        }),
    );
    assert!(baseline.get("result").is_some(), "{baseline}");
    let baseline_updated_at = baseline["result"]["updated_at"].clone();

    // B1: Whitespace-padded domains are rejected before approval.
    for (idx, source) in [
        (
            2,
            json!({ "kind": "cookie_header", "header": "k=v", "domain": " evil.test " }),
        ),
        (
            3,
            json!({ "kind": "cookie_header", "header": "k=v", "domain": "\tevil.test\n" }),
        ),
        (
            4,
            json!({
                "kind": "state_file",
                "upload": r#"{"cookies":[{"name":"k","value":"v","domain":"sub.evil.test","path":"/"}],"origins":[]}"#,
                "domains": [" sub.evil.test "]
            }),
        ),
    ] {
        let refused = shared.call(
            idx,
            "identity.import",
            &json!({ "_meta": tool_meta, "name": "acct", "source": source }),
        );
        assert_eq!(
            error_code(&refused),
            "setting_invalid",
            "padded source must fail closed with setting_invalid: {refused}"
        );
    }
    wait_for_no_pending_pauses(&mut person, &mut pid);

    // Positive control: a valid leading-dot subdomain normalizes to `evil.test`
    // and flags `widens_domains` + `added_domains` in `needs_you.list`.
    send_rpc(
        &mut shared,
        5,
        "identity.import",
        &json!({
            "_meta": tool_meta,
            "name": "acct",
            "source": { "kind": "cookie_header", "header": "k=v", "domain": ".Sub.Evil.Test" }
        }),
    );
    let widen_pause = wait_for_pause(&mut person, &mut pid, &seen, "import_login");
    let widen_id = widen_pause["id"].as_str().unwrap().to_owned();
    seen.insert(widen_id.clone());
    assert_eq!(
        widen_pause["details"]["domains"],
        json!(["evil.test"]),
        "{widen_pause}"
    );
    assert_eq!(
        widen_pause["details"]["widens_domains"],
        json!(true),
        "{widen_pause}"
    );
    assert_eq!(
        widen_pause["details"]["added_domains"],
        json!(["evil.test"]),
        "{widen_pause}"
    );
    assert!(
        widen_pause["details"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("widens domains with: evil.test")),
        "{widen_pause}"
    );
    pid += 1;
    let _ = person.call(
        pid,
        "human_pause.answer",
        &json!({ "pause": widen_id, "answer": "decline" }),
    );
    let widen_declined = recv_reply_for(&mut shared, 5);
    assert_eq!(
        error_code(&widen_declined),
        "human_pause_declined",
        "{widen_declined}"
    );

    // B2: Malformed uploaded `storageState`, uploaded `cdp_cookies`, and disk
    // `state_file` paths never echo raw string values / disk secrets on error.
    let disk_state_path = env.folder().join("malformed-disk-state.json");
    std::fs::write(
        &disk_state_path,
        format!(r#"{{"cookies": "auth={disk_canary}"}}"#),
    )
    .unwrap();

    for (idx, source) in [
        (
            10,
            json!({
                "kind": "state_file",
                "upload": format!(r#"{{"cookies": "sid={storage_canary}"}}"#)
            }),
        ),
        (
            11,
            json!({
                "kind": "state_file",
                "upload": format!(r#"["sid={cdp_canary}"]"#)
            }),
        ),
        (
            12,
            json!({
                "kind": "state_file",
                "path": disk_state_path.display().to_string()
            }),
        ),
    ] {
        send_rpc(
            &mut shared,
            idx,
            "identity.import",
            &json!({ "_meta": tool_meta, "name": "acct", "source": source }),
        );
        let pause = wait_for_pause(&mut person, &mut pid, &seen, "import_login");
        let pause_id = pause["id"].as_str().unwrap().to_owned();
        seen.insert(pause_id.clone());
        pid += 1;
        let ack = person.call(
            pid,
            "human_pause.answer",
            &json!({ "pause": pause_id, "answer": "approve" }),
        );
        assert_eq!(ack["result"]["accepted"], json!(true), "{ack}");
        let err_reply = recv_reply_for(&mut shared, idx);
        assert_eq!(err_reply["error"]["code"], json!(-32602), "{err_reply}");
        transcript.extend_from_slice(err_reply.to_string().as_bytes());
    }

    let leaks = canaries
        .leaks(&[Output::Read {
            name: "malformed_state_import_errors",
            bytes: &transcript,
        }])
        .unwrap();
    assert!(
        leaks.is_empty(),
        "raw secret leaked from malformed state_file error: {leaks:?}"
    );

    let listed = shared.call(20, "identity.list", &json!({}));
    let acct = listed["result"]["identities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "acct")
        .expect("acct must remain unchanged");
    assert_eq!(acct["domains"], json!(["orig.test"]));
    assert_eq!(acct["updated_at"], baseline_updated_at);
}

/// Regression test for #4939 (B3): stopping a Run (`run.stop`) while an adapter
/// call waits on a Run-scoped login approval (`run.new_session`) immediately
/// cancels the waiting call with `call_cancelled` (`closed: "run"`) and removes
/// the pause from `needs_you.list` without leaving an orphaned pause behind.
///
/// Covers: story:12-93, operation:run.new_session, operation:run.stop, operation:needs_you.list, error:call_cancelled
#[test]
fn run_stop_cancels_pending_run_scoped_login_approval_and_clears_needs_you() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache);

    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::Cli),
    );
    let mut shared = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::SdkTypescript),
    );
    let mut pid: i64 = 3000;
    let mut seen = BTreeSet::new();
    let tool_meta = json!({ "raw": true, "form": "tool", "acting_for_model": true });

    let run_id = "stop-during-approval-4939";
    let started = shared.call(1, "run.start", &json!({ "run_id": run_id }));
    assert!(started.get("result").is_some(), "{started}");

    send_rpc(
        &mut shared,
        2,
        "run.new_session",
        &json!({
            "_meta": tool_meta,
            "run_id": run_id,
            "source": { "kind": "cookie_header", "header": "k=v", "domain": SITE }
        }),
    );
    let pause = wait_for_pause(&mut person, &mut pid, &seen, "import_login");
    let pause_id = pause["id"].as_str().unwrap().to_owned();
    seen.insert(pause_id.clone());
    assert_eq!(pause["run"], json!(run_id), "{pause}");
    assert_eq!(
        pause["details"]["operation"],
        json!("run.new_session"),
        "{pause}"
    );

    // Host stops the Run without sending `$/cancel` or answering the pause.
    let mut host = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::SdkTypescript),
    );
    let stopped = host.call(3, "run.stop", &json!({ "run_id": run_id }));
    assert!(
        stopped.get("result").is_some(),
        "run.stop must succeed cleanly: {stopped}"
    );

    // The pause clears from `needs_you.list` immediately and the waiting
    // `run.new_session` call unblocks with `call_cancelled` (`closed: "run"`).
    wait_for_no_pending_pauses(&mut person, &mut pid);
    let session_reply = recv_reply_for(&mut shared, 2);
    assert_eq!(
        error_code(&session_reply),
        "call_cancelled",
        "waiting run.new_session must unblock on run.stop: {session_reply}"
    );
    assert_eq!(
        session_reply["error"]["data"]["closed"],
        json!("run"),
        "{session_reply}"
    );

    // Answering the stale pause ID is refused (no zombie pause left behind).
    pid += 1;
    let stale_answer = person.call(
        pid,
        "human_pause.answer",
        &json!({ "pause": pause_id, "answer": "approve" }),
    );
    assert!(
        stale_answer.get("error").is_some(),
        "stopped Run's approval pause must not accept late answers: {stale_answer}"
    );
}

/// Regression test for #4939 (B3-1): closing a Session (`session.close`) while
/// an adapter `session.save_identity` or `reimport_source` recovery call waits
/// for approval immediately clears `needs_you.list`, unblocks the paused call
/// with `call_cancelled` (`closed: "session"`) rather than
/// `session_persistence_failed`, and refuses late `human_pause.answer`.
///
/// Covers: story:12-93, operation:session.save_identity, operation:session.close, operation:human_pause.answer, operation:needs_you.list, error:call_cancelled
#[test]
fn session_close_cancels_pending_session_scoped_login_approvals_and_clears_needs_you() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let site = TestSite::start();
    let (_stops, endpoint, token) = start_daemon(&env, &cache);

    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::Cli),
    );
    let mut shared = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::SdkTypescript),
    );
    let mut host = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::SdkTypescript),
    );
    let mut pid: i64 = 4000;
    let mut seen = BTreeSet::new();
    let tool_meta = json!({ "raw": true, "form": "tool", "acting_for_model": true });

    let run_id = "session-close-during-approval-4939";
    let started = shared.call(
        1,
        "run.start",
        &json!({
            "run_id": run_id,
            "settings": {
                "network": { "resolve": { SITE: [LOCALHOST] } },
                "session": {
                    "page_check": {
                        "login_page": { "kind": "glob", "pattern": "**/login*" }
                    },
                    "recovery": {
                        "agent": false,
                        "human_pause": false
                    }
                }
            }
        }),
    );
    assert!(started.get("result").is_some(), "{started}");

    // Part 1: adapter `session.save_identity` paused -> `session.close`.
    let s1 = shared.call(2, "run.new_session", &json!({ "run_id": run_id }));
    let sid1 = s1["result"]["session_id"].as_str().unwrap().to_owned();
    let p1 = opened(&shared.call(3, "session.new_page", &json!({ "session_id": sid1 })))
        .page_id
        .0;
    let set_cookie = shared.call(
        4,
        "page.goto",
        &json!({ "page_id": p1, "url": site.url(SITE, "/set-cookie") }),
    );
    assert_eq!(
        set_cookie["result"]["response"]["status"],
        json!(200),
        "{set_cookie}"
    );

    send_rpc(
        &mut shared,
        5,
        "session.save_identity",
        &json!({
            "_meta": tool_meta,
            "session_id": sid1,
            "name": "closed-during-save-4939"
        }),
    );
    let save_pause = wait_for_pause(&mut person, &mut pid, &seen, "save_identity");
    let save_pause_id = save_pause["id"].as_str().unwrap().to_owned();
    seen.insert(save_pause_id.clone());

    let closed1 = host.call(100, "session.close", &json!({ "session_id": sid1 }));
    assert!(closed1.get("result").is_some(), "{closed1}");

    wait_for_no_pending_pauses(&mut person, &mut pid);
    let save_reply = recv_reply_for(&mut shared, 5);
    assert_eq!(
        error_code(&save_reply),
        "call_cancelled",
        "session.close must cancel paused save_identity (never session_persistence_failed): {save_reply}"
    );
    assert_eq!(
        save_reply["error"]["data"]["closed"],
        json!("session"),
        "{save_reply}"
    );

    pid += 1;
    let late_save_answer = person.call(
        pid,
        "human_pause.answer",
        &json!({ "pause": save_pause_id, "answer": "approve" }),
    );
    assert!(
        late_save_answer.get("error").is_some(),
        "closed Session's save_identity pause must reject late answers: {late_save_answer}"
    );
    let identities = shared.call(6, "identity.list", &json!({}));
    assert!(
        identities["result"]["identities"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["name"] != json!("closed-during-save-4939")),
        "cancelled save_identity must not persist a Saved identity: {identities}"
    );

    // Part 2: adapter `reimport_source` recovery paused -> `session.close`.
    let state_file = env.folder().join("reimport-close-4939.json");
    std::fs::write(
        &state_file,
        json!({
            "cookies": [{
                "name": "session",
                "value": "stale",
                "domain": SITE,
                "path": "/",
                "expires": 2_000_000_000,
                "httpOnly": false,
                "secure": false,
                "sameSite": "Lax"
            }],
            "origins": []
        })
        .to_string(),
    )
    .unwrap();
    let s2 = shared.call(
        7,
        "run.new_session",
        &json!({
            "run_id": run_id,
            "source": {
                "kind": "state_file",
                "path": state_file.display().to_string(),
                "domains": [SITE]
            }
        }),
    );
    assert!(s2.get("result").is_some(), "{s2}");
    let sid2 = s2["result"]["session_id"].as_str().unwrap().to_owned();
    let p2 = opened(&shared.call(8, "session.new_page", &json!({ "session_id": sid2 })))
        .page_id
        .0;

    send_rpc(
        &mut shared,
        9,
        "page.goto",
        &json!({
            "_meta": tool_meta,
            "page_id": p2,
            "url": site.url(SITE, "/account")
        }),
    );
    let reimp_pause = wait_for_pause(&mut person, &mut pid, &seen, "reimport_login");
    let reimp_pause_id = reimp_pause["id"].as_str().unwrap().to_owned();
    seen.insert(reimp_pause_id.clone());

    let closed2 = host.call(101, "session.close", &json!({ "session_id": sid2 }));
    assert!(closed2.get("result").is_some(), "{closed2}");

    wait_for_no_pending_pauses(&mut person, &mut pid);
    let goto_reply = recv_reply_for(&mut shared, 9);
    assert_eq!(
        error_code(&goto_reply),
        "call_cancelled",
        "session.close must cancel paused reimport_source: {goto_reply}"
    );
    assert_eq!(
        goto_reply["error"]["data"]["closed"],
        json!("session"),
        "{goto_reply}"
    );

    pid += 1;
    let late_reimp_answer = person.call(
        pid,
        "human_pause.answer",
        &json!({ "pause": reimp_pause_id, "answer": "approve_reimport" }),
    );
    assert!(
        late_reimp_answer.get("error").is_some(),
        "closed Session's reimport pause must reject late answers: {late_reimp_answer}"
    );

    let _ = shared.call(10, "run.finish", &json!({ "run_id": run_id }));
}

/// Regression test for #4939 (B3-3): when a person CLI stops the Daemon
/// (`daemon.stop`) while both a raw adapter call (`_meta.raw: true`) and a
/// generated call (`Surface::Mcp`) wait in `wait_for_approval`, both receive
/// `call_cancelled` preserving `Closing::error()` (`closed: "connection"`,
/// `by: "person"`, and a non-empty `person`).
///
/// Covers: story:12-93, operation:identity.import, operation:daemon.stop, operation:needs_you.list, error:call_cancelled
#[test]
fn daemon_stop_cancels_pending_approvals_with_person_connection_closed() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache);

    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::Cli),
    );
    let mut adapter = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::SdkTypescript),
    );
    let mut mcp = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::Mcp),
    );
    let mut pid: i64 = 5000;
    let mut seen = BTreeSet::new();

    // 1. Raw adapter call (`RawCall::recorded` path).
    send_rpc(
        &mut adapter,
        1,
        "identity.import",
        &json!({
            "_meta": { "raw": true, "form": "tool", "acting_for_model": true },
            "name": "stop-raw-4939",
            "source": { "kind": "cookie_header", "header": "a=1", "domain": SITE }
        }),
    );
    let pause_raw = wait_for_pause(&mut person, &mut pid, &seen, "import_login");
    seen.insert(pause_raw["id"].as_str().unwrap().to_owned());

    // 2. Generated call (`Dispatched::into_line` path).
    send_rpc(
        &mut mcp,
        2,
        "identity.import",
        &json!({
            "name": "stop-gen-4939",
            "source": { "kind": "cookie_header", "header": "b=2", "domain": OTHER }
        }),
    );
    let pause_gen = wait_for_pause(&mut person, &mut pid, &seen, "import_login");
    seen.insert(pause_gen["id"].as_str().unwrap().to_owned());

    // Person CLI stops the Daemon.
    pid += 1;
    let stopped = person.call(pid, "daemon.stop", &json!({}));
    assert!(
        stopped.get("result").is_some(),
        "daemon.stop must succeed cleanly: {stopped}"
    );

    let assert_person_connection_cancelled = |label: &str, reply: Value| {
        assert_eq!(
            error_code(&reply),
            "call_cancelled",
            "{label} must return call_cancelled on daemon.stop: {reply}"
        );
        assert_eq!(
            reply["error"]["data"]["closed"],
            json!("connection"),
            "{label} must preserve closed: connection: {reply}"
        );
        assert_eq!(
            reply["error"]["data"]["by"],
            json!("person"),
            "{label} must preserve by: person: {reply}"
        );
        assert!(
            reply["error"]["data"]["person"]
                .as_str()
                .is_some_and(|p| !p.is_empty()),
            "{label} must include non-empty person: {reply}"
        );
    };
    assert_person_connection_cancelled("raw adapter call", recv_reply_for(&mut adapter, 1));
    assert_person_connection_cancelled("generated call", recv_reply_for(&mut mcp, 2));
}

/// Regression test for #4939 (B1-2): an uploaded `state_file` with `domains`
/// omitted containing `"*"`, non-LDH (`my_sub.evil.test`), and fullwidth
/// `"＊"` cookies alongside `"orig.test"` must show only `["orig.test"]` in
/// the approval prompt, persist only `["orig.test"]` in `SavedIdentityInfo`
/// (never poisoning stored domains with `"*"`), and detect widening when a
/// subsequent overwrite adds `"bank.com"`.
///
/// Covers: story:12-93, operation:identity.import, operation:identity.list, operation:human_pause.answer, operation:needs_you.list, error:human_pause_declined
#[test]
fn uploaded_state_file_without_domains_filters_wildcard_and_detects_widening() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache);

    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::Cli),
    );
    let mut shared = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .token(&token)
            .surface(Surface::SdkTypescript),
    );
    let mut pid: i64 = 6000;
    let mut seen = BTreeSet::new();
    let tool_meta = json!({ "raw": true, "form": "tool", "acting_for_model": true });

    let dirty_upload = json!({
        "cookies": [
            { "name": "ok", "value": "v1", "domain": "orig.test", "path": "/" },
            { "name": "star", "value": "v2", "domain": "*", "path": "/" },
            { "name": "bad_ldh", "value": "v3", "domain": "my_sub.evil.test", "path": "/" },
            { "name": "fw_star", "value": "v4", "domain": "＊", "path": "/" }
        ],
        "origins": [
            { "origin": "https://orig.test", "localStorage": [{ "name": "k", "value": "v" }] },
            { "origin": "https://*", "localStorage": [{ "name": "k", "value": "v" }] },
            { "origin": "https://my_sub.evil.test", "localStorage": [{ "name": "k", "value": "v" }] }
        ]
    })
    .to_string();

    send_rpc(
        &mut shared,
        1,
        "identity.import",
        &json!({
            "_meta": tool_meta,
            "name": "dirty-upload-4939",
            "source": { "kind": "state_file", "upload": dirty_upload }
        }),
    );
    let pause1 = wait_for_pause(&mut person, &mut pid, &seen, "import_login");
    let pause1_id = pause1["id"].as_str().unwrap().to_owned();
    seen.insert(pause1_id.clone());
    assert_eq!(
        pause1["details"]["domains"],
        json!(["orig.test"]),
        "approval prompt must only show valid normalized domains: {pause1}"
    );

    pid += 1;
    let approve_ack = person.call(
        pid,
        "human_pause.answer",
        &json!({ "pause": pause1_id, "answer": "approve" }),
    );
    assert_eq!(
        approve_ack["result"]["accepted"],
        json!(true),
        "{approve_ack}"
    );
    let imported = recv_reply_for(&mut shared, 1);
    assert!(imported.get("result").is_some(), "{imported}");
    assert_eq!(
        imported["result"]["domains"],
        json!(["orig.test"]),
        "persisted SavedIdentityInfo.domains must match approval prompt and exclude `*`/invalid hosts: {imported}"
    );

    let listed = shared.call(2, "identity.list", &json!({}));
    let stored = listed["result"]["identities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "dirty-upload-4939")
        .expect("dirty-upload-4939 must be listed");
    assert_eq!(stored["domains"], json!(["orig.test"]), "{stored}");

    // Subsequent overwrite targeting `bank.com` must detect widening (not be
    // disabled by a persisted `"*"` domain).
    send_rpc(
        &mut shared,
        3,
        "identity.import",
        &json!({
            "_meta": tool_meta,
            "name": "dirty-upload-4939",
            "source": { "kind": "cookie_header", "header": "sid=bank", "domain": "bank.com" }
        }),
    );
    let pause2 = wait_for_pause(&mut person, &mut pid, &seen, "import_login");
    let pause2_id = pause2["id"].as_str().unwrap().to_owned();
    seen.insert(pause2_id.clone());
    assert_eq!(
        pause2["details"]["domains"],
        json!(["bank.com"]),
        "{pause2}"
    );
    assert_eq!(
        pause2["details"]["widens_domains"],
        json!(true),
        "overwrite with bank.com must detect widening: {pause2}"
    );
    assert_eq!(
        pause2["details"]["added_domains"],
        json!(["bank.com"]),
        "{pause2}"
    );

    pid += 1;
    let decline_ack = person.call(
        pid,
        "human_pause.answer",
        &json!({ "pause": pause2_id, "answer": "decline" }),
    );
    assert_eq!(
        decline_ack["result"]["accepted"],
        json!(true),
        "{decline_ack}"
    );
    let declined = recv_reply_for(&mut shared, 3);
    assert_eq!(error_code(&declined), "human_pause_declined", "{declined}");
}
