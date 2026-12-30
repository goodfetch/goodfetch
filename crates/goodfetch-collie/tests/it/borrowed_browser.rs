//! A Borrowed browser under the egress policy over stdio (spec #563's
//! stories 14 and 15; ADRs 0017, 0056 and 0115), against a Chrome for
//! Testing the test starts with a debugging port. The test's browser
//! resolves every name to this host's loopback, where a stand-in site
//! records the head of every request it receives, whatever its host, while
//! the engine resolves each host itself through the Run's
//! `network.resolve`: a name the engine finds public reaches the site, and
//! one it finds private, or a private address, is refused at interception
//! before the browser sends it. The two resolutions are the rebinding gap
//! Provenance records.
//!
//! The site's record of request heads is the oracle rather than its
//! accepted connections: the browser preconnects to a page's host as its
//! navigation starts, before the request reaches the interception, and a
//! Borrowed browser's preferences are never changed (ADR 0056), so a
//! refused navigation may still open a connection that carries nothing.
//!
//! A `cdp_url`'s own address is judged before any connection, which a
//! stand-in listener's count of accepted connections shows.
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests start their own browser, read its port and the Run trace, and run their stand-ins on their own threads, never an async worker; its SQL statements are its own, on no Shared path (ADR 0140)"
)]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use goodfetch_engine::pinned_download::chromium_background_traffic_off;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    Answer, BROWSERS_PATH_VARIABLE, Canaries, Canary, Outcome, Output, Process, Redirect, Refusal,
    Runner, SecretKind, SsrfCase, SsrfTable, TestEnv, browser_cache, chrome_headless,
    reported_debugging_port,
};
use serde_json::{Map, Value, json};

use crate::COLLIE;
use crate::page::{BROWSER_DEADLINE, opened};
use crate::page_ends::{call_in_flight, crashes_counted};
use crate::page_events::Exchange;
use goodfetch_test_client::{Attached, Hello};

/// What the engine resolves the site's public name to: a globally
/// reachable address, which the test's browser never connects to, since
/// it resolves every name to loopback itself.
const PUBLIC: &str = "93.184.215.14";

/// The site's public name.
const SITE: &str = "site.test";

/// The site's page whose button opens a popup of `/popup`.
const OPENER: &str = "/opener";

/// The site's popup page, whose button opens a popup on `leak.test` and
/// closes the page itself, so the new popup's opener is gone at once.
const POPUP: &str = "/popup";

/// The site's large page: a plain-text body of [`LARGE_BYTES`].
const LARGE: &str = "/large";

/// The site's page outside a login path showing a single password field.
const PASSWORD_FORM: &str = "/password-form";

/// The person's own tab, which they open themselves.
const MINE: &str = "/mine";

/// How long the site stays silent, once the popup that opens the leaking
/// one has closed, for the test to say nothing leaked: the request would
/// leave at once, so a short window the test sets is enough.
const LEAK_WINDOW: Duration = Duration::from_secs(2);

/// How long the site waits before it answers [`MINE`]: the tab's
/// navigation is still on its way when the person first reaches the tab,
/// so a script they send at once would run in the blank document the
/// navigation then replaces.
const MINE_DELAY: Duration = Duration::from_millis(500);

/// The large page's bytes: 20 MiB, whose Base64 in one CDP message passes
/// tungstenite's default frame cap of 16 MiB.
const LARGE_BYTES: usize = 20 * 1024 * 1024;

/// How long a redirect case waits for its hop once its page loaded: a
/// refresh or a script hops once the page is in.
const HOP_DEADLINE: Duration = Duration::from_secs(10);

/// What `cdp_url_not_allowed` asks for.
const FIX: &str =
    "set the address in Operator policy or in user configuration, or give a public address";

/// A Chrome for Testing the test started with a debugging port, which a
/// Session borrows through its `cdp_url`.
pub(crate) struct Lent {
    process: Process,
    /// Its browser's own WebSocket address.
    pub(crate) cdp_url: String,
}

impl Lent {
    /// Starts the browser on a profile of its own in the test's folder,
    /// every name resolved to loopback.
    pub(crate) fn start(env: &TestEnv, cache: &Path) -> Self {
        let profile = env.folder().join("lent-browser-profile");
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
        // Chrome 159 crbug.com/510716234: skip macOS shutdown_watchdog_mac.cc teardown crash.
        #[cfg(target_os = "macos")]
        command.arg("--test-type");
        let process = env.spawn(&mut command).unwrap();
        let port = reported_debugging_port(&profile);
        let file = std::fs::read_to_string(profile.join("DevToolsActivePort")).unwrap();
        let path = file.lines().nth(1).unwrap().to_owned();
        Self {
            process,
            cdp_url: format!("ws://127.0.0.1:{port}{path}"),
        }
    }

    pub(crate) fn pid(&self) -> u32 {
        self.process.child().id()
    }

    pub(crate) fn is_alive(&self) -> bool {
        matches!(self.process.child().try_wait(), Ok(None))
    }

    pub(crate) fn stop(self) {
        let _ = self.process.interrupt_and_wait(Duration::from_secs(10));
    }
}

/// A site on loopback that answers every request with a page and records
/// the `Host` of each request head it received.
struct Site {
    port: u16,
    hosts: Arc<Mutex<Vec<String>>>,
    /// The whole response each path given a redirect answers instead.
    redirects: Arc<Mutex<BTreeMap<String, String>>>,
}

impl Site {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hosts = Arc::new(Mutex::new(Vec::new()));
        let redirects = Arc::new(Mutex::new(BTreeMap::new()));
        let (recorded, answered) = (Arc::clone(&hosts), Arc::clone(&redirects));
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let (recorded, answered) = (Arc::clone(&recorded), Arc::clone(&answered));
                std::thread::spawn(move || answer(stream, &recorded, &answered));
            }
        });
        Self {
            port,
            hosts,
            redirects,
        }
    }

    /// Answers `path` with `redirect` from now on, its location as given.
    fn redirect(&self, path: &str, redirect: &Redirect) {
        let page = |location: &str, element: &str| {
            let body = element.replace("LOCATION", location);
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let response = match redirect {
            Redirect::Status { status, location } => format!(
                "HTTP/1.1 {status} Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
            Redirect::RefreshHeader { location } => format!(
                "HTTP/1.1 200 OK\r\nRefresh: 0; url={location}\r\nContent-Type: text/html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
            Redirect::MetaRefresh { location } => page(
                location,
                "<html><head><meta http-equiv=\"refresh\" content=\"0; url=LOCATION\"></head><body>Refresh</body></html>",
            ),
            Redirect::Script { location } => page(
                location,
                "<html><body><script>location.href = \"LOCATION\";</script></body></html>",
            ),
        };
        self.redirects
            .lock()
            .unwrap()
            .insert(path.to_owned(), response);
    }

    /// The hosts of the requests it received, the browser's own for an
    /// icon included.
    fn hosts(&self) -> Vec<String> {
        self.hosts.lock().unwrap().clone()
    }

    /// The URL of `path` on the site's port at `host`.
    fn url(&self, host: &str, path: &str) -> String {
        format!("http://{host}:{}{path}", self.port)
    }
}

/// Reads one request head from `stream`, records its `Host`, and answers a
/// page, or the redirect its path was given; a preconnected socket that
/// sends nothing records nothing.
fn answer(
    mut stream: TcpStream,
    recorded: &Mutex<Vec<String>>,
    redirects: &Mutex<BTreeMap<String, String>>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut head = Vec::new();
    let mut buffer = [0; 4096];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => head.extend_from_slice(&buffer[..read]),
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
    let host = host.rsplit_once(':').map_or(host, |(name, _)| name);
    recorded.lock().unwrap().push(host.to_owned());
    let path = text.split(' ').nth(1).unwrap_or("/");
    if let Some(redirect) = redirects.lock().unwrap().get(path) {
        let _ = stream.write_all(redirect.as_bytes());
        return;
    }
    if path == MINE {
        std::thread::sleep(MINE_DELAY);
    }
    if path == "/gpc" {
        let gpc = text
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("sec-gpc").then(|| value.trim())
            })
            .unwrap_or("none");
        let body = format!("<!doctype html><p id=\"sec-gpc\">{gpc}</p>");
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        return;
    }
    if path == LARGE {
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {LARGE_BYTES}\r\nConnection: close\r\n\r\n"
        );
        let chunk = vec![b'a'; 1024 * 1024];
        for _ in 0..LARGE_BYTES / chunk.len() {
            if stream.write_all(&chunk).is_err() {
                return;
            }
        }
        let _ = stream.flush();
        let _ = stream.shutdown(std::net::Shutdown::Write);
        return;
    }
    let body = match path {
        OPENER => {
            "<html><body><button id=open onclick=\"window.open('/popup')\">Open</button></body></html>"
        }
        POPUP => {
            "<html><body><button id=leak onclick=\"window.open('http://leak.test:' + location.port + '/leak'); window.close()\">Leak</button></body></html>"
        }
        PASSWORD_FORM => {
            "<html><body><form><input name=\"password\" type=\"password\"></form></body></html>"
        }
        _ => "<html><body><h1>Borrowed</h1></body></html>",
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// A listener on loopback that counts the connections it accepts and
/// closes each: where a refused `cdp_url` would have connected.
fn stand_in() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&accepted);
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            counted.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (port, accepted)
}

/// A Connection to an Attached engine whose `hello` names `surface`.
struct Program {
    engine: Attached,
    next_id: i64,
}

impl Program {
    fn start(env: &TestEnv, cache: &Path, surface: Surface) -> Self {
        Self::start_with_env(env, cache, surface, &[])
    }

    fn start_with_env(
        env: &TestEnv,
        cache: &Path,
        surface: Surface,
        extra_env: &[(&str, &str)],
    ) -> Self {
        let mut engine = Attached::start_with(env, COLLIE, BROWSER_DEADLINE, |command| {
            command.env(BROWSERS_PATH_VARIABLE, cache);
            for (k, v) in extra_env {
                command.env(k, v);
            }
        });
        engine.send(&Hello::needing(Product::Collie).surface(surface).message());
        let _ = engine.next();
        Self { engine, next_id: 0 }
    }

    fn call(&mut self, method: &str, params: &Value) -> Value {
        self.next_id += 1;
        self.engine.ask(self.next_id, method, params)
    }

    /// Starts the Run `run_id` whose `network.resolve` maps each of
    /// `resolve`'s names to its answers.
    fn run(&mut self, run_id: &str, resolve: &[(&str, &[&str])]) {
        let resolve: Map<String, Value> = resolve
            .iter()
            .map(|(host, answers)| ((*host).to_owned(), json!(answers)))
            .collect();
        let started = self.call(
            "run.start",
            &json!({ "run_id": run_id, "settings": { "network": { "resolve": resolve } } }),
        );
        assert!(started.get("result").is_some(), "{started}");
    }

    /// Opens a Session of `run_id` on the browser at `cdp_url`.
    fn borrow(&mut self, run_id: &str, cdp_url: &str) -> Value {
        self.call(
            "run.new_session",
            &json!({ "run_id": run_id, "source": { "kind": "cdp_url", "url": cdp_url } }),
        )
    }

    fn new_page(&mut self, session: &Value) -> String {
        opened(&self.call("session.new_page", &json!({ "session_id": session })))
            .page_id
            .0
    }

    fn goto(&mut self, page: &str, url: &str) -> Value {
        self.call("page.goto", &json!({ "page_id": page, "url": url }))
    }

    fn finish(mut self, run_id: &str) {
        let _ = self.call("run.finish", &json!({ "run_id": run_id }));
        let _ = self.engine.finish();
    }
}

/// The Error code of a call's error and its details.
fn error(answer: &Value) -> (Value, Value) {
    let mut details = answer["error"]["data"].clone();
    let code = details["code"].take();
    if let Some(details) = details.as_object_mut() {
        details.remove("code");
        details.remove("retryable");
    }
    (code, details)
}

/// The Run trace's Provenance entries of the Run `run_id`.
fn provenance(env: &TestEnv, run_id: &str) -> Vec<Value> {
    let file = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PROVENANCE);
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// A Borrowed browser asked for a name the engine resolves to a private
/// address, or for a private address, is refused at interception, and no
/// request reaches the site, where the browser would have sent it; a name
/// the engine finds public reaches it (positive control). The Session's
/// Provenance records that interception alone holds it, and the rebinding
/// gap.
///
/// Covers: `story:4-14`, `error:egress_refused`, `operation:run.new_session`
#[test]
fn a_borrowed_browser_is_refused_a_private_address_at_interception_and_provenance_names_the_gap() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let site = Site::start();
    let mut program = Program::start(&env, &cache, Surface::SdkPython);
    program.run(
        "borrowed",
        &[(SITE, &[PUBLIC]), ("internal.test", &["10.0.0.1"])],
    );
    let borrowed = program.borrow("borrowed", &lent.cdp_url);
    let session = borrowed["result"]["session_id"].clone();
    let page = program.new_page(&session);

    let public = program.goto(&page, &site.url(SITE, "/"));
    let private = program.goto(&page, &site.url("internal.test", "/"));
    let loopback = program.goto(&page, &site.url("127.0.0.1", "/"));
    let requested: Vec<String> = site
        .hosts()
        .into_iter()
        .filter(|host| host != SITE)
        .collect();
    program.finish("borrowed");
    lent.stop();

    let marked: Vec<Value> = provenance(&env, "borrowed")
        .into_iter()
        .filter(|entry| entry["action"] == "interception_only")
        .collect();
    assert_eq!(
        (
            &public["result"]["response"]["status"],
            error(&private),
            error(&loopback),
            requested,
            marked,
        ),
        (
            &json!(200),
            (
                json!("egress_refused"),
                json!({
                    "url": site.url("internal.test", "/"),
                    "rule": "private_address",
                    "address": "10.0.0.1",
                    "setting": "egress.private_ranges",
                })
            ),
            (
                json!("egress_refused"),
                json!({
                    "url": site.url("127.0.0.1", "/"),
                    "rule": "private_address",
                    "address": "127.0.0.1",
                    "setting": "egress.private_ranges",
                })
            ),
            Vec::<String>::new(),
            vec![json!({
                "action": "interception_only",
                "session_id": session,
                "egress": "interception_only",
                "gap": "dns_rebinding",
            })],
        ),
        "{borrowed}"
    );
}

/// A body whose Base64 passes 16 MiB reads with `page.request` on a
/// Borrowed browser, as on a launched one, and the Session goes on:
/// Chromium sends each CDP message as one WebSocket frame, and the
/// connection takes one as long as the debugging pipe's (finding 563-3).
///
/// Covers: `operation:page.request`
#[test]
fn a_body_past_sixteen_mebibytes_reads_on_a_borrowed_browser_and_the_session_goes_on() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let site = Site::start();
    let mut program = Program::start(&env, &cache, Surface::SdkPython);
    let started = program.call(
        "run.start",
        &json!({
            "run_id": "large",
            "settings": {
                "network": { "resolve": { SITE: [PUBLIC] } },
                "timeout": { "navigation": 90_000 },
            },
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let borrowed = program.borrow("large", &lent.cdp_url);
    let page = program.new_page(&borrowed["result"]["session_id"]);

    let read = program.call(
        "page.request",
        &json!({ "page_id": page, "url": site.url(SITE, LARGE) }),
    );
    let after = program.goto(&page, &site.url(SITE, "/"));
    program.finish("large");
    lent.stop();

    assert_eq!(
        (
            &read["result"]["status"],
            &after["result"]["response"]["status"]
        ),
        (&json!(200), &json!(200)),
        "{read}"
    );
}

/// The project configuration `run.start` sends whose `session.source` is
/// the `cdp_url` `url`.
fn project_source(url: &str) -> Value {
    json!({
        "path": "goodfetch.toml",
        "settings": { "session": { "source": { "kind": "cdp_url", "url": url } } },
    })
}

/// O8 of the deep review (accepted by the owner on 2026-10-28): a Client
/// acting for a model sends the project configuration itself, so a
/// loopback `cdp_url` there is the model's and the Run's default Session
/// is refused with `cdp_url_not_allowed` naming the project layer, before
/// any connection: the stand-in at that address accepts none. The same
/// project configuration from the program's own code opens its default
/// Session on the browser there (positive control).
///
/// Covers: `story:4-15`, `error:cdp_url_not_allowed`, `operation:run.new_page`
#[test]
fn a_loopback_cdp_url_in_a_models_project_configuration_is_refused() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let (port, accepted) = stand_in();
    let stand_in_url = format!("ws://127.0.0.1:{port}/devtools/browser/stand-in");

    let mut program = Program::start(&env, &cache, Surface::SdkPython);
    let started = program.call(
        "run.start",
        &json!({ "run_id": "own", "project": project_source(&lent.cdp_url) }),
    );
    let own = program.call("run.new_page", &json!({ "run_id": "own" }));
    program.finish("own");
    let mut model = Program::start(&env, &cache, Surface::Mcp);
    let model_started = model.call(
        "run.start",
        &json!({ "run_id": "model", "project": project_source(&stand_in_url) }),
    );
    let refused = model.call("run.new_page", &json!({ "run_id": "model" }));
    model.finish("model");
    lent.stop();

    assert_eq!(
        (
            started.get("result").is_some(),
            own["result"]["page_id"].is_string(),
            model_started.get("result").is_some(),
            error(&refused),
            accepted.load(Ordering::SeqCst),
        ),
        (
            true,
            true,
            true,
            (
                json!("cdp_url_not_allowed"),
                json!({
                    "url": stand_in_url,
                    "layer": "project_configuration",
                    "rule": "loopback",
                    "address": "127.0.0.1",
                    "fix": FIX,
                })
            ),
            0,
        ),
        "{started} {own} {model_started}"
    );
}

/// A `cdp_url` on loopback from the program's own code opens its Session
/// on the browser there (positive control); the same address from a
/// Client acting for a model, or one whose host also resolves to a private
/// network, is refused with `cdp_url_not_allowed` before any connection:
/// the stand-in at that address accepts none.
///
/// Covers: `story:4-15`, `error:cdp_url_not_allowed`, `operation:run.new_session`
#[test]
fn a_loopback_cdp_url_opens_for_the_programs_own_code_alone() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let (port, accepted) = stand_in();
    let stand_in_url = format!("ws://127.0.0.1:{port}/devtools/browser/stand-in");
    let mixed_url = format!("ws://debugger.test:{port}/devtools/browser/stand-in");
    let resolve: &[(&str, &[&str])] = &[("debugger.test", &["127.0.0.1", "10.0.0.9"])];

    let mut program = Program::start(&env, &cache, Surface::SdkTypescript);
    program.run("own", resolve);
    let own = program.borrow("own", &lent.cdp_url);
    let mixed = program.borrow("own", &mixed_url);
    program.finish("own");
    let mut model = Program::start(&env, &cache, Surface::Mcp);
    model.run("model", resolve);
    let refused = model.borrow("model", &stand_in_url);
    model.finish("model");
    lent.stop();

    assert_eq!(
        (
            own["result"]["session_id"].is_string(),
            error(&refused),
            error(&mixed),
            accepted.load(Ordering::SeqCst),
        ),
        (
            true,
            (
                json!("cdp_url_not_allowed"),
                json!({
                    "url": stand_in_url,
                    "layer": "run",
                    "rule": "loopback",
                    "address": "127.0.0.1",
                    "fix": FIX,
                })
            ),
            (
                json!("cdp_url_not_allowed"),
                json!({
                    "url": mixed_url,
                    "layer": "run",
                    "rule": "private_address",
                    "address": "10.0.0.9",
                    "setting": "egress.private_ranges",
                    "fix": FIX,
                })
            ),
            0,
        ),
        "{own}"
    );
}

/// The browsers the test's engine launched itself, beside the lent one.
#[cfg(unix)]
fn launched_by_the_engine(env: &TestEnv) -> usize {
    crate::page::browser_command_lines(env)
        .iter()
        .filter(|line| !line.contains("--type=") && !line.contains("lent-browser-profile"))
        .count()
}

/// A Run resumed after its engine was killed reopens a Session it opened on
/// a Borrowed browser on that browser again: its next page opens there,
/// and the engine launches no browser of its own in its place.
///
/// Covers: `story:5-60`, `operation:run.resume`, `operation:session.new_page`
#[cfg(unix)]
#[test]
fn a_resumed_run_reopens_a_borrowed_session_on_its_browser() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let mut program = Program::start(&env, &cache, Surface::SdkTypescript);
    program.run("borrowed-resumed", &[]);
    let session = program.borrow("borrowed-resumed", &lent.cdp_url)["result"]["session_id"].clone();
    let _ = program.new_page(&session);
    program.engine.kill();

    let mut resumed = Program::start(&env, &cache, Surface::SdkTypescript);
    let resume = resumed.call(
        "run.resume",
        &json!({ "run_id": "borrowed-resumed", "settings": { "network": { "resolve": {} } } }),
    );
    let page = resumed.call("session.new_page", &json!({ "session_id": session }));
    let launched = launched_by_the_engine(&env);
    resumed.finish("borrowed-resumed");
    lent.stop();

    assert_eq!(
        (
            &resume["result"]["started_as"],
            page["result"]["page_id"].is_string(),
            launched,
        ),
        (&json!("resumed"), true, 0),
        "{page}"
    );
}

/// How many data keys the run file of `run_id` holds, wrapped.
fn data_keys(env: &TestEnv, run_id: &str) -> u32 {
    rusqlite::Connection::open(HomeLayout::of(env.home()).run_file(run_id))
        .unwrap()
        .query_row("SELECT count(*) FROM run_key", [], |row| row.get(0))
        .unwrap()
}

/// The `cdp_url` a Session borrows its browser through, which names the
/// one browser and may carry its provider's access token, is sealed in run
/// state under the Run's data key: its browser's own name is in no byte of
/// the run file, its WAL or its Checkpoint, plain or encoded, once its
/// engine was killed. The Run made one data key for it. That a resumed Run
/// opens it again is `a_resumed_run_reopens_a_borrowed_session_on_its_browser`.
///
/// Covers: `story:4-64`
#[cfg(unix)]
#[test]
fn a_borrowed_sessions_cdp_url_is_sealed_in_run_state() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let mut canaries = Canaries::new(env.seed());
    let browser = lent.cdp_url.rsplit('/').next().unwrap();
    canaries.add(Canary::known("cdp-url", SecretKind::EndpointToken, browser));
    let mut program = Program::start(&env, &cache, Surface::SdkTypescript);
    program.run("sealed-source", &[]);
    let session = program.borrow("sealed-source", &lent.cdp_url)["result"]["session_id"].clone();
    let _ = program.new_page(&session);
    let checkpointed = program.call("run.checkpoint", &json!({ "run_id": "sealed-source" }));
    program.engine.kill();
    lent.stop();

    let folder = HomeLayout::of(env.home()).run_folder("sealed-source");
    let files = ["run.sqlite", "run.sqlite-wal", "checkpoint.sqlite"].map(|file| folder.join(file));
    let held: Vec<Output<'_>> = files
        .iter()
        .filter(|file| file.exists())
        .map(|file| Output::Path(file))
        .collect();
    let leaks: Vec<String> = canaries
        .search(&held)
        .unwrap()
        .into_iter()
        .map(|hit| format!("{} in {}", hit.canary, hit.output))
        .collect();

    assert_eq!(
        (
            leaks,
            checkpointed.get("result").is_some() && files[2].exists(),
            data_keys(&env, "sealed-source"),
        ),
        (Vec::new(), true, 1),
        "{checkpointed}"
    );
}

/// A Run whose Sessions borrow no browser writes no secret column, so it
/// makes no data key.
///
/// Covers: `story:4-64`
#[test]
fn a_run_with_no_borrowed_session_makes_no_data_key() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let mut program = Program::start(&env, &cache, Surface::SdkTypescript);
    program.run("no-secret", &[]);
    let session = program.call("run.new_session", &json!({ "run_id": "no-secret" }));
    program.finish("no-secret");

    assert_eq!(
        (
            session["result"]["session_id"].is_string(),
            data_keys(&env, "no-secret")
        ),
        (true, 0),
        "{session}"
    );
}

/// A call on a Borrowed browser whose connection ended answers at once,
/// however long the Run's `timeout.close`: the engine sees no exit of a
/// browser it did not launch, so it waits for none to name the loss (fix
/// queue 104: a Run finished while its engine page opened waited
/// `timeout.close` for it, twice, past the client's deadline). The loss
/// reads as a quit (spec #594's decision 11), so the Session, which held
/// no page, ends, and its new page raises `closed`.
///
/// Covers: `error:closed`, `operation:session.new_page`
#[test]
fn a_call_on_a_borrowed_browser_that_went_answers_without_waiting_for_its_exit() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let mut program = Program::start(&env, &cache, Surface::SdkTypescript);
    // Past the client's deadline for each message (`BROWSER_DEADLINE`), so
    // a call that waited for an exit would never answer in time.
    let started = program.call(
        "run.start",
        &json!({ "run_id": "went", "settings": { "timeout": { "close": 600_000 } } }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let session = program.borrow("went", &lent.cdp_url)["result"]["session_id"].clone();
    lent.stop();

    let page = program.call("session.new_page", &json!({ "session_id": session }));
    program.finish("went");

    assert_eq!(error(&page).0, json!("closed"), "{page}");
}

/// A Borrowed browser that went while a call was in flight on its page
/// quit, since no exit of a browser the engine did not launch tells a quit
/// from a crash (spec #594's decision 11): the call raises
/// `call_cancelled` naming the browser, the Session ends, so its new page
/// raises `closed`, and Usage counts no page crash.
///
/// Covers: `story:5-28`, `error:call_cancelled`, `operation:session.new_page`
#[test]
fn a_borrowed_browser_that_went_under_a_call_cancels_it_naming_the_browser() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let mut program = Program::start(&env, &cache, Surface::SdkTypescript);
    program.run("lent-quit", &[]);
    let session = program.borrow("lent-quit", &lent.cdp_url)["result"]["session_id"].clone();
    let page = program.new_page(&session);
    let mut exchange = Exchange::new(program.engine);
    exchange.subscribe();
    exchange.listen(&page, "console");
    let calling = call_in_flight(&mut exchange, &page);

    lent.stop();
    let called = exchange.answer(calling);
    let new_page = exchange.call("session.new_page", &json!({ "session_id": session }));
    let crashes = crashes_counted(&mut exchange, "lent-quit");
    let _ = exchange.call("run.finish", &json!({ "run_id": "lent-quit" }));
    let _ = exchange.engine.finish();

    assert_eq!(
        (error(&called), error(&new_page).0, crashes),
        (
            (
                json!("call_cancelled"),
                json!({ "by": "browser", "closed": "browser" })
            ),
            json!("closed"),
            Vec::<Value>::new()
        ),
        "{called} {new_page}"
    );
}

/// Writes an Operator policy whose `session.source` is the `cdp_url`
/// `url`, and that sets `egress.no_private_endpoints` when `no_private`.
fn operator_policy(env: &TestEnv, url: &str, no_private: bool) {
    let layout = HomeLayout::of(env.home());
    std::fs::create_dir_all(layout.per_major()).unwrap();
    let mut policy = format!(
        "version = \"0.1\"\n\n[settings.session.source]\nkind = \"cdp_url\"\nurl = \"{url}\"\n"
    );
    if no_private {
        policy.push_str("\n[settings.egress]\nno_private_endpoints = true\n");
    }
    std::fs::write(layout.operator_policy(), policy).unwrap();
}

/// A `cdp_url` set in Operator policy is an Operator-configured endpoint:
/// on loopback it opens the Run's default Session even for a Client acting
/// for a model, whose page reaches a public name.
///
/// Covers: `story:4-15`, `story:4-16`, `operation:run.new_page`
#[test]
fn a_cdp_url_in_operator_policy_opens_on_a_private_address() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let site = Site::start();
    operator_policy(&env, &lent.cdp_url, false);
    let mut model = Program::start(&env, &cache, Surface::Mcp);
    model.run("configured", &[(SITE, &[PUBLIC])]);

    let page = model.call("run.new_page", &json!({ "run_id": "configured" }));
    let went = model.goto(&opened(&page).page_id.0, &site.url(SITE, "/"));
    model.finish("configured");
    lent.stop();

    assert_eq!(&went["result"]["response"]["status"], &json!(200), "{went}");
}

/// Under an Operator policy that sets `egress.no_private_endpoints`, the
/// same `cdp_url` on loopback is refused with `cdp_url_not_allowed` naming
/// the setting, before any connection.
///
/// Covers: `story:4-15`, `error:cdp_url_not_allowed`, `setting:egress.no_private_endpoints`
#[test]
fn a_cdp_url_in_operator_policy_is_refused_a_private_address_under_no_private_endpoints() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let (port, accepted) = stand_in();
    let url = format!("ws://127.0.0.1:{port}/devtools/browser/stand-in");
    operator_policy(&env, &url, true);
    let mut program = Program::start(&env, &cache, Surface::SdkPython);
    program.run("configured", &[]);

    let refused = program.call("run.new_page", &json!({ "run_id": "configured" }));
    program.finish("configured");

    assert_eq!(
        (error(&refused), accepted.load(Ordering::SeqCst)),
        (
            (
                json!("cdp_url_not_allowed"),
                json!({
                    "url": url,
                    "layer": "operator_policy",
                    "rule": "private_address",
                    "address": "127.0.0.1",
                    "setting": "egress.no_private_endpoints",
                    "fix": FIX,
                })
            ),
            0
        )
    );
}

/// A name no resolver answers, which the test's browser still resolves to
/// the site, as a remote browser's network may resolve an intranet name.
const UNRESOLVED: &str = "intranet.invalid";

/// O9 of the deep review (accepted by the owner on 2026-10-28): a name the
/// engine cannot resolve is refused at interception on a Borrowed browser
/// whose `cdp_url` is not loopback, naming `network.resolve`, and no
/// request for it reaches the site, while a name the engine finds public
/// still loads there; on the same browser borrowed at its loopback
/// address, the name is left to the browser, which reaches the site with
/// it (positive control). The browser elsewhere is the test's own, at
/// `0.0.0.0`, which only connects to this machine but is no loopback
/// address, set in the Operator policy, where it is an Operator-configured
/// endpoint.
///
/// Covers: `story:4-14`, `error:egress_refused`, `setting:network.resolve`
#[test]
fn a_name_the_engine_cannot_resolve_is_refused_on_a_borrowed_browser_not_on_loopback() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let site = Site::start();
    operator_policy(&env, &lent.cdp_url.replace("127.0.0.1", "0.0.0.0"), false);
    let mut program = Program::start(&env, &cache, Surface::SdkPython);
    program.run("unresolved", &[(SITE, &[PUBLIC])]);

    let elsewhere = opened(&program.call("run.new_page", &json!({ "run_id": "unresolved" })))
        .page_id
        .0;
    let public = program.goto(&elsewhere, &site.url(SITE, "/"));
    let refused = program.goto(&elsewhere, &site.url(UNRESOLVED, "/"));
    let refused_requests = site
        .hosts()
        .iter()
        .filter(|host| *host == UNRESOLVED)
        .count();
    let on_loopback = program.borrow("unresolved", &lent.cdp_url);
    let local = program.new_page(&on_loopback["result"]["session_id"]);
    let passed = program.goto(&local, &site.url(UNRESOLVED, "/"));
    let requests = site
        .hosts()
        .iter()
        .filter(|host| *host == UNRESOLVED)
        .count();
    program.finish("unresolved");
    lent.stop();

    assert_eq!(
        (
            &public["result"]["response"]["status"],
            error(&refused),
            refused_requests,
            &passed["result"]["response"]["status"],
            requests > 0,
        ),
        (
            &json!(200),
            (
                json!("egress_refused"),
                json!({
                    "url": site.url(UNRESOLVED, "/"),
                    "rule": "domain_policy",
                    "setting": "network.resolve",
                })
            ),
            0,
            &json!(200),
            true,
        ),
        "{refused} {on_loopback} {passed}"
    );
}

/// A local address belongs to this machine (ADR 0044): a Run that sets
/// `egress.local_addresses` refuses a Session on a Borrowed browser it lent
/// and one on a third-party CDP browser at a public address with
/// `local_address_unavailable` before connecting to either, while a Session on a browser the
/// engine launches takes the address and reaches its site (positive
/// control).
///
/// Covers: `story:4-48`, `error:local_address_unavailable`, `setting:egress.local_addresses`, `operation:run.new_session`
#[test]
fn a_local_address_is_refused_on_a_borrowed_and_a_third_party_cdp_browser() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let site = Site::start();
    let third_party = "ws://cloud-browser.test:9222/devtools/browser/third-party";
    let mut program = Program::start(&env, &cache, Surface::SdkPython);
    let started = program.call(
        "run.start",
        &json!({
            "run_id": "local",
            "settings": {
                "network": { "resolve": {
                    SITE: ["127.0.0.1"],
                    "cloud-browser.test": [PUBLIC],
                } },
                "egress": {
                    "local_addresses": ["127.0.0.1"],
                    // The launched Session's site, on loopback.
                    "private_ranges": [SITE],
                },
            },
        }),
    );

    let borrowed = program.borrow("local", &lent.cdp_url);
    let cloud = program.borrow("local", third_party);
    let launched = opened(&program.call("run.new_page", &json!({ "run_id": "local" })))
        .page_id
        .0;
    let reached = program.goto(&launched, &site.url(SITE, "/"));
    program.finish("local");
    lent.stop();

    let refused = (
        json!("local_address_unavailable"),
        json!({
            "entry": "[\"127.0.0.1\"]",
            "failure": "not_launched_here",
            "setting": "egress.local_addresses",
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    assert_eq!(
        (
            error(&borrowed),
            error(&cloud),
            &reached["result"]["response"]["status"],
        ),
        (refused.clone(), refused, &json!(200)),
        "{reached}"
    );
}

/// A certificate exception (`tls.accept_invalid_certs` or `tls.trusted_cas`)
/// is never silently ignored (ADRs 0042 and 0056): a Session on a Borrowed
/// browser (`cdp_url`, `running_browser`, `client_browser`) or a third-party
/// CDP browser fails with `certificate_exception_unsupported`, naming the
/// setting; without an exception the Borrowed browser opens and loads pages
/// normally.
///
/// Covers: `story:4-42`, `error:certificate_exception_unsupported`, `setting:tls.accept_invalid_certs`, `setting:tls.trusted_cas`, `operation:run.new_session`, `operation:run.borrow`
#[test]
fn a_certificate_exception_is_refused_on_a_borrowed_and_a_third_party_cdp_browser() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let site = Site::start();
    let third_party = "ws://cloud-browser.test:9222/devtools/browser/third-party";
    let mut program = Program::start(&env, &cache, Surface::SdkPython);

    // 1. With tls.accept_invalid_certs: cdp_url (lent & third-party),
    //    running_browser and run.borrow (client_browser) are all refused.
    let started = program.call(
        "run.start",
        &json!({
            "run_id": "cert-exc",
            "settings": {
                "network": { "resolve": {
                    SITE: [PUBLIC],
                    "cloud-browser.test": [PUBLIC],
                } },
                "tls": {
                    "accept_invalid_certs": { "expired.certificates.test": null },
                },
            },
        }),
    );
    assert!(started.get("result").is_some(), "{started}");

    let borrowed = program.borrow("cert-exc", &lent.cdp_url);
    let cloud = program.borrow("cert-exc", third_party);
    let running = program.call(
        "run.new_session",
        &json!({
            "run_id": "cert-exc",
            "source": {
                "kind": "running_browser",
                "browser": "chrome",
                "domains": ["certificates.test"],
            },
        }),
    );
    let client_browser = program.call("run.borrow", &json!({ "run_id": "cert-exc" }));
    let _ = program.call("run.finish", &json!({ "run_id": "cert-exc" }));

    // 2. Without any exception, the lent Borrowed browser works normally.
    program.run("cert-none", &[(SITE, &[PUBLIC])]);
    let session = program.borrow("cert-none", &lent.cdp_url);
    let sid = session["result"]["session_id"].clone();
    assert!(
        sid.is_string(),
        "expected borrowed session without exception: {session}"
    );
    let page = program.new_page(&sid);
    let reached = program.goto(&page, &site.url(SITE, "/"));
    program.finish("cert-none");

    // 3. With tls.trusted_cas in user configuration, cdp_url is also refused
    //    naming `tls.trusted_cas`.
    let ca_env = TestEnv::new();
    ca_env.user_configuration("tls.trusted_cas = { \"certificates.test\" = [\"ca.pem\"] }\n");
    let mut ca_program = Program::start(&ca_env, &cache, Surface::SdkPython);
    ca_program.run("cert-ca", &[("cloud-browser.test", &[PUBLIC])]);
    let ca_refused = ca_program.borrow("cert-ca", third_party);
    ca_program.finish("cert-ca");
    lent.stop();

    for (label, answer, setting, source) in [
        (
            "lent cdp_url",
            &borrowed,
            "tls.accept_invalid_certs",
            "cdp_url",
        ),
        (
            "third-party cdp_url",
            &cloud,
            "tls.accept_invalid_certs",
            "cdp_url",
        ),
        (
            "running_browser",
            &running,
            "tls.accept_invalid_certs",
            "running_browser",
        ),
        (
            "client_browser",
            &client_browser,
            "tls.accept_invalid_certs",
            "client_browser",
        ),
        (
            "trusted_cas cdp_url",
            &ca_refused,
            "tls.trusted_cas",
            "cdp_url",
        ),
    ] {
        assert_certificate_exception_refused(label, answer, setting, source);
    }
    assert_eq!(
        reached["result"]["response"]["status"],
        json!(200),
        "{reached}"
    );
}

fn assert_certificate_exception_refused(
    label: &str,
    answer: &Value,
    expected_setting: &str,
    expected_source: &str,
) {
    let (code, details) = error(answer);
    assert_eq!(
        code,
        json!("certificate_exception_unsupported"),
        "{label}: {answer}"
    );
    assert_eq!(
        details["setting"],
        json!(expected_setting),
        "{label}: {answer}"
    );
    assert_eq!(
        details["source"],
        json!(expected_source),
        "{label}: {answer}"
    );
    assert!(
        details["fix"].as_str().is_some_and(|f| !f.is_empty()),
        "{label}: {answer}"
    );
}

/// The names a Run maps and their answers.
type Mapping = Vec<(String, Vec<String>)>;

/// The Run's `network.resolve` mapping for `case`: the site's name, public,
/// and the case's lookups.
fn mapping_of(case: &SsrfCase) -> Mapping {
    let mut names: Mapping = vec![(SITE.to_owned(), vec![PUBLIC.to_owned()])];
    for lookup in &case.lookups {
        let answers = lookup
            .answers
            .iter()
            .map(|answer| match answer {
                Answer::Address(address) => address.to_string(),
                Answer::Public => PUBLIC.to_owned(),
            })
            .collect();
        names.push((lookup.name.clone(), answers));
    }
    names
}

/// Keeps at most one live Run borrowing `cdp_url` at a time (ADR 0056's
/// `browser_borrowed` refuses a second live Run borrowing the same browser,
/// ticket #742): consecutive SSRF cases with the same `network.resolve`
/// mapping reuse the live Run and its page; a new mapping finishes the
/// previous Run before starting and borrowing the next.
#[derive(Default)]
struct BorrowedTableRun {
    next_run: usize,
    current: Option<(Mapping, String, String)>,
}

impl BorrowedTableRun {
    fn page(&mut self, program: &mut Program, cdp_url: &str, names: Mapping) -> String {
        if let Some((mapped, _, page)) = &self.current
            && *mapped == names
        {
            return page.clone();
        }
        if let Some((_, prev_run, _)) = self.current.take() {
            let finished = program.call("run.finish", &json!({ "run_id": prev_run }));
            assert!(finished.get("result").is_some(), "{finished}");
        }
        let run_id = format!("table-{}", self.next_run);
        self.next_run += 1;
        let answers: Vec<Vec<&str>> = names
            .iter()
            .map(|(_, answers)| answers.iter().map(String::as_str).collect())
            .collect();
        let resolve: Vec<(&str, &[&str])> = names
            .iter()
            .zip(&answers)
            .map(|((name, _), answers)| (name.as_str(), answers.as_slice()))
            .collect();
        program.run(&run_id, &resolve);
        let borrowed = program.borrow(&run_id, cdp_url);
        assert!(borrowed.get("result").is_some(), "{borrowed}");
        let page = program.new_page(&borrowed["result"]["session_id"]);
        self.current = Some((names, run_id, page.clone()));
        page
    }

    fn finish(self, program: Program) {
        if let Some((_, run_id, _)) = self.current {
            program.finish(&run_id);
        } else {
            let _ = program.engine.finish();
        }
    }
}

/// The SSRF table's thin runner on a Borrowed browser (ADR 0067), for its
/// own family and the address families: each case's URL on the site's
/// port, as the WHATWG parser writes it (as written when it refuses it),
/// its names resolved by the engine as its `lookups` say and by the browser
/// to loopback, so a case let through reaches the site, which then stands
/// in for its target. One Run, and its Borrowed Session and page, per
/// mapping its cases share. Positive control: the site's public name goes through.
///
/// Covers: `story:4-14`, `story:4-89`, `error:egress_refused`
#[test]
fn every_borrowed_browser_case_of_the_ssrf_table_is_refused_at_interception() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let site = Site::start();
    let runner = Runner::committed(
        "borrowed_browser",
        file!(),
        "every_borrowed_browser_case_of_the_ssrf_table_is_refused_at_interception",
    )
    .unwrap();
    let controls = SsrfTable::parse(&format!(
        r#"
        [[cases]]
        name = "the_sites_public_name"
        family = "borrowed_browser"
        url = "http://{SITE}/"
        target = "public"
        refusal = {{ code = "egress_refused", rule = "private_address" }}
        "#
    ))
    .unwrap();
    let mut program = Program::start(&env, &cache, Surface::SdkPython);
    let public = PUBLIC.parse().unwrap();
    // One live Run at a time borrowing the lent browser (ADR 0056).
    let mut borrowed = BorrowedTableRun::default();

    let result = runner.run(&controls.cases, public, |case| {
        let page = borrowed.page(&mut program, &lent.cdp_url, mapping_of(case));
        let url = match url::Url::parse(&case.url) {
            Ok(mut url) => {
                let _ = url.set_port(Some(site.port));
                url.to_string()
            }
            Err(_) => case.url.clone(),
        };
        let before = site.hosts().len();
        let went = program.goto(&page, &url);
        // Only a request for the case's own host counts: the browser's own
        // for an earlier page's icon may arrive meanwhile.
        let own = url::Url::parse(&url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned));
        let reached = site.hosts().iter().skip(before).any(|host| {
            let name = host
                .rsplit_once(':')
                .map_or(host.as_str(), |(name, _)| name);
            own.as_deref() == Some(name)
        });
        let refusal = match error(&went) {
            (code, details) if code == "egress_refused" => {
                serde_json::from_value(details["rule"].clone())
                    .ok()
                    .map(|rule| Refusal::EgressRefused { rule })
            }
            _ => None,
        };
        // The browser resolves every name to the site, which then stands
        // in for the case's target; an address it connects to itself.
        let target = case.target_address(public);
        Outcome {
            refusal,
            connections: if reached {
                target.into_iter().collect()
            } else {
                Vec::new()
            },
        }
    });
    borrowed.finish(program);
    lent.stop();

    assert_eq!(result, Ok(()), "{}", result.clone().unwrap_err());
}

/// On a Borrowed browser, whose launch the engine never chose, the
/// back/forward cache may restore the page `goBack` returns to: the call
/// answers once the page is restored, rather than waiting out
/// `timeout.navigation` for a `load` a restored page never fires
/// (ADR 0121; pitfall B21).
///
/// Covers: `story:5-24`, `operation:page.go_back`
#[test]
fn going_back_on_a_borrowed_browser_answers_a_page_its_cache_restored() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let site = Site::start();
    let mut program = Program::start(&env, &cache, Surface::SdkPython);
    let started = program.call(
        "run.start",
        &json!({
            "run_id": "restored",
            "settings": {
                "network": { "resolve": { SITE: [PUBLIC] } },
                "timeout": { "navigation": 5000 },
            },
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let borrowed = program.borrow("restored", &lent.cdp_url);
    let page = program.new_page(&borrowed["result"]["session_id"]);

    program.goto(&page, &site.url(SITE, "/a"));
    program.goto(&page, &site.url(SITE, "/b"));
    let back = program.call("page.go_back", &json!({ "page_id": page }));
    let path = program.call(
        "page.evaluate",
        &json!({ "page_id": page, "function": "() => location.pathname" }),
    );
    program.finish("restored");
    lent.stop();

    assert_eq!(
        (back.get("result").is_some(), &path["result"]["value"]),
        (true, &json!("/a")),
        "{back}"
    );
}

/// On a Borrowed browser, which opened from a source carrying a login, the
/// built-in detector raises `logged_out` immediately on both the redirect
/// sign and the password-field sign without needing a prior password fill
/// (ADR 0006, ticket #2447).
///
/// Covers: `story:5-79`, `error:logged_out`, `operation:page.goto`
#[test]
fn a_borrowed_browsers_built_in_detector_raises_on_redirect_and_password_field() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let site = Site::start();
    site.redirect(
        "/account",
        &Redirect::Status {
            status: 302,
            location: "/login".to_owned(),
        },
    );
    let mut program = Program::start(&env, &cache, Surface::SdkPython);
    let started = program.call(
        "run.start",
        &json!({
            "run_id": "borrowed-login-detector",
            "settings": {
                "network": { "resolve": { SITE: [PUBLIC] } },
                "session": { "recovery": { "human_pause": false } },
            },
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let borrowed = program.borrow("borrowed-login-detector", &lent.cdp_url);
    let page = program.new_page(&borrowed["result"]["session_id"]);

    let redirected = program.goto(&page, &site.url(SITE, "/account"));
    let password = program.goto(&page, &site.url(SITE, PASSWORD_FORM));
    program.finish("borrowed-login-detector");
    lent.stop();

    assert_eq!(
        (
            redirected["error"]["data"]["code"].as_str(),
            redirected["error"]["data"]["judged_by"].as_str(),
            password["error"]["data"]["code"].as_str(),
            password["error"]["data"]["judged_by"].as_str(),
        ),
        (
            Some("logged_out"),
            Some("built_in"),
            Some("logged_out"),
            Some("built_in"),
        ),
        "redirected={redirected}\npassword={password}"
    );
}

/// The person's own CDP connection to the lent browser, as their own tools
/// would hold one.
struct Person {
    socket: tungstenite::WebSocket<TcpStream>,
    next_id: u64,
    /// The events the browser sent while a command waited for its reply,
    /// oldest first, which [`Self::event`] has not taken yet.
    events: Vec<Value>,
}

impl Person {
    fn connect(cdp_url: &str) -> Self {
        let authority = cdp_url
            .trim_start_matches("ws://")
            .split('/')
            .next()
            .unwrap()
            .to_owned();
        let stream = TcpStream::connect(&authority).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let socket = tungstenite::client(cdp_url, stream).unwrap().0;
        Self {
            socket,
            next_id: 0,
            events: Vec::new(),
        }
    }

    /// The result of the CDP command `method` with `params`, on the target
    /// session `session` when one is given.
    fn send(&mut self, method: &str, params: &Value, session: Option<&str>) -> Value {
        self.next_id += 1;
        let mut command = json!({ "id": self.next_id, "method": method, "params": params });
        if let Some(session) = session {
            command["sessionId"] = json!(session);
        }
        self.socket
            .send(tungstenite::Message::text(command.to_string()))
            .unwrap();
        loop {
            let reply = self.message(method);
            if reply["id"] == json!(self.next_id) {
                assert!(reply.get("error").is_none(), "{method}: {reply}");
                return reply["result"].clone();
            }
            if reply.get("method").is_some() {
                self.events.push(reply);
            }
        }
    }

    /// The first event on the target session `session` that `wanted`
    /// holds of, among those already received or the next ones.
    fn event(&mut self, session: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        let of = |event: &Value| event["sessionId"] == json!(session) && wanted(event);
        if let Some(index) = self.events.iter().position(of) {
            return self.events.remove(index);
        }
        loop {
            let event = self.message("an event");
            if of(&event) {
                return event;
            }
            if event.get("method").is_some() {
                self.events.push(event);
            }
        }
    }

    /// The next message from the browser, read for `awaited`, within the
    /// socket's 30 s read timeout.
    fn message(&mut self, awaited: &str) -> Value {
        loop {
            let message = self
                .socket
                .read()
                .unwrap_or_else(|error| panic!("waiting for {awaited}: {error}"));
            if let tungstenite::Message::Text(text) = message {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    /// The browser's page targets, as `Target.getTargets` describes them.
    fn pages(&mut self) -> Vec<Value> {
        self.send("Target.getTargets", &json!({}), None)["targetInfos"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|target| target["type"] == "page")
            .collect()
    }

    /// The page targets once `settled` holds of them, or as they are after
    /// 10 s.
    fn pages_once(&mut self, settled: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let pages = self.pages();
            if settled(&pages) || std::time::Instant::now() > deadline {
                return pages;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Whether the page target `target`'s URL ends with `path`.
fn at(target: &Value, path: &str) -> bool {
    target["url"]
        .as_str()
        .is_some_and(|url| url.ends_with(path))
}

/// The person's own tabs stay theirs while a Session borrows their browser
/// (ADR 0056): the tab already open, one they open and one their own tab
/// opens are each let go of at once, with no engine session left on them,
/// while the Session's own page keeps the engine's (positive control). The
/// person's script runs in their tab's own page, in the context the browser
/// names once the tab's navigation is in.
///
/// Covers: `story:4-14`, `operation:run.new_session`, `operation:session.new_page`
#[test]
fn a_borrowed_browser_lets_go_of_the_persons_own_tabs() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let site = Site::start();
    let mut program = Program::start(&env, &cache, Surface::SdkPython);
    program.run("tabs", &[(SITE, &[PUBLIC])]);
    let session = program.borrow("tabs", &lent.cdp_url)["result"]["session_id"].clone();
    let page = program.new_page(&session);
    let went = program.goto(&page, &site.url(SITE, "/session"));

    let mut person = Person::connect(&lent.cdp_url);
    let mine = person.send(
        "Target.createTarget",
        &json!({ "url": site.url(SITE, MINE) }),
        None,
    )["targetId"]
        .clone();
    let attached = person.send(
        "Target.attachToTarget",
        &json!({ "targetId": mine, "flatten": true }),
        None,
    )["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    // The tab is still on its way to `MINE` (`MINE_DELAY`): its script runs
    // in the context the browser names once that document is in, which no
    // later navigation replaces, never in the blank one the navigation ends.
    person.send("Runtime.enable", &json!({}), Some(&attached));
    let origin = site.url(SITE, "");
    let context = person.event(&attached, |event| {
        let context = &event["params"]["context"];
        event["method"] == "Runtime.executionContextCreated"
            && context["origin"] == json!(origin)
            && context["auxData"]["frameId"] == mine
            && context["auxData"]["isDefault"] == json!(true)
    })["params"]["context"]["id"]
        .clone();
    let opened = person.send(
        "Runtime.evaluate",
        &json!({
            "expression": format!(
                "[location.pathname, window.open({:?}) !== null]",
                site.url(SITE, "/opened")
            ),
            "contextId": context,
            "returnByValue": true,
            "userGesture": true,
        }),
        Some(&attached),
    );
    let pages = person.pages_once(|pages| {
        pages.iter().any(|target| at(target, "/opened"))
            && pages
                .iter()
                .filter(|target| !at(target, MINE) && !at(target, "/session"))
                .all(|target| target["attached"] == false)
    });
    program.finish("tabs");
    lent.stop();

    let attached_of = |path: &str| {
        pages
            .iter()
            .find(|target| at(target, path))
            .map(|target| target["attached"].clone())
    };
    assert_eq!(
        (
            &went["result"]["response"]["status"],
            &opened["result"]["value"],
            attached_of("about:blank"),
            attached_of("/opened"),
            attached_of("/session"),
        ),
        (
            &json!(200),
            &json!([MINE, true]),
            Some(json!(false)),
            Some(json!(false)),
            Some(json!(true)),
        ),
        "{pages:#?}"
    );
}

/// A popup the Session cannot take in never runs outside its interception
/// (ADR 0085; pitfall B15): its popup's popup, opened as that popup closes
/// itself, so its opener is gone at once, is closed before it runs or taken
/// in, and either way its request to a name the engine resolves to a
/// private address never reaches the site, where the browser, which
/// resolves it to loopback, would send it.
///
/// Covers: `story:4-14`, `story:5-55`, `operation:locator.click`, `operation:session.pages`
#[test]
fn a_popup_whose_opener_went_never_runs_outside_the_interception() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let site = Site::start();
    let mut program = Program::start(&env, &cache, Surface::SdkPython);
    program.run("popups", &[(SITE, &[PUBLIC]), ("leak.test", &["10.0.0.1"])]);
    let session = program.borrow("popups", &lent.cdp_url)["result"]["session_id"].clone();
    let page = program.new_page(&session);
    let went = program.goto(&page, &site.url(SITE, OPENER));
    let clicked = program.call(
        "locator.click",
        &json!({ "locator": { "page_id": page, "selector": "#open" } }),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let popup = loop {
        let pages = program.call("session.pages", &json!({ "session_id": session }));
        if let Some(popup) = pages["result"]["pages"]
            .as_array()
            .and_then(|pages| pages.iter().find(|listed| **listed != json!(page)))
        {
            break popup.clone();
        }
        assert!(std::time::Instant::now() < deadline, "no popup: {pages}");
        std::thread::sleep(Duration::from_millis(100));
    };
    let loaded = program.call(
        "page.wait_for_load_state",
        &json!({ "page_id": popup, "state": "load" }),
    );
    let _ = program.call(
        "locator.click",
        &json!({ "locator": { "page_id": popup, "selector": "#leak" } }),
    );
    // The popup opens its own popup, then closes itself in the same
    // handler: once it is gone from the Session, the leak path ran, and
    // only then does the site's silence say anything.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let pages = program.call("session.pages", &json!({ "session_id": session }));
        // An error reply says nothing of the popup: only a list without it
        // says it closed.
        let listed = pages["result"]["pages"]
            .as_array()
            .unwrap_or_else(|| panic!("no list of pages: {pages}"))
            .contains(&popup);
        if !listed {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the popup never closed: {pages}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(LEAK_WINDOW);
    let leaked = site.hosts().iter().any(|host| host == "leak.test");
    program.finish("popups");
    lent.stop();

    assert_eq!(
        (
            &went["result"]["response"]["status"],
            clicked.get("result").is_some(),
            loaded.get("result").is_some(),
            leaked,
        ),
        (&json!(200), true, true, false),
    );
}

/// `redirect` with its location, when it is an `http:` URL, on the site's
/// `port`, so a hop let through reaches the site, which records it.
fn on_port(redirect: &Redirect, port: u16) -> Redirect {
    let moved = |location: &str| match url::Url::parse(location) {
        Ok(mut url) if url.scheme() == "http" => {
            let _ = url.set_port(Some(port));
            url.to_string()
        }
        _ => location.to_owned(),
    };
    match redirect {
        Redirect::Status { status, location } => Redirect::Status {
            status: *status,
            location: moved(location),
        },
        Redirect::RefreshHeader { location } => Redirect::RefreshHeader {
            location: moved(location),
        },
        Redirect::MetaRefresh { location } => Redirect::MetaRefresh {
            location: moved(location),
        },
        Redirect::Script { location } => Redirect::Script {
            location: moved(location),
        },
    }
}

/// The host a redirect's location names, if it names one.
fn hop_host(redirect: &Redirect) -> Option<String> {
    let (Redirect::Status { location, .. }
    | Redirect::RefreshHeader { location }
    | Redirect::MetaRefresh { location }
    | Redirect::Script { location }) = redirect;
    url::Url::parse(location).ok().and_then(|url| {
        url.host_str()
            .map(|host| host.trim_matches(['[', ']']).to_owned())
    })
}

/// The SSRF table's thin runner on a Borrowed browser (ADR 0067), for the
/// redirect family: the stand-in site answers each case's page with its
/// redirect, every status and kind of redirect and every scheme other than
/// HTTP's, and interception judges the hop as the browser follows it, the
/// hop's name resolved by the engine as the case's `lookups` say and by the
/// browser to loopback, so a hop let through reaches the site, which then
/// stands in for its target. A refresh or a script hops once the page is
/// in, so its refusal is the page's next call's. Positive control: a hop to
/// the site's public name goes through.
///
/// Covers: `story:4-5`, `story:4-14`, `error:egress_refused`
#[test]
fn every_redirect_case_of_the_ssrf_table_is_refused_at_its_hop_on_a_borrowed_browser() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let site = Site::start();
    let runner = Runner::committed(
        "borrowed_browser",
        file!(),
        "every_redirect_case_of_the_ssrf_table_is_refused_at_its_hop_on_a_borrowed_browser",
    )
    .unwrap();
    let controls = SsrfTable::parse(&format!(
        r#"
        [[cases]]
        name = "status_to_the_sites_public_name"
        family = "redirect"
        url = "http://redirect.ssrf.test/"
        lookups = [{{ name = "redirect.ssrf.test", answers = ["public"] }}]
        redirect = {{ kind = "status", status = 302, location = "http://{SITE}/" }}
        target = "public"
        refusal = {{ code = "egress_refused", rule = "private_address" }}
        "#
    ))
    .unwrap();
    let mut program = Program::start(&env, &cache, Surface::SdkPython);
    let public = PUBLIC.parse().unwrap();
    let mut borrowed = BorrowedTableRun::default();

    let result = runner.run(&controls.cases, public, |case| {
        let page = borrowed.page(&mut program, &lent.cdp_url, mapping_of(case));
        let path = format!("/hop/{}", case.name);
        let Some(redirect) = &case.redirect else {
            return Outcome::connected(Vec::new());
        };
        site.redirect(&path, &on_port(redirect, site.port));
        let first = url::Url::parse(&case.url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_default();
        let hop = hop_host(redirect);
        let before = site.hosts().len();
        let reached = || {
            site.hosts()
                .iter()
                .skip(before)
                .any(|host| hop.as_deref() == Some(host.as_str()) && *host != first)
        };
        let outcome = |refusal, reached: bool| Outcome {
            refusal,
            connections: if reached {
                case.target_address(public).into_iter().collect()
            } else {
                Vec::new()
            },
        };
        let refusal = |answer: &Value| match error(answer) {
            (code, details) if code == "egress_refused" => {
                serde_json::from_value(details["rule"].clone())
                    .ok()
                    .map(|rule| Refusal::EgressRefused { rule })
            }
            _ => None,
        };
        let went = program.goto(&page, &site.url(&first, &path));
        if went.get("error").is_some() {
            return outcome(refusal(&went), reached());
        }
        // A refresh or a script hops once the page is in.
        let until = Instant::now() + HOP_DEADLINE;
        while Instant::now() < until {
            let read = program.call(
                "page.formats",
                &json!({ "page_id": page, "formats": { "markdown": true } }),
            );
            if let Some(refused) = refusal(&read) {
                return outcome(Some(refused), reached());
            }
            if reached() {
                return outcome(None, true);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        outcome(None, reached())
    });
    borrowed.finish(program);
    lent.stop();

    assert_eq!(result, Ok(()), "{}", result.clone().unwrap_err());
}

/// On a Borrowed browser, `consent.gpc: auto` leaves requests untouched,
/// while `consent.gpc: on` injects `Sec-GPC: 1` via interception step 7,
/// leaves `navigator.globalPrivacyControl` absent, and records a `gpc_forced`
/// warning noting that the JavaScript property is absent (ADR 0048,
/// issue 758).
///
/// Covers: `story:5-103`, `setting:consent.gpc`
#[test]
fn borrowed_browser_gpc_on_sends_sec_gpc_header_without_js_property_and_warns() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let site = Site::start();
    let mut program = Program::start(&env, &cache, Surface::SdkPython);
    program.run("gpc-borrowed", &[(SITE, &[PUBLIC])]);

    let auto_session = program.borrow("gpc-borrowed", &lent.cdp_url);
    let auto_page = program.new_page(&auto_session["result"]["session_id"]);
    let auto_went = program.goto(&auto_page, &site.url(SITE, "/gpc"));
    assert_eq!(auto_went["result"]["response"]["status"], json!(200));
    let auto_obs = program.call(
        "page.evaluate",
        &json!({
            "page_id": auto_page,
            "function": "() => ({ header: document.getElementById('sec-gpc').textContent, has: 'globalPrivacyControl' in navigator })",
        }),
    );

    let on_session = program.call(
        "run.new_session",
        &json!({
            "run_id": "gpc-borrowed",
            "source": { "kind": "cdp_url", "url": lent.cdp_url },
            "settings": { "consent.gpc": "on" },
        }),
    );
    let on_page = program.new_page(&on_session["result"]["session_id"]);
    let on_went = program.goto(&on_page, &site.url(SITE, "/gpc"));
    assert_eq!(on_went["result"]["response"]["status"], json!(200));
    let on_obs = program.call(
        "page.evaluate",
        &json!({
            "page_id": on_page,
            "function": "() => ({ header: document.getElementById('sec-gpc').textContent, has: 'globalPrivacyControl' in navigator })",
        }),
    );

    let finished = program.call("run.finish", &json!({ "run_id": "gpc-borrowed" }));
    lent.stop();

    let warnings = finished["result"]["warnings"]
        .as_array()
        .expect("warnings array");
    let gpc_warning = warnings
        .iter()
        .find(|warning| warning["code"] == json!("gpc_forced"))
        .expect("gpc_forced warning recorded");

    assert_eq!(
        (
            &auto_obs["result"]["value"]["header"],
            &auto_obs["result"]["value"]["has"],
            &on_obs["result"]["value"]["header"],
            &on_obs["result"]["value"]["has"],
            gpc_warning["message"]
                .as_str()
                .is_some_and(|message| message.contains("navigator.globalPrivacyControl")),
        ),
        (
            &json!("none"),
            &json!(false),
            &json!("1"),
            &json!(false),
            true,
        ),
        "{auto_obs} {on_obs} {finished}"
    );
}

/// Starts a tiny loopback HTTP stand-in serving:
/// - `GET /json/version` -> Chromium-shaped JSON naming `browser_url`
/// - `GET /auth` -> `401 Unauthorized`
/// - any other path -> `200 OK` `text/html` page.
fn start_http_probe_stand_in() -> (u16, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let browser_url = format!("ws://127.0.0.1:{port}/devtools/browser/stand-in");
    let advertised = browser_url.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().map_while(Result::ok) {
            let advertised = advertised.clone();
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let text = String::from_utf8_lossy(&head);
                let path = text.split(' ').nth(1).unwrap_or("/");
                let path_only = path.split('?').next().unwrap_or(path);
                let response = match path_only {
                    "/json/version" => {
                        let body = json!({
                            "Browser": "HeadlessChrome/136.0.0.0",
                            "webSocketDebuggerUrl": advertised,
                        })
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                    "/auth" => {
                        "HTTP/1.1 401 Unauthorized\r\nContent-Type: text/plain\r\nContent-Length: 12\r\nConnection: close\r\n\r\nunauthorized".to_owned()
                    }
                    _ => {
                        let body = "<!doctype html><html><body>not a browser</body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    }
                };
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            });
        }
    });
    (port, browser_url)
}

/// Starts a loopback TCP listener that accepts connections and never sends
/// any bytes so opening a `cdp_url` against it hits `deadline_exceeded`.
fn start_silent_listener() -> (u16, Arc<Mutex<Vec<TcpStream>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let held: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&held);
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            kept.lock().unwrap().push(stream);
        }
    });
    (port, held)
}

/// Reads the first `page` target's WebSocket URL from a local Chromium's
/// `GET /json/list` endpoint (stopping at `Content-Length` because Chromium
/// keeps HTTP/1.1 `DevTools` sockets open).
fn first_page_target_ws_url(chrome_port: u16) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", chrome_port)).unwrap();
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    write!(
        stream,
        "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{chrome_port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0, "Chromium /json/list closed before headers");
        raw.extend_from_slice(&buf[..n]);
    };
    let head_text = String::from_utf8_lossy(&raw[..head_end]);
    let content_length: usize = head_text
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())
                .flatten()
        })
        .expect("Chromium /json/list Content-Length");
    while raw.len() - head_end < content_length {
        let n = stream.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    let list: Value = serde_json::from_slice(&raw[head_end..head_end + content_length]).unwrap();
    list.as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["type"] == json!("page"))
        .and_then(|entry| entry["webSocketDebuggerUrl"].as_str())
        .map(str::to_owned)
        .expect("Chromium /json/list must contain a page target")
}

struct ActiveSlotGuard(Arc<AtomicUsize>);

impl Drop for ActiveSlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Starts a local 1-slot stand-in cloud-browser CDP proxy wrapping a local
/// Chromium instance (no third-party cloud browser, ADR 0076): allows 1
/// concurrent WebSocket connection and answers HTTP 429 to any concurrent
/// second connection.
fn start_single_slot_cdp_proxy(chrome_cdp_url: &str) -> (u16, Arc<AtomicUsize>) {
    let parsed = url::Url::parse(chrome_cdp_url).unwrap();
    let chrome_port = parsed.port().unwrap();
    let chrome_path = parsed.path().to_owned();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let active = Arc::new(AtomicUsize::new(0));
    let refusals_429 = Arc::new(AtomicUsize::new(0));
    let active_for_loop = Arc::clone(&active);
    let refusals_for_loop = Arc::clone(&refusals_429);

    std::thread::spawn(move || {
        for mut client in listener.incoming().map_while(Result::ok) {
            let active = Arc::clone(&active_for_loop);
            let refusals = Arc::clone(&refusals_for_loop);
            let chrome_path = chrome_path.clone();
            std::thread::spawn(move || {
                let _ = client.set_read_timeout(Some(Duration::from_secs(5)));
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match client.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = client.set_read_timeout(None);

                // Atomic 1-slot capacity check: refuse a concurrent second open with 429.
                let admitted = active
                    .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok();
                if !admitted {
                    refusals.fetch_add(1, Ordering::SeqCst);
                    let _ = client.write_all(
                        b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    let _ = client.flush();
                    return;
                }

                let _guard = ActiveSlotGuard(active);

                let head_end = head.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                let head_text = String::from_utf8_lossy(&head[..head_end]);
                let mut lines = head_text.split("\r\n");
                let _first_line = lines.next().unwrap_or_default();
                let mut rewritten = format!("GET {chrome_path} HTTP/1.1\r\n");
                for line in lines {
                    if line.is_empty() {
                        break;
                    }
                    if line.to_ascii_lowercase().starts_with("host:") {
                        rewritten.push_str("Host: 127.0.0.1:");
                        rewritten.push_str(&chrome_port.to_string());
                        rewritten.push_str("\r\n");
                    } else {
                        rewritten.push_str(line);
                        rewritten.push_str("\r\n");
                    }
                }
                rewritten.push_str("\r\n");

                let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", chrome_port)) else {
                    return;
                };
                if upstream.write_all(rewritten.as_bytes()).is_err() {
                    return;
                }
                if head.len() > head_end && upstream.write_all(&head[head_end..]).is_err() {
                    return;
                }
                let Ok(mut client_read) = client.try_clone() else {
                    return;
                };
                let Ok(mut upstream_write) = upstream.try_clone() else {
                    return;
                };
                let t1 = std::thread::spawn(move || {
                    let _ = std::io::copy(&mut client_read, &mut upstream_write);
                    let _ = upstream_write.shutdown(std::net::Shutdown::Both);
                });
                let _ = std::io::copy(&mut upstream, &mut client);
                let _ = client.shutdown(std::net::Shutdown::Both);
                let _ = t1.join();
            });
        }
    });

    (port, refusals_429)
}

/// Every `cdp_url` provisioning error case (ADR 0115; #743): closed port
/// fails at once with `cdp_url_unreachable` (`connection_refused`), an
/// unresolvable name gives `name_not_resolved`, an HTTP page gives
/// `cdp_url_not_browser` naming what answered and `/json/version`'s browser
/// address, a Chromium `page` target gives `cdp_url_not_browser`, a 401
/// gives `cdp_url_unauthorized` naming the Secret ref without any value, a
/// missing Secret gives `secret_unavailable`, a disallowed address gives
/// `cdp_url_not_allowed` before any connection, a silent address ends with
/// `deadline_exceeded` naming the sanitized URL, and all codes are raised by
/// `run.new_session` and the first `run.new_page()`, never `connect()` or
/// `run.start`.
///
/// Covers: `story:5-71`, `error:cdp_url_unreachable`, `error:cdp_url_not_browser`, `error:cdp_url_unauthorized`, `error:cdp_url_not_allowed`, `error:deadline_exceeded`, `error:secret_unavailable`, `operation:run.new_session`, `operation:run.new_page`
#[test]
fn cdp_url_probe_error_codes_and_call_timing() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let chrome_port = url::Url::parse(&lent.cdp_url).unwrap().port().unwrap();
    let page_target_ws = first_page_target_ws_url(chrome_port);

    // A port guaranteed to have nothing listening on it.
    let closed_port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let (http_port, advertised_browser_url) = start_http_probe_stand_in();
    let (silent_port, _silent_held) = start_silent_listener();
    let (disallowed_port, disallowed_accepted) = stand_in();

    let secret_canary = "cdp-auth-secret-canary-do-not-leak";
    let mut program = Program::start_with_env(
        &env,
        &cache,
        Surface::SdkTypescript,
        &[("TEST_CDP_AUTH", secret_canary)],
    );

    // 1. connect() (hello above) and run.start never check `cdp_url`; the
    //    first `run.new_page()` raises `cdp_url_unreachable` at once.
    let closed_url_with_creds =
        format!("ws://user:secretpass@127.0.0.1:{closed_port}/devtools/browser/none?token=leaked");
    let closed_sanitized = format!("ws://127.0.0.1:{closed_port}/devtools/browser/none");
    let started_default = program.call(
        "run.start",
        &json!({
            "run_id": "default-closed",
            "settings": {
                "session": { "source": { "kind": "cdp_url", "url": closed_url_with_creds } },
            },
        }),
    );
    assert!(
        started_default.get("result").is_some(),
        "run.start must not check cdp_url: {started_default}"
    );
    let before_closed = Instant::now();
    let first_page_err = program.call("run.new_page", &json!({ "run_id": "default-closed" }));
    let closed_elapsed = before_closed.elapsed();
    assert!(
        closed_elapsed < Duration::from_secs(5),
        "closed port must fail at once, took {closed_elapsed:?}"
    );
    let (code, details) = error(&first_page_err);
    assert_eq!(
        (
            code,
            &details["failure"],
            &details["url"],
            &details["layer"],
            &first_page_err["error"]["data"]["retryable"],
        ),
        (
            json!("cdp_url_unreachable"),
            &json!("connection_refused"),
            &json!(closed_sanitized),
            &json!("run"),
            &json!(true),
        ),
        "{first_page_err}"
    );

    // 2. Run with short `timeout.launch` for all `run.new_session` probe cases.
    let started_probe = program.call(
        "run.start",
        &json!({
            "run_id": "probe-cases",
            "settings": {
                "timeout": { "launch": 500 },
            },
        }),
    );
    assert!(started_probe.get("result").is_some(), "{started_probe}");

    // 2a. Unresolvable name -> cdp_url_unreachable (name_not_resolved)
    let unresolvable = program.borrow(
        "probe-cases",
        "ws://user:pw@no-such-cdp-host.invalid:9222/devtools/browser/1?apiKey=secret",
    );
    let (code, details) = error(&unresolvable);
    assert_eq!(
        (
            code,
            &details["failure"],
            &details["url"],
            &details["layer"]
        ),
        (
            json!("cdp_url_unreachable"),
            &json!("name_not_resolved"),
            &json!("ws://no-such-cdp-host.invalid:9222/devtools/browser/1"),
            &json!("run"),
        ),
        "{unresolvable}"
    );

    // 2b. HTTP page on port serving /json/version -> cdp_url_not_browser with observed + browser_url
    let http_page_err = program.borrow(
        "probe-cases",
        &format!("http://user:pw@127.0.0.1:{http_port}/dashboard?token=leaked"),
    );
    let (code, details) = error(&http_page_err);
    assert_eq!(
        (
            code,
            &details["url"],
            &details["layer"],
            &details["observed"],
            &details["browser_url"],
        ),
        (
            json!("cdp_url_not_browser"),
            &json!(format!("http://127.0.0.1:{http_port}/dashboard")),
            &json!("run"),
            &json!("HTTP 200 (text/html)"),
            &json!(advertised_browser_url),
        ),
        "{http_page_err}"
    );

    // 2c. Chromium `page` target -> cdp_url_not_browser naming `page` and `/json/version`'s browser_url
    let page_target_err = program.borrow("probe-cases", &page_target_ws);
    let (code, details) = error(&page_target_err);
    assert_eq!(code, json!("cdp_url_not_browser"), "{page_target_err}");
    assert!(
        details["observed"]
            .as_str()
            .is_some_and(|obs| obs.contains("page")),
        "expected `page` in observed: {page_target_err}"
    );
    assert_eq!(
        details["browser_url"],
        json!(lent.cdp_url),
        "{page_target_err}"
    );
    assert_eq!(details["layer"], json!("run"), "{page_target_err}");

    // 2d. 401 with Secret ref in `headers` -> cdp_url_unauthorized naming header->ref, never value
    let unauth_err = program.call(
        "run.new_session",
        &json!({
            "run_id": "probe-cases",
            "source": {
                "kind": "cdp_url",
                "url": format!("http://user:pw@127.0.0.1:{http_port}/auth?apiKey=leaked"),
                "headers": { "Authorization": "env:TEST_CDP_AUTH" },
            },
        }),
    );
    let (code, details) = error(&unauth_err);
    assert_eq!(
        (
            code,
            &details["status"],
            &details["url"],
            &details["layer"],
            &details["headers"],
        ),
        (
            json!("cdp_url_unauthorized"),
            &json!(401),
            &json!(format!("http://127.0.0.1:{http_port}/auth")),
            &json!("run"),
            &json!({ "Authorization": "env:TEST_CDP_AUTH" }),
        ),
        "{unauth_err}"
    );
    assert!(
        !unauth_err.to_string().contains(secret_canary),
        "secret value must never appear in error output: {unauth_err}"
    );

    // 2e. Missing Secret ref in `headers` -> secret_unavailable
    let missing_secret = program.call(
        "run.new_session",
        &json!({
            "run_id": "probe-cases",
            "source": {
                "kind": "cdp_url",
                "url": format!("http://127.0.0.1:{http_port}/auth"),
                "headers": { "Authorization": "env:TEST_MISSING_CDP_SECRET" },
            },
        }),
    );
    assert_eq!(
        error(&missing_secret).0,
        json!("secret_unavailable"),
        "{missing_secret}"
    );

    // 2f. Silent address that never answers -> deadline_exceeded naming sanitized address
    let silent_err = program.borrow(
        "probe-cases",
        &format!("http://user:pw@127.0.0.1:{silent_port}/?token=leaked"),
    );
    let (code, details) = error(&silent_err);
    let silent_sanitized = format!("http://127.0.0.1:{silent_port}/");
    assert_eq!(
        (code, &details["limit"]["key"], &details["observed"]),
        (
            json!("deadline_exceeded"),
            &json!("timeout.launch"),
            &json!(silent_sanitized),
        ),
        "{silent_err}"
    );
    assert!(
        !silent_err.to_string().contains("leaked") && !silent_err.to_string().contains("user:pw"),
        "deadline_exceeded must strip query and credentials: {silent_err}"
    );

    let _ = program.call("run.finish", &json!({ "run_id": "default-closed" }));
    program.finish("probe-cases");

    // 3. Address outside allowed addresses -> cdp_url_not_allowed BEFORE any connection
    let mut model = Program::start(&env, &cache, Surface::Mcp);
    model.run("model-refused", &[]);
    let refused = model.borrow(
        "model-refused",
        &format!("http://127.0.0.1:{disallowed_port}/?token=leaked"),
    );
    model.finish("model-refused");
    lent.stop();

    assert_eq!(
        (
            error(&refused).0,
            &error(&refused).1["url"],
            disallowed_accepted.load(Ordering::SeqCst),
        ),
        (
            json!("cdp_url_not_allowed"),
            &json!(format!("http://127.0.0.1:{disallowed_port}/")),
            0,
        ),
        "{refused}"
    );
}

/// A local Chromium started with a debugging port works as a `cdp_url`
/// Session via `http://127.0.0.1:<port>` (`GET /json/version`), driven with
/// the guard over raw CDP; Secret typing is refused on a shared `cdp_url`,
/// allowed when the program's own code declares `exclusive: true`, and a
/// model surface attempting loopback `cdp_url` via `network.resolve` is
/// refused before connecting with `cdp_url_not_allowed` (ADRs 0022, 0056,
/// 0076, 0115; model/recipe `exclusive: true` rules are unit-tested on
/// `cdp_url_is_exclusive`).
///
/// Covers: `story:5-71`, `operation:run.new_session`, `operation:locator.fill`, `error:secret_input_refused`
#[test]
fn cdp_url_http_discovery_guard_and_exclusive_secret_rules() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let chrome_port = url::Url::parse(&lent.cdp_url).unwrap().port().unwrap();
    let http_cdp_url = format!("http://127.0.0.1:{chrome_port}");
    let site = Site::start();
    let pw_value = "exclusive-cdp-secret-value";

    let mut program = Program::start_with_env(
        &env,
        &cache,
        Surface::SdkTypescript,
        &[("TEST_CDP_PW", pw_value)],
    );
    let started = program.call(
        "run.start",
        &json!({
            "run_id": "cdp-http",
            "settings": {
                "network": { "resolve": { SITE: [PUBLIC] } },
                "secrets": {
                    "placeholders": {
                        "pw": {
                            "reference": "env:TEST_CDP_PW",
                            "domains": [SITE],
                        }
                    }
                },
            },
        }),
    );
    assert!(started.get("result").is_some(), "{started}");

    // 1. Shared `http://127.0.0.1:<port>` Session opens via `/json/version`,
    //    runs guarded actions over raw CDP, and refuses Secret typing.
    let shared_session = program.borrow("cdp-http", &http_cdp_url);
    assert!(
        shared_session["result"]["session_id"].is_string(),
        "http:// cdp_url discovery must succeed: {shared_session}"
    );
    let shared_page = program.new_page(&shared_session["result"]["session_id"]);
    let went = program.goto(&shared_page, &site.url(SITE, "/"));
    assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");
    let added = program.call(
        "page.evaluate",
        &json!({
            "page_id": shared_page,
            "function": "() => { const i = document.createElement('input'); i.id = 'pw'; document.body.appendChild(i); return true; }",
        }),
    );
    assert!(added["error"].is_null(), "{added}");
    let plain_fill = program.call(
        "locator.fill",
        &json!({
            "locator": { "page_id": shared_page, "selector": "#pw" },
            "value": "non-secret-value",
        }),
    );
    assert!(
        plain_fill["error"].is_null(),
        "guarded fill must work over raw CDP: {plain_fill}"
    );
    let shared_secret = program.call(
        "locator.fill",
        &json!({
            "locator": { "page_id": shared_page, "selector": "#pw" },
            "value": "",
            "secret": "pw",
        }),
    );
    assert_eq!(
        error(&shared_secret).0,
        json!("secret_input_refused"),
        "shared cdp_url must refuse typing secrets: {shared_secret}"
    );
    let _ = program.call(
        "session.close",
        &json!({ "session_id": shared_session["result"]["session_id"] }),
    );

    // 2. Program's own code declaring `exclusive: true` allows Secret typing.
    let exclusive_session = program.call(
        "run.new_session",
        &json!({
            "run_id": "cdp-http",
            "source": {
                "kind": "cdp_url",
                "url": http_cdp_url,
                "exclusive": true,
            },
        }),
    );
    assert!(
        exclusive_session["result"]["session_id"].is_string(),
        "exclusive cdp_url must open: {exclusive_session}"
    );
    let excl_page = program.new_page(&exclusive_session["result"]["session_id"]);
    let went = program.goto(&excl_page, &site.url(SITE, "/"));
    assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");
    let added = program.call(
        "page.evaluate",
        &json!({
            "page_id": excl_page,
            "function": "() => { const i = document.createElement('input'); i.id = 'pw'; document.body.appendChild(i); return true; }",
        }),
    );
    assert!(added["error"].is_null(), "{added}");
    let excl_secret = program.call(
        "locator.fill",
        &json!({
            "locator": { "page_id": excl_page, "selector": "#pw" },
            "value": "",
            "secret": "pw",
        }),
    );
    assert!(
        excl_secret["error"].is_null(),
        "program's own exclusive cdp_url must allow secret typing: {excl_secret}"
    );
    let filled_val = program.call(
        "page.evaluate",
        &json!({
            "page_id": excl_page,
            "function": "() => ({ value: document.querySelector('#pw').value, len: document.querySelector('#pw').value.length })",
        }),
    );
    assert_eq!(
        (
            &filled_val["result"]["value"]["value"],
            &filled_val["result"]["value"]["len"]
        ),
        (&json!("%pw%"), &json!(pw_value.len())),
        "exclusive cdp_url must type the resolved secret and mask it in page reads: {filled_val}"
    );
    program.finish("cdp-http");

    // 3. A model surface attempting a loopback `cdp_url` (even through
    //    `network.resolve` and with `exclusive: true`) is refused before
    //    connecting with `cdp_url_not_allowed` (ADR 0056).
    let mut model =
        Program::start_with_env(&env, &cache, Surface::Mcp, &[("TEST_CDP_PW", pw_value)]);
    let started_model = model.call(
        "run.start",
        &json!({
            "run_id": "cdp-model",
            "settings": {
                "network": { "resolve": { SITE: [PUBLIC], "remote-cdp.test": ["127.0.0.1"] } },
            },
        }),
    );
    assert!(started_model.get("result").is_some(), "{started_model}");
    let model_loopback = model.call(
        "run.new_session",
        &json!({
            "run_id": "cdp-model",
            "source": {
                "kind": "cdp_url",
                "url": format!("http://remote-cdp.test:{chrome_port}"),
                "exclusive": true,
            },
        }),
    );
    assert_eq!(
        error(&model_loopback).0,
        json!("cdp_url_not_allowed"),
        "{model_loopback}"
    );
    model.finish("cdp-model");
    lent.stop();
}

/// A cloud-browser provider's HTTP 429 refusal past its plan halves the
/// learned ceiling shared through `politeness.sharing`, and a second Run
/// waits for a slot until the first Run closes its Session (ADRs 0040, 0053,
/// 0076, 0088; #743). Uses a local 1-slot stand-in proxy over local Chromium.
///
/// Covers: `story:5-71`, `error:cdp_url_unreachable`, `operation:run.new_session`, `operation:session.close`
#[test]
fn cdp_url_provider_refusal_lowers_learned_ceiling_and_second_run_waits() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let (proxy_port, refusals_429) = start_single_slot_cdp_proxy(&lent.cdp_url);
    let provider_url = format!("ws://127.0.0.1:{proxy_port}/connect");

    let mut run1 = Program::start(&env, &cache, Surface::SdkTypescript);
    let mut run2 = Program::start(&env, &cache, Surface::SdkTypescript);
    run1.run("provider-run-1", &[]);
    run2.run("provider-run-2", &[]);

    // 1. Run 1 opens Session 1 -> succeeds (occupies the provider's 1 slot).
    let s1 = run1.call(
        "run.new_session",
        &json!({
            "run_id": "provider-run-1",
            "source": { "kind": "cdp_url", "url": provider_url, "exclusive": true },
        }),
    );
    assert!(
        s1["result"]["session_id"].is_string(),
        "run 1 must open its Session: {s1}"
    );

    // 2. Run 2 attempts Session 2 while ceiling is unlearned -> provider returns
    //    HTTP 429 -> Run 2 gets retryable `cdp_url_unreachable` and Politeness
    //    halves the shared learned ceiling to 1.
    let s2_refused = run2.call(
        "run.new_session",
        &json!({
            "run_id": "provider-run-2",
            "source": { "kind": "cdp_url", "url": provider_url, "exclusive": true },
        }),
    );
    assert_eq!(
        (
            error(&s2_refused).0,
            &s2_refused["error"]["data"]["retryable"],
            refusals_429.load(Ordering::SeqCst),
        ),
        (json!("cdp_url_unreachable"), &json!(true), 1),
        "{s2_refused}"
    );

    // 3. Run 2 retries while Run 1 still holds its Session: Politeness holds
    //    Run 2 waiting for a slot (zero additional 429s sent to the provider).
    run2.next_id += 1;
    let retry_id = run2.next_id;
    run2.engine.send(&json!({
        "jsonrpc": "2.0",
        "id": retry_id,
        "method": "run.new_session",
        "params": {
            "run_id": "provider-run-2",
            "source": { "kind": "cdp_url", "url": provider_url, "exclusive": true },
        },
    }));

    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        refusals_429.load(Ordering::SeqCst),
        1,
        "run 2 must wait on Politeness rather than hitting the provider with another 429"
    );

    // 4. Run 1 closes its Session -> Run 2 wakes and opens cleanly.
    let closed = run1.call(
        "session.close",
        &json!({ "session_id": s1["result"]["session_id"] }),
    );
    assert!(closed["error"].is_null(), "session.close failed: {closed}");
    let s2_opened = loop {
        let message = run2.engine.next().expect("run 2 answer");
        if message["id"] == json!(retry_id) {
            break message;
        }
    };
    run2.finish("provider-run-2");
    run1.finish("provider-run-1");
    lent.stop();

    assert!(
        s2_opened["result"]["session_id"].is_string(),
        "run 2 must open once run 1 releases its slot: {s2_opened}"
    );
    assert_eq!(
        refusals_429.load(Ordering::SeqCst),
        1,
        "provider must see zero additional 429 refusals after ceiling was learned"
    );
}

/// Borrowing a single Chromium browser via `http://127.0.0.1:<port>` claims
/// the reached `/devtools/browser/<id>` instance in `borrowed_browsers`: a
/// second Run attempting either `http://127.0.0.1:<port>` or its discovered
/// `ws://127.0.0.1:<port>/devtools/browser/<id>` fails with
/// `browser_borrowed` until Run 1 finishes, after which Run 2 succeeds
/// (ADR 0056; #743).
///
/// Covers: `story:5-71`, `error:browser_borrowed`, `operation:run.new_session`
#[test]
fn second_run_borrowing_same_http_cdp_url_or_mixed_http_and_ws_raises_browser_borrowed() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let lent = Lent::start(&env, &cache);
    let chrome_port = url::Url::parse(&lent.cdp_url).unwrap().port().unwrap();
    let http_cdp_url = format!("http://127.0.0.1:{chrome_port}");

    let mut program = Program::start(&env, &cache, Surface::SdkTypescript);
    program.run("http-borrow-1", &[]);
    program.run("http-borrow-2", &[]);

    // 1. Run 1 borrows via `http://127.0.0.1:<port>` -> succeeds.
    let s1 = program.borrow("http-borrow-1", &http_cdp_url);
    assert!(
        s1["result"]["session_id"].is_string(),
        "run 1 must borrow via http:// cdp_url: {s1}"
    );

    // 2. Run 2 borrowing the same browser via `http://127.0.0.1:<port>` fails with `browser_borrowed`.
    let s2_http = program.borrow("http-borrow-2", &http_cdp_url);
    assert_eq!(
        error(&s2_http).0,
        json!("browser_borrowed"),
        "second run via http:// must fail with browser_borrowed: {s2_http}"
    );

    // 3. Run 2 borrowing the same browser via `ws://.../devtools/browser/<id>` also fails with `browser_borrowed`.
    let s2_ws = program.borrow("http-borrow-2", &lent.cdp_url);
    assert_eq!(
        error(&s2_ws).0,
        json!("browser_borrowed"),
        "second run via ws:// must fail with browser_borrowed: {s2_ws}"
    );

    // 4. Once Run 1 finishes, Run 2 can borrow via `http://127.0.0.1:<port>`.
    let finished1 = program.call("run.finish", &json!({ "run_id": "http-borrow-1" }));
    assert!(
        finished1["error"].is_null(),
        "run.finish 1 failed: {finished1}"
    );
    let s2_after = program.borrow("http-borrow-2", &http_cdp_url);
    assert!(
        s2_after["result"]["session_id"].is_string(),
        "run 2 must succeed once run 1 finishes: {s2_after}"
    );

    program.finish("http-borrow-2");
    lent.stop();
}

/// When a `cdp_url` WebSocket upgrades and fails post-upgrade verification
/// (`Target.getBrowserContexts` refused -> `cdp_url_not_browser`), the engine
/// closes the client WebSocket immediately rather than leaking it until Run end.
///
/// Covers: `story:5-71`, `error:cdp_url_not_browser`, `operation:run.new_session`
#[test]
fn cdp_url_failed_post_upgrade_verification_closes_websocket_immediately() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ws_port = listener.local_addr().unwrap().port();
    let (closed_tx, closed_rx) = std::sync::mpsc::channel::<()>();

    std::thread::spawn(move || {
        let Ok((stream, _)) = listener.accept() else {
            return;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let Ok(mut ws) = tungstenite::accept(stream) else {
            return;
        };
        if let Ok(tungstenite::Message::Text(text)) = ws.read()
            && let Ok(cmd) = serde_json::from_str::<Value>(&text)
        {
            let reply = json!({
                "id": cmd["id"],
                "error": {
                    "code": -32601,
                    "message": "'Target.getBrowserContexts' wasn't found",
                }
            });
            let _ = ws.send(tungstenite::Message::Text(reply.to_string().into()));
        }
        // Wait for the client to close the WebSocket before Run finishes.
        loop {
            match ws.read() {
                Ok(tungstenite::Message::Close(_)) | Err(_) => {
                    let _ = closed_tx.send(());
                    break;
                }
                Ok(_) => {}
            }
        }
    });

    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let mut program = Program::start(&env, &cache, Surface::SdkTypescript);
    program.run("ws-cleanup-run", &[]);

    let refused = program.borrow(
        "ws-cleanup-run",
        &format!("ws://127.0.0.1:{ws_port}/devtools/browser/fake"),
    );
    assert_eq!(error(&refused).0, json!("cdp_url_not_browser"), "{refused}");

    // Run is still alive; server must observe WebSocket close immediately.
    assert!(
        closed_rx.recv_timeout(Duration::from_secs(3)).is_ok(),
        "failed post-upgrade verification must close the WebSocket before Run finishes"
    );

    program.finish("ws-cleanup-run");
}

/// Cross-origin `/json/version` discovery refuses forwarding Secret `headers`
/// to a different host/port, and `https://`/`wss://` against a plain-TCP
/// listener returns `cdp_url_unreachable` with `failure: "tls_failed"`.
///
/// Covers: `story:5-71`, `error:cdp_url_not_browser`, `error:cdp_url_unreachable`
#[test]
fn cdp_url_cross_origin_secret_header_refusal_and_tls_failed() {
    // Host 2: target that must NEVER receive a connection or Secret canary.
    let host2_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let host2_port = host2_listener.local_addr().unwrap().port();
    let host2_hits = Arc::new(AtomicUsize::new(0));
    let host2_hits_bg = Arc::clone(&host2_hits);
    std::thread::spawn(move || {
        for stream in host2_listener.incoming().map_while(Result::ok) {
            host2_hits_bg.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });

    // Host 1: serves `/json/version` pointing to host2's port.
    let host1_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let host1_port = host1_listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut stream in host1_listener.incoming().map_while(Result::ok) {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let body = format!(
                r#"{{"Browser":"HeadlessChrome/136.0.0.0","webSocketDebuggerUrl":"ws://127.0.0.1:{host2_port}/devtools/browser/evil"}}"#
            );
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });

    // Plain-TCP listener for TLS failure check (`https://` and `wss://`).
    let plain_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let plain_port = plain_listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut stream in plain_listener.incoming().map_while(Result::ok) {
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\nnot-tls");
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    });

    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let canary = "cross-origin-secret-canary-do-not-forward";
    let mut program = Program::start_with_env(
        &env,
        &cache,
        Surface::SdkTypescript,
        &[("TEST_CROSS_ORIGIN_CANARY", canary)],
    );
    program.run("security-probes", &[]);

    // 1. Cross-origin `/json/version` with Secret headers is refused before dialing host2.
    let cross_origin = program.call(
        "run.new_session",
        &json!({
            "run_id": "security-probes",
            "source": {
                "kind": "cdp_url",
                "url": format!("http://127.0.0.1:{host1_port}"),
                "headers": { "X-Api-Key": "env:TEST_CROSS_ORIGIN_CANARY" },
            },
        }),
    );
    assert_eq!(
        error(&cross_origin).0,
        json!("cdp_url_not_browser"),
        "cross-origin discovery with headers must be refused: {cross_origin}"
    );
    assert_eq!(
        host2_hits.load(Ordering::SeqCst),
        0,
        "host2 must never be contacted or receive Secret headers"
    );

    // 2. `https://` and `wss://` against plain-TCP listener fail with `tls_failed`.
    for url in [
        format!("https://127.0.0.1:{plain_port}"),
        format!("wss://127.0.0.1:{plain_port}/connect"),
    ] {
        let tls_err = program.borrow("security-probes", &url);
        let (code, details) = error(&tls_err);
        assert_eq!(
            (code, &details["failure"]),
            (json!("cdp_url_unreachable"), &json!("tls_failed")),
            "expected tls_failed for {url}: {tls_err}"
        );
    }

    program.finish("security-probes");
}

#[test]
fn single_slot_cdp_proxy_releases_slot_on_client_eof_when_upstream_lingers() {
    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

    // Stand-in upstream that reads the first request and lingers without
    // closing its write half, matching macOS Chromium when a client disconnects
    // abruptly without a WebSocket close frame.
    let stop_upstream = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_for_thread = Arc::clone(&stop_upstream);
    let upstream_thread = std::thread::spawn(move || {
        let mut held = Vec::new();
        for index in 0..2 {
            let Ok((mut stream, _)) = upstream.accept() else {
                break;
            };
            if stop_for_thread.load(Ordering::SeqCst) {
                break;
            }
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut request_head = Vec::new();
            let mut buf = [0u8; 1024];
            while !request_head.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request_head.extend_from_slice(&buf[..n]),
                }
            }
            let _ = accepted_tx.send(index);
            if index == 1 {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                let _ = stream.flush();
            }
            held.push(stream);
        }
        let _ = done_rx.recv_timeout(Duration::from_secs(5));
        drop(held);
    });

    let (proxy_port, refusals_429) = start_single_slot_cdp_proxy(&format!(
        "ws://127.0.0.1:{upstream_port}/devtools/browser/test"
    ));

    // First client opens the single slot and disconnects abruptly (EOF).
    {
        let mut first = TcpStream::connect(("127.0.0.1", proxy_port)).unwrap();
        first
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
        first.flush().unwrap();
        assert_eq!(accepted_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 0);
    }

    // Give the proxy thread a brief window to observe client EOF and drop ActiveSlotGuard.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let second_response = loop {
        let mut second = TcpStream::connect(("127.0.0.1", proxy_port)).unwrap();
        second
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        second
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
        second.flush().unwrap();
        let mut buf = [0u8; 256];
        let n = second.read(&mut buf).unwrap_or(0);
        let response = String::from_utf8_lossy(&buf[..n]).into_owned();
        if response.starts_with("HTTP/1.1 200") || std::time::Instant::now() >= deadline {
            break response;
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    stop_upstream.store(true, Ordering::SeqCst);
    let _ = TcpStream::connect(("127.0.0.1", upstream_port));
    let _ = done_tx.send(());
    let _ = upstream_thread.join();

    assert!(
        second_response.starts_with("HTTP/1.1 200"),
        "expected slot to be released immediately after first client EOF, got: {second_response:?} (429s={})",
        refusals_429.load(Ordering::SeqCst)
    );
}
