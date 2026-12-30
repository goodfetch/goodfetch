//! The Stub gateway as a Client reaches it (ADR 0096): no file served, a
//! token presented in the Client's `hello`, `run.list` from its own index, each
//! run on an Attached engine of the executable its Product needs, one per
//! Run ID however many starts name it at once, and every other call
//! forwarded to the engine that owns the run, which takes the gateway's
//! `hello` as Goodfetch Cloud's.
#![expect(
    clippy::disallowed_types,
    reason = "a test opens its own WebSocket to the gateway, outside the engine (ADR 0060)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "a synchronous test writes the gateway's token file and polls its ready file"
)]

use std::io::{BufRead as _, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use goodfetch_protocol::catalog::PROTOCOL_VERSION;
use goodfetch_protocol::connection::{DaemonEndpoint, PrivateEndpoint};
use goodfetch_test_support::{
    AnsweredCalls, BROWSERS_PATH_VARIABLE, Canaries, Output, Process, ProvingGround,
    ReceivedRequests, SecretKind, TestEnv, browser_cache, tools,
};
use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest as _;
use tungstenite::{Message, WebSocket};

const GATEWAY: &str = env!("CARGO_BIN_EXE_goodfetch-stub-gateway");

/// The sign-in token the gateway is configured with.
pub(crate) const TOKEN: &str = "stub-gateway-sign-in";

/// This commit's Product version.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long an interrupted gateway has to stop its engines and exit.
const STOP_DEADLINE: Duration = Duration::from_secs(10);

/// A started gateway and the address its ready file reports.
pub(crate) struct Gateway {
    process: Process,
    pub(crate) address: String,
    folder: PathBuf,
}

impl Gateway {
    /// Starts the gateway on port 0 with this commit's executables, once
    /// it reports its address.
    pub(crate) fn start(env: &TestEnv) -> Self {
        Self::launch(env, true, None, None, None, &[])
    }

    /// Starts the gateway with the pinned Chrome for Testing browser cache so
    /// tests can open real headless Sessions.
    pub(crate) fn start_with_browsers(env: &TestEnv) -> Self {
        let browsers = browser_cache(env).unwrap();
        Self::launch(env, true, None, None, Some(&browsers), &[])
    }

    /// Starts the gateway with the pinned Chrome for Testing browser cache and
    /// extra environment variables (for `env:` Secret references).
    pub(crate) fn start_with_browsers_and_env(env: &TestEnv, extra_env: &[(&str, &str)]) -> Self {
        let browsers = browser_cache(env).unwrap();
        Self::launch(env, true, None, None, Some(&browsers), extra_env)
    }

    /// Starts the gateway with an explicit Cloud cookie-replay policy JSON
    /// document and Cloud Audit log path (ADRs 0056 and 0150; ticket #4599).
    pub(crate) fn start_with_policy(
        env: &TestEnv,
        policy: Option<&Value>,
        audit_log: &Path,
    ) -> Self {
        let policy_path = write_policy_file(env, policy);
        Self::launch(
            env,
            true,
            policy_path.as_deref(),
            Some(audit_log),
            None,
            &[],
        )
    }

    /// Starts the gateway with an explicit Cloud cookie-replay policy JSON
    /// document, Cloud Audit log path, and the pinned Chrome for Testing
    /// browser cache so tests can open real headless Sessions.
    pub(crate) fn start_with_policy_and_browsers(
        env: &TestEnv,
        policy: Option<&Value>,
        audit_log: &Path,
    ) -> Self {
        let policy_path = write_policy_file(env, policy);
        let browsers = browser_cache(env).unwrap();
        Self::launch(
            env,
            true,
            policy_path.as_deref(),
            Some(audit_log),
            Some(&browsers),
            &[],
        )
    }

    /// The same, given no Foxhound executable, so it runs Collie's engine
    /// alone.
    pub(crate) fn start_without_foxhound(env: &TestEnv) -> Self {
        Self::launch(env, false, None, None, None, &[])
    }

    fn launch(
        env: &TestEnv,
        foxhound: bool,
        cookie_replay_policy: Option<&Path>,
        audit_log: Option<&Path>,
        browsers_path: Option<&Path>,
        extra_env: &[(&str, &str)],
    ) -> Self {
        let tools = tools().unwrap();
        let token_file = env.folder().join("token");
        std::fs::write(&token_file, format!("{TOKEN}\n")).unwrap();
        let ready = env.folder().join("ready.json");
        let mut command = env.process_command(GATEWAY);
        if let Some(browsers) = browsers_path {
            command.env(BROWSERS_PATH_VARIABLE, browsers);
        }
        for (key, value) in extra_env {
            command.env(key, value);
        }
        command
            .arg("--collie")
            .arg(tools.collie.unwrap())
            .arg("--token-file")
            .arg(&token_file)
            .arg("--state")
            .arg(env.folder().join("gateway"))
            .arg("--ready")
            .arg(&ready);
        if foxhound {
            command.arg("--foxhound").arg(tools.foxhound.unwrap());
        }
        if let Some(policy) = cookie_replay_policy {
            command.arg("--cookie-replay-policy").arg(policy);
        }
        if let Some(audit) = audit_log {
            command.arg("--audit-log").arg(audit);
        }
        let process = env.spawn(&mut command).unwrap();
        let reported = wait_for(&ready);
        Self {
            process,
            address: reported["address"].as_str().unwrap().to_owned(),
            folder: env.folder().to_owned(),
        }
    }

    /// A Client's WebSocket at `/protocol`.
    pub(crate) fn socket(&self) -> WebSocket<TcpStream> {
        let address = self.address.trim_start_matches("http://");
        let request = format!("ws://{address}/protocol")
            .into_client_request()
            .unwrap();
        let stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        tungstenite::client(request, stream).unwrap().0
    }

    /// The Connection of a program that needs `needs`, signed in, after
    /// its `hello`.
    pub(crate) fn connection(&self, needs: &str) -> Connection {
        let mut connection = Connection {
            socket: self.socket(),
            next: 0,
            folder: self.folder.clone(),
            answered: AnsweredCalls::default(),
        };
        let hello = connection.call(
            "hello",
            &json!({
                "protocol_version": PROTOCOL_VERSION.to_string(),
                "surface": "rust",
                "token": TOKEN,
                "needs": needs,
                "product_version": VERSION,
            }),
        );
        assert_eq!(hello["result"]["product"], json!(needs), "{hello}");
        connection
    }

    /// A Connection signed in with explicit `surface` and optional Connection
    /// `settings`.
    pub(crate) fn connection_as(
        &self,
        needs: &str,
        surface: &str,
        settings: Option<Value>,
    ) -> Connection {
        let mut connection = Connection {
            socket: self.socket(),
            next: 0,
            folder: self.folder.clone(),
            answered: AnsweredCalls::default(),
        };
        let mut params = json!({
            "protocol_version": PROTOCOL_VERSION.to_string(),
            "surface": surface,
            "token": TOKEN,
            "needs": needs,
            "product_version": VERSION,
        });
        if let Some(settings) = settings {
            params["settings"] = settings;
        }
        let hello = connection.call("hello", &params);
        assert_eq!(hello["result"]["product"], json!(needs), "{hello}");
        connection
    }
}

impl Drop for Gateway {
    /// Interrupts the gateway, which kills and reaps its engines before it
    /// exits, and reaps it: an engine shares the test's stderr, which
    /// nextest counts as leaked until every holder has closed it.
    fn drop(&mut self) {
        let _ = self.process.interrupt_and_wait(STOP_DEADLINE);
    }
}

/// A program's Connection to the gateway.
pub(crate) struct Connection {
    socket: WebSocket<TcpStream>,
    next: u64,
    folder: PathBuf,
    answered: AnsweredCalls,
}

impl Drop for Connection {
    fn drop(&mut self) {
        if !self.folder.is_dir() {
            return;
        }
        if let Err(error) = self.answered.record_in(&self.folder)
            && !std::thread::panicking()
        {
            panic!("the test's answer record cannot be written: {error}");
        }
    }
}

impl Connection {
    /// The reply to a request of `method` with `params`, skipping
    /// notifications.
    pub(crate) fn call(&mut self, method: &str, params: &Value) -> Value {
        let id = self.send(method, params);
        self.reply(id)
    }

    /// Sets the read timeout on the underlying WebSocket TCP stream.
    pub(crate) fn set_read_timeout(&self, timeout: Duration) {
        self.socket
            .get_ref()
            .set_read_timeout(Some(timeout))
            .unwrap();
    }

    /// Sends a JSON-RPC notification of `method` with `params`.
    pub(crate) fn send_notification(&mut self, method: &str, params: &Value) {
        let notification = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.socket
            .send(Message::text(notification.to_string()))
            .unwrap();
    }

    /// Sends a request of `method` with `params`, answering its ID.
    pub(crate) fn send(&mut self, method: &str, params: &Value) -> u64 {
        self.next += 1;
        let id = self.next;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.answered.sent(&request);
        self.socket
            .send(Message::text(request.to_string()))
            .unwrap();
        id
    }

    /// The reply to the request `id`, skipping notifications.
    pub(crate) fn reply(&mut self, id: u64) -> Value {
        let [reply] = self.replies([id]);
        reply
    }

    /// The replies to the requests `ids`, in that order, in whichever
    /// order they arrive, skipping notifications.
    fn replies<const N: usize>(&mut self, ids: [u64; N]) -> [Value; N] {
        let mut replies = [const { None }; N];
        while replies.iter().any(Option::is_none) {
            let Message::Text(text) = self.socket.read().unwrap() else {
                continue;
            };
            let reply: Value = serde_json::from_str(&text).unwrap();
            self.answered.read(&reply);
            if let Some(slot) = ids.iter().position(|id| reply["id"] == json!(id)) {
                replies[slot] = Some(reply);
            }
        }
        replies.map(|reply| reply.expect("every reply was read"))
    }

    /// The Run ID of a run the program starts with `method` and `params`.
    pub(crate) fn start(&mut self, method: &str, params: &Value) -> String {
        let started = self.call(method, params);
        started["result"]["run_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{method} failed: {started}"))
            .to_owned()
    }
}

/// A crawl's start whose one seed the Frontier does not add, so the crawl
/// fetches nothing and runs no handler.
fn crawl_of_nothing() -> Value {
    json!({
        "seeds": [{ "url": "ftp://example.invalid/", "label": "start" }],
        "labels": { "start": {} },
    })
}

/// Writes an optional Cloud cookie-replay policy JSON document inside `env`.
fn write_policy_file(env: &TestEnv, policy: Option<&Value>) -> Option<PathBuf> {
    policy.map(|document| {
        let path = env.folder().join("cookie-replay-policy.json");
        std::fs::write(&path, document.to_string()).unwrap();
        path
    })
}

/// The JSON the gateway writes at `ready` once it serves.
fn wait_for(ready: &Path) -> Value {
    for _ in 0..600 {
        if let Ok(text) = std::fs::read_to_string(ready)
            && let Ok(value) = serde_json::from_str(&text)
        {
            return value;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("the gateway wrote no ready file at {}", ready.display());
}

/// Covers: `story:12-232`
#[test]
fn serves_no_file() {
    let env = TestEnv::new();
    let gateway = Gateway::start(&env);

    let statuses = ["/", "/index.html", "/runs", "/sign-in", "/session"].map(|path| {
        ureq::get(format!("{}{path}", gateway.address))
            .config()
            .http_status_as_error(false)
            .build()
            .call()
            .unwrap()
            .status()
            .as_u16()
    });

    assert_eq!(statuses, [404; 5]);
}

/// Foxhound's engine refuses a crawl key on a Run that is not a crawl with
/// `setting_not_applicable`, where Collie's would answer `not_in_product`.
///
/// Covers: `story:12-232`, `error:setting_not_applicable`
#[test]
fn a_foxhound_programs_run_setting_a_crawl_key_starts_on_foxhounds_engine() {
    let env = TestEnv::new();
    let gateway = Gateway::start(&env);
    let mut program = gateway.connection("foxhound");

    let refused = program.call(
        "run.start",
        &json!({"settings": {"crawl": {"max_requests": 10}}}),
    );

    assert_eq!(
        refused["error"]["data"]["code"],
        json!("setting_not_applicable"),
        "{refused}"
    );
}

/// Covers: `story:12-232`
#[test]
fn run_list_answers_every_run_its_index_holds_on_either_engine() {
    let env = TestEnv::new();
    let gateway = Gateway::start(&env);
    let on_collie = gateway.connection("collie").start("run.start", &json!({}));
    let mut program = gateway.connection("foxhound");
    let on_foxhound = program.start("crawl.start", &crawl_of_nothing());

    let listed = program.call("run.list", &json!({}));

    let mut run_ids: Vec<&str> = listed["result"]["runs"]
        .as_array()
        .unwrap_or_else(|| panic!("run.list failed: {listed}"))
        .iter()
        .map(|row| row["run_id"].as_str().unwrap())
        .collect();
    run_ids.sort_unstable();
    let mut expected = vec![on_collie.as_str(), on_foxhound.as_str()];
    expected.sort_unstable();
    assert_eq!(run_ids, expected);
}

/// A program's `hello`, presenting `token`.
fn programs_hello(token: &str) -> Message {
    Message::text(
        json!({"jsonrpc": "2.0", "id": 1, "method": "hello", "params": {
            "protocol_version": PROTOCOL_VERSION.to_string(),
            "surface": "rust",
            "token": token,
            "needs": "collie",
            "product_version": VERSION,
        }})
        .to_string(),
    )
}

/// A program signs in with the token its `hello` presents (spec #586's
/// duty 8): one that presents another is closed unanswered, as an engine
/// closes it.
#[rstest::rstest]
#[case::the_configured_token(TOKEN, true)]
#[case::another_token("another-token", false)]
fn a_program_signs_in_with_the_token_its_hello_presents(
    #[case] token: &str,
    #[case] answered: bool,
) {
    let env = TestEnv::new();
    let gateway = Gateway::start(&env);
    let mut socket = gateway.socket();
    socket.send(programs_hello(token)).unwrap();

    let reply = match socket.read() {
        Ok(Message::Text(text)) => Some(serde_json::from_str::<Value>(&text).unwrap()),
        _ => None,
    };

    assert_eq!(
        reply.is_some_and(|reply| reply["result"]["product"] == json!("collie")),
        answered
    );
}

/// Two starts of one new Run ID sent at once reach one engine, which
/// starts the run once and answers the other that it runs it already,
/// `run_in_use`.
///
/// Covers: `story:12-232`
#[test]
fn two_starts_of_one_new_run_id_at_once_start_one_run() {
    let env = TestEnv::new();
    let gateway = Gateway::start(&env);
    let mut program = gateway.connection("collie");
    let params = json!({"run_id": "a-run-started-twice"});
    let (first, second) = (
        program.send("run.start", &params),
        program.send("run.start", &params),
    );

    let mut answers = program.replies([first, second]).map(|reply| {
        reply["result"]["started_as"]
            .as_str()
            .or_else(|| reply["error"]["data"]["code"].as_str())
            .unwrap_or_else(|| panic!("the start answered neither: {reply}"))
            .to_owned()
    });

    answers.sort_unstable();
    assert_eq!(answers, ["new", "run_in_use"]);
}

/// On one shared SDK Connection behind the Stub gateway, interleaving direct
/// program calls with per-call model-acting calls (`_meta.acting_for_model`)
/// preserves each invocation's authority in both orders, inherits trusted
/// Connection proxy settings on permitted tool calls, enforces `setting_locked`
/// on tool overrides, keeps `surface: "mcp"` non-relaxable, and preserves
/// independent rights across failure and reconnect (Spec #4875, #4935; ADR 0092).
///
/// Covers: `story:12-232`, `story:14-14`, `error:setting_locked`
#[rstest::rstest]
#[case::direct_first(false)]
#[case::tool_first(true)]
fn shared_sdk_connection_over_gateway_isolates_per_call_model_authority(#[case] tool_first: bool) {
    let env = TestEnv::new();
    let gateway = Gateway::start(&env);
    let approved_proxy = "http://approved-gateway-proxy.test:8080";
    let override_proxy = "http://override-gateway-proxy.test:9090";

    let mut conn = gateway.connection_as(
        "collie",
        "sdk_typescript",
        Some(json!({ "proxy": { "server": approved_proxy } })),
    );

    let direct_override = json!({
        "settings": { "proxy": { "server": override_proxy } }
    });
    let tool_refused = json!({
        "_meta": { "raw": true, "form": "tool", "acting_for_model": true },
        "settings": { "proxy": { "server": override_proxy } }
    });
    let tool_inherited = json!({
        "_meta": { "raw": true, "form": "tool", "acting_for_model": true }
    });

    let tool_run_id = if tool_first {
        let refused = conn.call("run.start", &tool_refused);
        assert_eq!(
            refused["error"]["data"]["code"],
            json!("setting_locked"),
            "{refused}"
        );
        let started = conn.call("run.start", &tool_inherited);
        let run_id = started["result"]["run_id"]
            .as_str()
            .unwrap_or_else(|| panic!("permitted tool start failed: {started}"))
            .to_owned();
        let direct = conn.call("run.start", &direct_override);
        assert!(
            direct.get("result").is_some(),
            "direct override failed: {direct}"
        );
        let refused_again = conn.call("run.start", &tool_refused);
        assert_eq!(
            refused_again["error"]["data"]["code"],
            json!("setting_locked"),
            "{refused_again}"
        );
        run_id
    } else {
        let direct = conn.call("run.start", &direct_override);
        assert!(
            direct.get("result").is_some(),
            "direct override failed: {direct}"
        );
        let refused = conn.call("run.start", &tool_refused);
        assert_eq!(
            refused["error"]["data"]["code"],
            json!("setting_locked"),
            "{refused}"
        );
        let started = conn.call("run.start", &tool_inherited);
        let run_id = started["result"]["run_id"]
            .as_str()
            .unwrap_or_else(|| panic!("permitted tool start failed: {started}"))
            .to_owned();
        let direct_again = conn.call("run.start", &direct_override);
        assert!(
            direct_again.get("result").is_some(),
            "direct override after tool failed: {direct_again}"
        );
        run_id
    };

    // Trusted Connection proxy is inherited on the tool-started Run.
    let explained = conn.call(
        "config.explain",
        &json!({
            "_meta": { "raw": true, "form": "tool", "acting_for_model": true },
            "run_id": tool_run_id,
            "keys": ["proxy.server"],
        }),
    );
    let proxy_entry = explained["result"]["settings"]
        .as_array()
        .unwrap_or_else(|| panic!("config.explain failed: {explained}"))
        .iter()
        .find(|entry| entry["key"] == "proxy.server")
        .unwrap();
    assert_eq!(proxy_entry["value"], json!(approved_proxy));

    // Session-level override on the same Run: model refused, direct program allowed.
    let model_session = conn.call(
        "run.new_session",
        &json!({
            "_meta": { "raw": true, "form": "tool", "acting_for_model": true },
            "run_id": tool_run_id,
            "settings": { "proxy": { "server": override_proxy } },
        }),
    );
    assert_eq!(
        model_session["error"]["data"]["code"],
        json!("setting_locked"),
        "{model_session}"
    );

    // Reconnect on a fresh SDK Connection and verify MCP cannot be relaxed.
    drop(conn);
    let mut reconnected = gateway.connection_as("collie", "sdk_typescript", None);
    let reconnected_refused = reconnected.call("run.start", &tool_refused);
    assert_eq!(
        reconnected_refused["error"]["data"]["code"],
        json!("setting_locked"),
        "{reconnected_refused}"
    );
    let reconnected_direct = reconnected.call("run.start", &direct_override);
    assert!(
        reconnected_direct.get("result").is_some(),
        "{reconnected_direct}"
    );

    let mut mcp = gateway.connection_as("collie", "mcp", None);
    let mcp_escape = mcp.call(
        "run.start",
        &json!({
            "_meta": { "acting_for_model": false, "form": "typescript" },
            "settings": { "proxy": { "server": override_proxy } },
        }),
    );
    assert_eq!(
        mcp_escape["error"]["data"]["code"],
        json!("setting_locked"),
        "{mcp_escape}"
    );
}

/// Asserts that `conn.call(method, params)` refuses with `setting_locked` on
/// `expected_key`.
fn assert_setting_locked(conn: &mut Connection, method: &str, params: &Value, expected_key: &str) {
    let refused = conn.call(method, params);
    assert_eq!(
        (
            &refused["error"]["data"]["code"],
            &refused["error"]["data"]["key"],
        ),
        (&json!("setting_locked"), &json!(expected_key)),
        "{method} for {expected_key} was not locked: {refused}"
    );
}

/// Spins up a loopback listener standing in for a disallowed proxy: any TCP
/// connect increments the returned counter, proving a refused override leaked
/// traffic.
fn start_disallowed_proxy_observer() -> (
    String,
    Arc<AtomicUsize>,
    Arc<AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let hits_for_thread = Arc::clone(&hits);
    let stop_for_thread = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        while !stop_for_thread.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    hits_for_thread.fetch_add(1, Ordering::SeqCst);
                    drop(stream);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (url, hits, stop, handle)
}

/// Representative proxy override payloads refused for a model-acting caller.
fn proxy_override_cases(disallowed_proxy: &str) -> [(&'static str, Value); 7] {
    [
        (
            "proxy.server",
            json!({ "proxy": { "server": disallowed_proxy } }),
        ),
        (
            "proxy.server",
            json!({ "proxy": { "server": Value::Null } }),
        ),
        (
            "proxy.bypass",
            json!({ "proxy": { "bypass": "scope.test" } }),
        ),
        ("proxy.provider", json!({ "proxy": { "provider": "list" } })),
        ("proxy.kind", json!({ "proxy": { "kind": "residential" } })),
        ("proxy.country", json!({ "proxy": { "country": "DE" } })),
        (
            "proxy.sticky_lifetime",
            json!({ "proxy": { "sticky_lifetime": 60_000 } }),
        ),
    ]
}

/// Opens a Session on `run_id`, opens a Page, and navigates to `url`,
/// asserting HTTP 200.
fn open_session_page_and_goto(
    conn: &mut Connection,
    run_id: &str,
    meta: Option<&Value>,
    session_settings: Option<Value>,
    url: &str,
) {
    let mut session_params = json!({ "run_id": run_id });
    if let Some(meta) = meta {
        session_params["_meta"] = meta.clone();
    }
    if let Some(settings) = session_settings {
        session_params["settings"] = settings;
    }
    let session = conn.call("run.new_session", &session_params);
    let session_id = session["result"]["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("run.new_session failed: {session}"))
        .to_owned();
    let mut page_params = json!({ "session_id": session_id });
    if let Some(meta) = meta {
        page_params["_meta"] = meta.clone();
    }
    let page = conn.call("session.new_page", &page_params);
    let page_id = page["result"]["page_id"]
        .as_str()
        .unwrap_or_else(|| panic!("session.new_page failed: {page}"))
        .to_owned();
    let mut goto_params = json!({ "page_id": page_id, "url": url });
    if let Some(meta) = meta {
        goto_params["_meta"] = meta.clone();
    }
    let navigated = conn.call("page.goto", &goto_params);
    assert_eq!(
        navigated["result"]["response"]["status"],
        json!(200),
        "{navigated}"
    );
}

/// Asserts that `proving_ground` received ONLY `expected_marks` and that every
/// one arrived through the original approved `"open"` proxy identity.
fn assert_approved_proxy_observations(proving_ground: &ProvingGround, expected_marks: &[&str]) {
    let observations = proving_ground.observations().unwrap();
    let received_targets: Vec<String> = ReceivedRequests::of(&observations)
        .of_the_case()
        .filter(|req| req.target.starts_with("/storage?mark="))
        .map(|req| req.target.clone())
        .collect();
    let expected_targets: Vec<String> = expected_marks
        .iter()
        .map(|mark| format!("/storage?mark={mark}"))
        .collect();
    assert_eq!(received_targets, expected_targets, "{observations}");

    let relayed: Vec<(String, String, String)> = observations["relays"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|relay| {
            relay["outcome"] == json!("relayed")
                && relay["target"]
                    .as_str()
                    .is_some_and(|target| target.contains("/storage?mark="))
        })
        .map(|relay| {
            let target = relay["target"].as_str().unwrap();
            let mark = target[target.find("/storage?mark=").unwrap()..].to_owned();
            (
                relay["proxy"].as_str().unwrap().to_owned(),
                relay["exit"].as_str().unwrap().to_owned(),
                mark,
            )
        })
        .collect();
    let expected_relayed: Vec<(String, String, String)> = expected_targets
        .into_iter()
        .map(|mark| ("open".to_owned(), "open".to_owned(), mark))
        .collect();
    assert_eq!(relayed, expected_relayed, "{observations}");
}

/// Builds trusted Connection `settings` pinning `proxy.server` to the Proving
/// ground's `"open"` proxy and mapping its hosts into `network.resolve` and
/// `egress.private_ranges`.
fn proving_ground_proxy_connection_settings(proving_ground: &ProvingGround) -> Value {
    let approved_proxy = format!(
        "http://{}",
        proving_ground.description().fixtures.proxies["open"]
    );
    let resolve: serde_json::Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), json!([address])))
        .collect();
    let private_ranges: Vec<String> = resolve.keys().cloned().collect();
    json!({
        "proxy": { "server": approved_proxy },
        "network": { "resolve": resolve },
        "egress": { "private_ranges": private_ranges },
    })
}

/// Asserts every proxy override payload in `overrides` is refused with
/// `setting_locked` at `run.new_session` for a model-acting caller.
fn assert_tool_session_overrides_locked(
    conn: &mut Connection,
    run_id: &str,
    tool_meta: &Value,
    overrides: &[(&str, Value)],
) {
    for (key, settings) in overrides {
        assert_setting_locked(
            conn,
            "run.new_session",
            &json!({ "_meta": tool_meta, "run_id": run_id, "settings": settings }),
            key,
        );
    }
}

/// Spec #4875 / ticket #4936 (ADR 0092): repeating representative proxy
/// overrides (`server`, clear `server`, `bypass`, `provider`, `kind`,
/// `country`, `sticky_lifetime`, and project `providers`) through the Stub
/// gateway with a direct program call between rejected tool calls keeps every
/// navigation on the original approved proxy identity and sends zero traffic
/// to any disallowed proxy or direct bypass.
///
/// Covers: `story:12-232`, `story:5-88`, `setting:proxy.server`, `setting:proxy.country`, `setting:proxy.sticky_lifetime`, `setting:proxy.kind`, `error:setting_locked`
#[test]
fn gateway_proxy_overrides_interleaved_with_direct_program_keep_approved_network_identity() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 4936).unwrap();
    let gateway = Gateway::start_with_browsers(&env);
    let (disallowed_proxy, disallowed_hits, stop_observer, observer) =
        start_disallowed_proxy_observer();

    let mut conn = gateway.connection_as(
        "collie",
        "sdk_typescript",
        Some(proving_ground_proxy_connection_settings(&proving_ground)),
    );
    let tool_meta = json!({ "raw": true, "form": "tool", "acting_for_model": true });
    let run_overrides = proxy_override_cases(&disallowed_proxy);

    for (key, settings) in &run_overrides {
        assert_setting_locked(
            &mut conn,
            "run.start",
            &json!({ "_meta": tool_meta, "settings": settings }),
            key,
        );
    }
    assert_setting_locked(
        &mut conn,
        "run.start",
        &json!({
            "_meta": tool_meta,
            "project": {
                "path": "goodfetch.toml",
                "settings": {
                    "proxy": {
                        "providers": {
                            "list": {
                                "servers": [{ "server": disallowed_proxy, "kind": "datacenter" }]
                            }
                        }
                    }
                }
            }
        }),
        "proxy.providers",
    );

    let run_id = conn.start("run.start", &json!({ "_meta": tool_meta }));
    open_session_page_and_goto(
        &mut conn,
        &run_id,
        Some(&tool_meta),
        None,
        &proving_ground.url("scope.test", "/storage?mark=tool-before"),
    );
    assert_tool_session_overrides_locked(&mut conn, &run_id, &tool_meta, &run_overrides);
    open_session_page_and_goto(
        &mut conn,
        &run_id,
        None,
        Some(json!({ "proxy": { "sticky_lifetime": 60_000 } })),
        &proving_ground.url("scope.test", "/storage?mark=program-between"),
    );
    assert_tool_session_overrides_locked(&mut conn, &run_id, &tool_meta, &run_overrides);
    open_session_page_and_goto(
        &mut conn,
        &run_id,
        Some(&tool_meta),
        None,
        &proving_ground.url("scope.test", "/storage?mark=tool-after"),
    );

    let finished = conn.call("run.finish", &json!({ "run_id": run_id }));
    assert!(finished.get("result").is_some(), "{finished}");
    drop(conn);

    stop_observer.store(true, Ordering::Relaxed);
    observer.join().unwrap();

    assert_eq!(
        disallowed_hits.load(Ordering::SeqCst),
        0,
        "disallowed proxy observer must never receive traffic"
    );
    assert_approved_proxy_observations(
        &proving_ground,
        &["tool-before", "program-between", "tool-after"],
    );
}

/// Recorded HTTP request seen by [`start_secret_test_server`].
#[derive(Clone, Debug)]
struct GatewayHttpHit {
    host: String,
    path: String,
    raw: String,
}

/// Running loopback HTTP server for gateway Secret-authority tests.
struct SecretTestServer {
    port: u16,
    seen: Arc<Mutex<Vec<GatewayHttpHit>>>,
    stop: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<()>,
}

impl SecretTestServer {
    /// Stops the server thread and returns every recorded request.
    fn stop_and_drain(self) -> Vec<GatewayHttpHit> {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.join().unwrap();
        self.seen.lock().unwrap().clone()
    }
}

/// Spins up a loopback HTTP server for gateway Secret-authority tests serving
/// `/login`, `/iframe-form`, `/with-iframe`, `/redirect` (302 to `orig.test/landed`),
/// and `/landed`, recording every raw HTTP request.
fn start_secret_test_server() -> SecretTestServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let seen_thread = Arc::clone(&seen);
    let stop_thread = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        while !stop_thread.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = [0u8; 8192];
            let Ok(n) = stream.read(&mut buf) else {
                continue;
            };
            if n == 0 {
                continue;
            }
            let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
            let head = raw.split("\r\n\r\n").next().unwrap_or(&raw);
            let mut lines = head.lines();
            let path = lines
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/")
                .to_owned();
            let host = lines
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("host")
                        .then(|| v.trim().split(':').next().unwrap_or("").to_owned())
                })
                .unwrap_or_default();
            seen_thread.lock().unwrap().push(GatewayHttpHit {
                host,
                path: path.clone(),
                raw,
            });
            let resp = match path.as_str() {
                "/redirect" => format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://orig.test:{port}/landed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ),
                "/with-iframe" => {
                    let body = format!(
                        "<html><body><iframe id=\"child\" src=\"http://orig.test:{port}/iframe-form\"></iframe></body></html>"
                    );
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                "/iframe-form" => {
                    let body =
                        "<html><body><input id=\"iframe-pw\" type=\"password\"></body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                "/login" => {
                    let body = "<html><body><input id=\"pw\" type=\"password\"></body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                _ => {
                    let body = "<html><body>landed</body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
            };
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    SecretTestServer {
        port,
        seen,
        stop,
        handle,
    }
}

/// Asserts that model-acting overrides of `secrets.placeholders`,
/// `session.http_credentials`, and Run-scope `egress.{allowed,blocked}_domains`
/// are refused with `setting_locked` over the gateway.
fn assert_gateway_model_secret_overrides_locked(
    conn: &mut Connection,
    run_id: &str,
    tool_meta: &Value,
    transcript: &mut Vec<u8>,
) {
    let session_overrides = [
        (
            "secrets.placeholders",
            json!({
                "secrets": {
                    "placeholders": {
                        "site_pw": { "reference": "env:ORIG_SECRET", "domains": ["orig.test", "repl.test"] }
                    }
                }
            }),
        ),
        (
            "session.http_credentials",
            json!({
                "session.http_credentials": [{
                    "username": "alice",
                    "password": "env:ORIG_SECRET",
                    "domains": ["repl.test"],
                }]
            }),
        ),
    ];
    for (key, settings) in session_overrides {
        let refused = conn.call(
            "run.new_session",
            &json!({ "_meta": tool_meta, "run_id": run_id, "settings": settings }),
        );
        assert_eq!(
            (
                &refused["error"]["data"]["code"],
                &refused["error"]["data"]["key"]
            ),
            (&json!("setting_locked"), &json!(key)),
            "expected setting_locked on {key}: {refused}"
        );
        transcript.extend_from_slice(refused.to_string().as_bytes());
    }
    let run_overrides = [
        (
            "egress.allowed_domains",
            json!({ "egress.allowed_domains": ["orig.test", "repl.test", "sibling.test", "blocked.test"] }),
        ),
        (
            "egress.blocked_domains",
            json!({ "egress.blocked_domains": [] }),
        ),
    ];
    for (key, settings) in run_overrides {
        let refused = conn.call(
            "run.start",
            &json!({ "_meta": tool_meta, "settings": settings }),
        );
        assert_eq!(
            (
                &refused["error"]["data"]["code"],
                &refused["error"]["data"]["key"]
            ),
            (&json!("setting_locked"), &json!(key)),
            "expected setting_locked on {key}: {refused}"
        );
        transcript.extend_from_slice(refused.to_string().as_bytes());
    }
    let project_refused = conn.call(
        "run.start",
        &json!({
            "_meta": tool_meta,
            "project": {
                "path": "goodfetch.toml",
                "settings": {
                    "secrets": {
                        "placeholders": {
                            "site_pw": { "reference": "env:ORIG_SECRET", "domains": ["orig.test"] }
                        }
                    }
                }
            }
        }),
    );
    assert_eq!(
        (
            &project_refused["error"]["data"]["code"],
            &project_refused["error"]["data"]["key"],
        ),
        (&json!("setting_locked"), &json!("secrets.placeholders")),
        "{project_refused}"
    );
    transcript.extend_from_slice(project_refused.to_string().as_bytes());
}

/// Navigates `page_id` to `url` using `meta`, fills `#pw` with `placeholder`,
/// and verifies real Chromium received `expected_secret` while masking RPC output.
fn assert_gateway_fill_secret(
    conn: &mut Connection,
    page_id: &str,
    meta: &Value,
    url: &str,
    placeholder: &str,
    expected_secret: &str,
    transcript: &mut Vec<u8>,
) {
    let went = conn.call(
        "page.goto",
        &json!({ "_meta": meta, "page_id": page_id, "url": url }),
    );
    assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");
    let filled = conn.call(
        "locator.fill",
        &json!({
            "_meta": meta,
            "locator": { "page_id": page_id, "selector": "#pw" },
            "value": "",
            "secret": placeholder,
        }),
    );
    assert!(filled.get("result").is_some(), "fill failed: {filled}");
    transcript.extend_from_slice(filled.to_string().as_bytes());
    let typed = conn.call(
        "page.evaluate",
        &json!({
            "page_id": page_id,
            "function": "() => ({ raw: document.getElementById('pw').value, codes: Array.from(document.getElementById('pw').value).map(c => c.charCodeAt(0)) })"
        }),
    );
    assert_eq!(
        typed["result"]["value"]["raw"],
        json!(format!("%{placeholder}%")),
        "{typed}"
    );
    let expected_codes: Vec<u16> = expected_secret.encode_utf16().collect();
    assert_eq!(typed["result"]["value"]["codes"], json!(expected_codes));
    transcript.extend_from_slice(typed.to_string().as_bytes());
}

/// Runs refused domain, cross-origin iframe, redirect hop, and per-field Secret
/// checks on `page_id` over the gateway.
fn assert_gateway_refused_secret_flows(
    conn: &mut Connection,
    page_id: &str,
    tool_meta: &Value,
    port: u16,
    transcript: &mut Vec<u8>,
) {
    // 1. Removed original domain -> secret_domain_not_allowed.
    let went_orig = conn.call(
        "page.goto",
        &json!({ "_meta": tool_meta, "page_id": page_id, "url": format!("http://orig.test:{port}/login") }),
    );
    assert_eq!(
        went_orig["result"]["response"]["status"],
        json!(200),
        "{went_orig}"
    );
    let refused_orig = conn.call(
        "locator.fill",
        &json!({
            "_meta": tool_meta,
            "locator": { "page_id": page_id, "selector": "#pw" },
            "value": "",
            "secret": "site_pw",
        }),
    );
    assert_eq!(
        refused_orig["error"]["data"]["code"],
        json!("secret_domain_not_allowed"),
        "{refused_orig}"
    );
    transcript.extend_from_slice(refused_orig.to_string().as_bytes());

    // 2. Cross-origin iframe on orig.test inside repl.test -> secret_domain_not_allowed.
    let went_iframe = conn.call(
        "page.goto",
        &json!({ "_meta": tool_meta, "page_id": page_id, "url": format!("http://repl.test:{port}/with-iframe") }),
    );
    assert_eq!(
        went_iframe["result"]["response"]["status"],
        json!(200),
        "{went_iframe}"
    );
    let refused_iframe = conn.call(
        "locator.fill",
        &json!({
            "_meta": tool_meta,
            "locator": { "page_id": page_id, "selector": "#iframe-pw" },
            "value": "",
            "secret": "site_pw",
        }),
    );
    assert_eq!(
        refused_iframe["error"]["data"]["code"],
        json!("secret_domain_not_allowed"),
        "{refused_iframe}"
    );
    transcript.extend_from_slice(refused_iframe.to_string().as_bytes());

    // 3. Redirect hop via page.request with secret_headers -> refused before orig.test/landed.
    let refused_hop = conn.call(
        "page.request",
        &json!({
            "_meta": tool_meta,
            "page_id": page_id,
            "url": format!("http://repl.test:{port}/redirect"),
            "secret_headers": {
                "X-Site-Token": {
                    "form": "value",
                    "placeholder": "site_pw",
                    "prefix": "Bearer "
                }
            }
        }),
    );
    assert_eq!(
        refused_hop["error"]["data"]["code"],
        json!("secret_domain_not_allowed"),
        "{refused_hop}"
    );
    transcript.extend_from_slice(refused_hop.to_string().as_bytes());

    // 4. Existing per-field rules: value+secret -> -32602; literal %site_pw% stays verbatim.
    let _ = conn.call(
        "page.goto",
        &json!({ "_meta": tool_meta, "page_id": page_id, "url": format!("http://repl.test:{port}/login") }),
    );
    let both = conn.call(
        "locator.fill",
        &json!({
            "_meta": tool_meta,
            "locator": { "page_id": page_id, "selector": "#pw" },
            "value": "plain",
            "secret": "site_pw",
        }),
    );
    assert_eq!(both["error"]["code"], json!(-32602), "{both}");
    let literal = conn.call(
        "locator.fill",
        &json!({
            "_meta": tool_meta,
            "locator": { "page_id": page_id, "selector": "#pw" },
            "value": "%site_pw%",
        }),
    );
    assert!(literal.get("result").is_some(), "{literal}");
    let read_literal = conn.call(
        "page.evaluate",
        &json!({ "page_id": page_id, "function": "() => document.getElementById('pw').value" }),
    );
    assert_eq!(read_literal["result"]["value"], json!("%site_pw%"));
}

/// Builds trusted Connection settings for gateway Secret-authority tests.
fn secret_gateway_connection_settings() -> Value {
    json!({
        "egress": {
            "allowed_domains": ["orig.test", "repl.test", "sibling.test"],
            "blocked_domains": ["blocked.test"],
            "private_ranges": ["orig.test", "repl.test", "sibling.test"],
        },
        "network": {
            "resolve": {
                "orig.test": ["127.0.0.1"],
                "repl.test": ["127.0.0.1"],
                "sibling.test": ["127.0.0.1"],
            }
        },
        "secrets": {
            "placeholders": {
                "site_pw": { "reference": "env:ORIG_SECRET", "domains": ["orig.test"] },
                "by_reference": { "reference": "env:BY_REF_SECRET", "domains": ["sibling.test"] },
            }
        }
    })
}

/// Verifies redirect hop observations and runs the Canary leak oracle across
/// model-facing replies, denied-receiver traffic, and `home`.
fn assert_gateway_secret_observations(
    recorded: &[GatewayHttpHit],
    repl_secret: &str,
    canaries: &Canaries,
    transcript: &[u8],
    home: &Path,
) {
    assert!(
        recorded.iter().any(|hit| {
            hit.host == "repl.test"
                && hit.path == "/redirect"
                && hit.raw.contains(&format!("Bearer {repl_secret}"))
        }),
        "expected replacement secret header on first hop repl.test/redirect: {recorded:?}"
    );
    assert!(
        !recorded
            .iter()
            .any(|hit| hit.host == "orig.test" && hit.path == "/landed"),
        "redirect hop to orig.test/landed must be refused before sending: {recorded:?}"
    );
    let denied_traffic: Vec<u8> = recorded
        .iter()
        .filter(|hit| hit.host == "orig.test")
        .map(|hit| hit.raw.as_str())
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes();
    let leaks = canaries
        .leaks(&[
            Output::Read {
                name: "model_transcript",
                bytes: transcript,
            },
            Output::Read {
                name: "denied_receiver",
                bytes: &denied_traffic,
            },
            Output::Path(home),
        ])
        .unwrap();
    assert!(
        leaks.is_empty(),
        "Secret canary leaked over gateway: {leaks:?}"
    );
}

/// Spec #4875 / ticket #4937 (ADR 0092): on one shared `sdk_typescript`
/// Connection over the Stub gateway, permitted model-acting calls use a
/// narrowed replacement Secret binding and inherited sibling `by_reference`,
/// while refused model overrides, removed domains, cross-origin iframes, and
/// redirect hops fail cleanly with zero Secret reaching denied receivers or
/// model-facing errors.
///
/// Covers: `story:12-232`, `story:4-55`, `story:5-84`, `operation:locator.fill`, `operation:page.request`, `setting:secrets.placeholders`, `setting:session.http_credentials`, `error:setting_locked`, `error:secret_domain_not_allowed`
#[test]
fn shared_sdk_connection_over_gateway_enforces_secret_binding_authority() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let orig_secret = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let repl_secret = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let by_ref_secret = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let gateway = Gateway::start_with_browsers_and_env(
        &env,
        &[
            ("ORIG_SECRET", &orig_secret),
            ("REPL_SECRET", &repl_secret),
            ("BY_REF_SECRET", &by_ref_secret),
        ],
    );
    let server = start_secret_test_server();
    let port = server.port;

    let mut conn = gateway.connection_as(
        "collie",
        "sdk_typescript",
        Some(secret_gateway_connection_settings()),
    );
    let tool_meta = json!({ "raw": true, "form": "tool", "acting_for_model": true });
    let run_id = conn.start(
        "run.start",
        &json!({
            "settings": {
                "secrets": {
                    "placeholders": {
                        "site_pw": { "reference": "env:REPL_SECRET", "domains": ["repl.test"] }
                    }
                }
            }
        }),
    );

    let mut transcript = Vec::new();
    assert_gateway_model_secret_overrides_locked(&mut conn, &run_id, &tool_meta, &mut transcript);
    assert!(
        server.seen.lock().unwrap().is_empty(),
        "locked model overrides must trigger zero HTTP traffic"
    );

    let session = conn.call(
        "run.new_session",
        &json!({ "_meta": tool_meta, "run_id": run_id }),
    );
    let session_id = session["result"]["session_id"].as_str().unwrap().to_owned();
    let page = conn.call(
        "session.new_page",
        &json!({ "_meta": tool_meta, "session_id": session_id }),
    );
    let page_id = page["result"]["page_id"].as_str().unwrap().to_owned();

    assert_gateway_fill_secret(
        &mut conn,
        &page_id,
        &tool_meta,
        &format!("http://repl.test:{port}/login"),
        "site_pw",
        &repl_secret,
        &mut transcript,
    );
    assert_gateway_fill_secret(
        &mut conn,
        &page_id,
        &tool_meta,
        &format!("http://sibling.test:{port}/login"),
        "by_reference",
        &by_ref_secret,
        &mut transcript,
    );
    assert_gateway_refused_secret_flows(&mut conn, &page_id, &tool_meta, port, &mut transcript);

    let direct_session = conn.call(
        "run.new_session",
        &json!({
            "run_id": run_id,
            "settings": {
                "secrets": {
                    "placeholders": {
                        "site_pw": { "reference": "env:REPL_SECRET", "domains": ["repl.test"] }
                    }
                }
            }
        }),
    );
    assert!(
        direct_session["result"]["session_id"].is_string(),
        "{direct_session}"
    );
    let finished = conn.call("run.finish", &json!({ "run_id": run_id }));
    assert!(finished.get("result").is_some(), "{finished}");
    drop(conn);

    let recorded = server.stop_and_drain();
    assert_gateway_secret_observations(&recorded, &repl_secret, &canaries, &transcript, env.home());
}

struct LocalPersonClient {
    reader: BufReader<Box<dyn Read + Send>>,
    writer: Box<dyn Write + Send>,
    next: u64,
    folder: PathBuf,
    answered: AnsweredCalls,
}

impl Drop for LocalPersonClient {
    fn drop(&mut self) {
        if !self.folder.is_dir() {
            return;
        }
        if let Err(error) = self.answered.record_in(&self.folder)
            && !std::thread::panicking()
        {
            panic!("the local person answer record cannot be written: {error}");
        }
    }
}

impl LocalPersonClient {
    fn open(endpoint_file: &Path, folder: PathBuf) -> Self {
        let raw = wait_for(endpoint_file);
        let endpoint: PrivateEndpoint = serde_json::from_value(raw).unwrap();
        let token = std::fs::read_to_string(&endpoint.token_file)
            .unwrap()
            .trim()
            .to_owned();
        let (reader, writer): (Box<dyn Read + Send>, Box<dyn Write + Send>) = match endpoint.address
        {
            #[cfg(unix)]
            DaemonEndpoint::Unix(path) => {
                let stream = std::os::unix::net::UnixStream::connect(&path).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                (Box::new(stream.try_clone().unwrap()), Box::new(stream))
            }
            #[cfg(not(unix))]
            DaemonEndpoint::Unix(_) => unreachable!("Unix socket on non-Unix host"),
            DaemonEndpoint::Tcp(addr) => {
                let stream = TcpStream::connect(addr).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                (Box::new(stream.try_clone().unwrap()), Box::new(stream))
            }
        };
        let mut client = Self {
            reader: BufReader::new(reader),
            writer,
            next: 0,
            folder,
            answered: AnsweredCalls::default(),
        };
        let hello = client.call(
            "hello",
            &json!({
                "protocol_version": PROTOCOL_VERSION.to_string(),
                "surface": "cli",
                "token": token,
                "needs": "collie",
                "product_version": VERSION,
            }),
        );
        assert!(hello.get("result").is_some(), "{hello}");
        client
    }

    fn call(&mut self, method: &str, params: &Value) -> Value {
        self.next += 1;
        let id = self.next;
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.answered.sent(&req);
        writeln!(self.writer, "{req}").unwrap();
        self.writer.flush().unwrap();
        let target = json!(id);
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.reader.read_line(&mut line).unwrap();
            assert!(n > 0, "private endpoint closed before answering {method}");
            let msg: Value = serde_json::from_str(&line).unwrap();
            self.answered.read(&msg);
            if msg.get("method").is_none() && msg.get("id") == Some(&target) {
                return msg;
            }
        }
    }

    fn wait_for_pause(&mut self, action: &str, seen: &std::collections::BTreeSet<String>) -> Value {
        let start = Instant::now();
        let mut last = Value::Null;
        while start.elapsed() < Duration::from_secs(30) {
            let listed = self.call("needs_you.list", &json!({ "kinds": ["human_pause"] }));
            last = listed.clone();
            if let Some(items) = listed["result"]["items"].as_array()
                && let Some(found) = items.iter().find(|it| {
                    it["details"]["action"] == json!(action)
                        && it["id"].as_str().is_some_and(|id| !seen.contains(id))
                })
            {
                return found.clone();
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("timed out waiting for gateway approval pause `{action}`; last: {last}");
    }

    fn wait_for_no_pauses(&mut self) {
        let start = Instant::now();
        let mut last = Value::Null;
        while start.elapsed() < Duration::from_secs(10) {
            let listed = self.call("needs_you.list", &json!({ "kinds": ["human_pause"] }));
            last = listed.clone();
            if listed["result"]["items"]
                .as_array()
                .is_some_and(Vec::is_empty)
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("timed out waiting for gateway pauses to clear; last: {last}");
    }
}

fn assert_gateway_person_answer_refusals(
    conn: &mut Connection,
    remote_cli: &mut Connection,
    person: &mut LocalPersonClient,
    pause_id: &str,
) {
    let remote_cli_attempt = remote_cli.call(
        "human_pause.answer",
        &json!({ "pause": pause_id, "answer": "approve" }),
    );
    assert_eq!(
        remote_cli_attempt["error"]["data"]["code"],
        json!("person_required"),
        "remote cli over gateway must never answer as person: {remote_cli_attempt}"
    );
    let sdk_forged_attempt = conn.call(
        "human_pause.answer",
        &json!({
            "_meta": { "raw": true, "form": "cli" },
            "pause": pause_id,
            "answer": "approve"
        }),
    );
    assert_eq!(
        sdk_forged_attempt["error"]["data"]["code"],
        json!("person_required"),
        "{sdk_forged_attempt}"
    );
    let local_model_attempt = person.call(
        "human_pause.answer",
        &json!({
            "_meta": { "raw": true, "form": "cli", "acting_for_model": true },
            "pause": pause_id,
            "answer": "approve"
        }),
    );
    assert_eq!(
        local_model_attempt["error"]["data"]["code"],
        json!("person_required"),
        "{local_model_attempt}"
    );
}

fn assert_gateway_decline_and_person_guards(
    conn: &mut Connection,
    remote_cli: &mut Connection,
    person: &mut LocalPersonClient,
    tool_meta: &Value,
    cookie_canary: &str,
    seen: &mut std::collections::BTreeSet<String>,
    transcript: &mut Vec<u8>,
) -> Value {
    let upload = json!({
        "cookies": [{
            "name": "sid",
            "value": cookie_canary,
            "domain": ".sub.site.test",
            "path": "/"
        }],
        "origins": [{
            "origin": "https://portal.other.test",
            "localStorage": [{ "name": "k", "value": cookie_canary }]
        }]
    })
    .to_string();
    let id_decline = conn.send(
        "identity.import",
        &json!({
            "_meta": tool_meta,
            "name": "gw-acct",
            "source": { "kind": "state_file", "upload": upload }
        }),
    );
    let pause1 = person.wait_for_pause("import_login", seen);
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
        json!(["other.test", "site.test"]),
        "{pause1}"
    );
    assert_eq!(pause1["details"]["widens_domains"], json!(true), "{pause1}");
    transcript.extend_from_slice(pause1.to_string().as_bytes());

    assert_gateway_person_answer_refusals(conn, remote_cli, person, &pause1_id);

    let declined_ack = person.call(
        "human_pause.answer",
        &json!({ "pause": pause1_id, "answer": "decline", "note": "gw decline" }),
    );
    assert_eq!(
        declined_ack["result"]["accepted"],
        json!(true),
        "{declined_ack}"
    );
    let declined = conn.reply(id_decline);
    assert_eq!(
        declined["error"]["data"]["code"],
        json!("human_pause_declined"),
        "{declined}"
    );
    assert_eq!(
        declined["error"]["data"]["note"],
        json!("gw decline"),
        "{declined}"
    );
    transcript.extend_from_slice(declined.to_string().as_bytes());

    let listed = conn.call("identity.list", &json!({}));
    let acct = listed["result"]["identities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "gw-acct")
        .expect("gw-acct must remain intact");
    assert_eq!(acct["domains"], json!(["orig.test"]));
    acct["updated_at"].clone()
}

fn assert_gateway_cancel_and_concurrent_direct(
    conn: &mut Connection,
    person: &mut LocalPersonClient,
    tool_meta: &Value,
    seen: &mut std::collections::BTreeSet<String>,
) {
    let id_cancel = conn.send(
        "identity.import",
        &json!({
            "_meta": tool_meta,
            "name": "gw-acct",
            "source": {
                "kind": "state_file",
                "upload": "-----BEGIN AGE ENCRYPTED FILE-----\nYWJj\n-----END AGE ENCRYPTED FILE-----\n",
                "format": "session_export",
                "key": "env:MUST_NOT_RESOLVE_GW_4939",
                "domains": ["site.test"]
            }
        }),
    );
    let pause2 = person.wait_for_pause("import_login", seen);
    seen.insert(pause2["id"].as_str().unwrap().to_owned());
    assert_eq!(
        pause2["details"]["operation"],
        json!("identity.import"),
        "{pause2}"
    );
    assert_eq!(
        pause2["details"]["domains"],
        json!(["site.test"]),
        "{pause2}"
    );

    let direct_concurrent = conn.call(
        "identity.import",
        &json!({
            "name": "gw-direct",
            "source": { "kind": "cookie_header", "header": "prog=1", "domain": "other.test" }
        }),
    );
    assert_eq!(
        direct_concurrent["result"]["name"],
        json!("gw-direct"),
        "{direct_concurrent}"
    );

    conn.send_notification("$/cancel", &json!({ "id": id_cancel }));
    let cancelled = conn.reply(id_cancel);
    assert_eq!(
        cancelled["error"]["data"]["code"],
        json!("call_cancelled"),
        "{cancelled}"
    );
    assert_eq!(
        cancelled["error"]["data"]["by"],
        json!("client"),
        "{cancelled}"
    );
    person.wait_for_no_pauses();
}

fn assert_gateway_authorized_completion(
    conn: &mut Connection,
    person: &mut LocalPersonClient,
    tool_meta: &Value,
    seen: &mut std::collections::BTreeSet<String>,
) {
    let id_approve = conn.send(
        "identity.import",
        &json!({
            "_meta": tool_meta,
            "name": "gw-adapter-approved",
            "source": { "kind": "cookie_header", "header": "ok=1", "domain": "site.test" }
        }),
    );
    let pause3 = person.wait_for_pause("import_login", seen);
    let pause3_id = pause3["id"].as_str().unwrap().to_owned();
    seen.insert(pause3_id.clone());
    assert_eq!(
        pause3["details"]["operation"],
        json!("identity.import"),
        "{pause3}"
    );
    assert_eq!(
        pause3["details"]["domains"],
        json!(["site.test"]),
        "{pause3}"
    );
    let approve_ack = person.call(
        "human_pause.answer",
        &json!({ "pause": pause3_id, "answer": "approve" }),
    );
    assert_eq!(
        approve_ack["result"]["accepted"],
        json!(true),
        "{approve_ack}"
    );
    let approved = conn.reply(id_approve);
    assert_eq!(
        approved["result"]["name"],
        json!("gw-adapter-approved"),
        "{approved}"
    );
    assert_eq!(
        approved["result"]["domains"],
        json!(["site.test"]),
        "{approved}"
    );
}

/// Spec #4875 / ticket #4939 (ADRs 0056, 0092, 0096, 0149): requesting a login
/// import through an adapter over the Stub gateway routes into the existing
/// approval flow with actual `operation`, `actor`, and domain scope; no client
/// through the gateway (even claiming `surface: "cli"`) or forged `_meta.form`
/// can answer for the person; decline and `$/cancel` leave Saved identities
/// unchanged with zero Secret resolution and canary-free replies, while
/// authorized local completion and concurrent direct program calls succeed.
///
/// Covers: `story:12-232`, `story:12-93`, `operation:identity.import`, `operation:identity.list`, `operation:human_pause.answer`, `operation:needs_you.list`, `error:human_pause_declined`, `error:person_required`, `error:call_cancelled`, `error:setting_locked`
#[test]
fn shared_sdk_connection_over_gateway_keeps_login_approval_separate_from_adapter_requests() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let cookie_canary = canaries.plant(SecretKind::SessionCookie).value().to_owned();
    let audit_log = env.folder().join("cloud-audit.jsonl");
    let policy = json!({ "verified_domains": ["orig.test", "site.test", "other.test"] });
    let gateway = Gateway::start_with_policy(&env, Some(&policy), &audit_log);

    let mut conn = gateway.connection_as("collie", "sdk_typescript", None);
    let mut remote_cli = gateway.connection_as("collie", "cli", None);
    let tool_meta = json!({ "raw": true, "form": "tool", "acting_for_model": true });

    let baseline = conn.call(
        "identity.import",
        &json!({
            "name": "gw-acct",
            "source": { "kind": "cookie_header", "header": "orig=v1", "domain": "orig.test" }
        }),
    );
    assert!(baseline.get("result").is_some(), "{baseline}");
    let baseline_updated_at = baseline["result"]["updated_at"].clone();
    assert!(baseline_updated_at.is_string(), "{baseline}");

    let mut person = LocalPersonClient::open(
        &gateway
            .folder
            .join("gateway/engine-1/private-endpoint.json"),
        gateway.folder.clone(),
    );
    let mut seen = std::collections::BTreeSet::new();
    let mut transcript = Vec::new();

    let proxy_refused = conn.call(
        "identity.import",
        &json!({
            "_meta": tool_meta,
            "name": "gw-acct",
            "proxy_server": "http://evil.test:8080",
            "source": { "kind": "cookie_header", "header": "a=1", "domain": "site.test" }
        }),
    );
    assert_eq!(
        proxy_refused["error"]["data"]["code"],
        json!("setting_locked"),
        "{proxy_refused}"
    );
    assert_eq!(
        proxy_refused["error"]["data"]["key"],
        json!("proxy.server"),
        "{proxy_refused}"
    );

    let updated_after_decline = assert_gateway_decline_and_person_guards(
        &mut conn,
        &mut remote_cli,
        &mut person,
        &tool_meta,
        &cookie_canary,
        &mut seen,
        &mut transcript,
    );
    assert_eq!(updated_after_decline, baseline_updated_at);
    assert_gateway_cancel_and_concurrent_direct(&mut conn, &mut person, &tool_meta, &mut seen);
    assert_gateway_authorized_completion(&mut conn, &mut person, &tool_meta, &mut seen);

    let leaks = canaries
        .leaks(&[Output::Read {
            name: "gateway_approval_transcript",
            bytes: &transcript,
        }])
        .unwrap();
    assert!(
        leaks.is_empty(),
        "cookie canary leaked over gateway: {leaks:?}"
    );
}

/// Regression test for #4939 (B1) over the Stub gateway: whitespace-padded
/// `cookie_header.domain` (`" evil.test "`, `"\tevil.test\n"`) and
/// `state_file.domains` (`[" sub.evil.test "]`) are rejected with
/// `setting_invalid` even when `evil.test` is verified in Cloud policy, while a
/// valid leading-dot subdomain normalizes and reports `widens_domains` +
/// `added_domains` in `needs_you.list`.
///
/// Covers: `story:12-232`, `story:12-93`, `operation:identity.import`, `operation:identity.list`, `operation:human_pause.answer`, `operation:needs_you.list`, `error:setting_invalid`, `error:human_pause_declined`
#[test]
fn shared_sdk_connection_over_gateway_rejects_padded_domains_and_flags_widening() {
    let env = TestEnv::new();
    let audit_log = env.folder().join("cloud-audit-b1.jsonl");
    let policy = json!({ "verified_domains": ["orig.test", "evil.test"] });
    let gateway = Gateway::start_with_policy(&env, Some(&policy), &audit_log);

    let mut conn = gateway.connection_as("collie", "sdk_typescript", None);
    let tool_meta = json!({ "raw": true, "form": "tool", "acting_for_model": true });

    let baseline = conn.call(
        "identity.import",
        &json!({
            "name": "gw-acct",
            "source": { "kind": "cookie_header", "header": "orig=v1", "domain": "orig.test" }
        }),
    );
    assert!(baseline.get("result").is_some(), "{baseline}");
    let baseline_updated_at = baseline["result"]["updated_at"].clone();

    let mut person = LocalPersonClient::open(
        &gateway
            .folder
            .join("gateway/engine-1/private-endpoint.json"),
        gateway.folder.clone(),
    );
    let mut seen = std::collections::BTreeSet::new();

    for source in [
        json!({ "kind": "cookie_header", "header": "k=v", "domain": " evil.test " }),
        json!({ "kind": "cookie_header", "header": "k=v", "domain": "\tevil.test\n" }),
        json!({
            "kind": "state_file",
            "upload": r#"{"cookies":[{"name":"k","value":"v","domain":"sub.evil.test","path":"/"}],"origins":[]}"#,
            "domains": [" sub.evil.test "]
        }),
    ] {
        let refused = conn.call(
            "identity.import",
            &json!({ "_meta": tool_meta, "name": "gw-acct", "source": source }),
        );
        assert_eq!(
            refused["error"]["data"]["code"],
            json!("setting_invalid"),
            "padded domain over gateway must fail closed with setting_invalid: {refused}"
        );
    }
    person.wait_for_no_pauses();

    // Positive control: valid leading-dot subdomain normalizes and flags domain widening.
    let id_widen = conn.send(
        "identity.import",
        &json!({
            "_meta": tool_meta,
            "name": "gw-acct",
            "source": { "kind": "cookie_header", "header": "k=v", "domain": ".Sub.Evil.Test" }
        }),
    );
    let pause = person.wait_for_pause("import_login", &seen);
    let pause_id = pause["id"].as_str().unwrap().to_owned();
    seen.insert(pause_id.clone());
    assert_eq!(pause["details"]["domains"], json!(["evil.test"]), "{pause}");
    assert_eq!(pause["details"]["widens_domains"], json!(true), "{pause}");
    assert_eq!(
        pause["details"]["added_domains"],
        json!(["evil.test"]),
        "{pause}"
    );
    assert!(
        pause["details"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("widens domains with: evil.test")),
        "{pause}"
    );
    let decline_ack = person.call(
        "human_pause.answer",
        &json!({ "pause": pause_id, "answer": "decline" }),
    );
    assert_eq!(
        decline_ack["result"]["accepted"],
        json!(true),
        "{decline_ack}"
    );
    let declined = conn.reply(id_widen);
    assert_eq!(
        declined["error"]["data"]["code"],
        json!("human_pause_declined"),
        "{declined}"
    );

    let listed = conn.call("identity.list", &json!({}));
    let acct = listed["result"]["identities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "gw-acct")
        .expect("gw-acct must remain intact");
    assert_eq!(acct["domains"], json!(["orig.test"]));
    assert_eq!(acct["updated_at"], baseline_updated_at);
}

/// Regression test for #4939 (B3-2): dropping a client's WebSocket to the Stub
/// gateway while an adapter `identity.import` or `session.save_identity` waits
/// on approval immediately cancels the gateway's spawned task and closes the
/// client's engine link, clearing `needs_you.list` on the engine, refusing a
/// late approve, and leaving Saved identities unchanged.
///
/// Covers: `story:12-232`, `story:12-93`, `operation:identity.import`, `operation:identity.list`, `operation:human_pause.answer`, `operation:needs_you.list`
#[test]
fn shared_sdk_connection_over_gateway_websocket_drop_cancels_pending_approvals() {
    let env = TestEnv::new();
    let audit_log = env.folder().join("cloud-audit-b3-2.jsonl");
    let policy = json!({ "verified_domains": ["orig.test", "site.test"] });
    let gateway = Gateway::start_with_policy_and_browsers(&env, Some(&policy), &audit_log);
    let tool_meta = json!({ "raw": true, "form": "tool", "acting_for_model": true });

    let mut conn0 = gateway.connection_as("collie", "sdk_typescript", None);

    // Seed baseline Saved identity on default engine (`engine-1`).
    let baseline = conn0.call(
        "identity.import",
        &json!({
            "name": "gw-drop-acct",
            "source": { "kind": "cookie_header", "header": "orig=v1", "domain": "orig.test" }
        }),
    );
    assert!(baseline.get("result").is_some(), "{baseline}");
    let baseline_updated_at = baseline["result"]["updated_at"].clone();

    let mut person1 = LocalPersonClient::open(
        &gateway
            .folder
            .join("gateway/engine-1/private-endpoint.json"),
        gateway.folder.clone(),
    );
    let mut seen1 = std::collections::BTreeSet::new();

    // Case 1: pause adapter `identity.import` through gateway, then drop client WebSocket.
    let mut ws1 = gateway.connection_as("collie", "sdk_typescript", None);
    let _ = ws1.send(
        "identity.import",
        &json!({
            "_meta": tool_meta,
            "name": "gw-drop-acct",
            "source": { "kind": "cookie_header", "header": "new=v2", "domain": "site.test" }
        }),
    );
    let pause1 = person1.wait_for_pause("import_login", &seen1);
    let pause1_id = pause1["id"].as_str().unwrap().to_owned();
    seen1.insert(pause1_id.clone());

    drop(ws1);
    person1.wait_for_no_pauses();

    let late1 = person1.call(
        "human_pause.answer",
        &json!({ "pause": pause1_id, "answer": "approve" }),
    );
    assert!(
        late1.get("error").is_some(),
        "late approve after WS drop on identity.import must fail: {late1}"
    );
    let listed1 = conn0.call("identity.list", &json!({}));
    let acct = listed1["result"]["identities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "gw-drop-acct")
        .expect("gw-drop-acct must remain intact");
    assert_eq!(acct["domains"], json!(["orig.test"]));
    assert_eq!(acct["updated_at"], baseline_updated_at);

    // Case 2: pause adapter `session.save_identity` through gateway, then drop client WebSocket.
    let run_id = conn0.start("run.start", &json!({}));
    let session = conn0.call(
        "run.new_session",
        &json!({
            "run_id": run_id,
            "source": { "kind": "cookie_header", "header": "sid=live", "domain": "site.test" }
        }),
    );
    assert!(session.get("result").is_some(), "{session}");
    let session_id = session["result"]["session_id"].as_str().unwrap().to_owned();

    let mut person2 = LocalPersonClient::open(
        &gateway
            .folder
            .join("gateway/engine-2/private-endpoint.json"),
        gateway.folder.clone(),
    );
    let mut seen2 = std::collections::BTreeSet::new();

    let mut ws2 = gateway.connection_as("collie", "sdk_typescript", None);
    let _ = ws2.send(
        "session.save_identity",
        &json!({
            "_meta": tool_meta,
            "session_id": session_id,
            "name": "gw-drop-save"
        }),
    );
    let pause2 = person2.wait_for_pause("save_identity", &seen2);
    let pause2_id = pause2["id"].as_str().unwrap().to_owned();
    seen2.insert(pause2_id.clone());

    drop(ws2);
    person2.wait_for_no_pauses();

    let late2 = person2.call(
        "human_pause.answer",
        &json!({ "pause": pause2_id, "answer": "approve" }),
    );
    assert!(
        late2.get("error").is_some(),
        "late approve after WS drop on session.save_identity must fail: {late2}"
    );
    let listed2 = person2.call("identity.list", &json!({}));
    assert!(
        listed2["result"]["identities"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["name"] != json!("gw-drop-save")),
        "dropped session.save_identity must not persist a Saved identity: {listed2}"
    );

    let _ = conn0.call("run.finish", &json!({ "run_id": run_id }));
}

/// Regression test for #4939 (B3-2): when one shared WebSocket has both a
/// paused adapter `identity.import` and a concurrent task blocked inside
/// `read_state_file_domains` (reading a FIFO), dropping the client WebSocket
/// must cancel tasks and clear the shared `links` table immediately so the
/// engine link closes, `needs_you.list` clears promptly, and a post-drop
/// `human_pause.answer("approve")` cannot overwrite the Saved identity.
///
/// Covers: `story:12-232`, `story:12-93`, `operation:identity.import`, `operation:identity.list`, `operation:human_pause.answer`, `operation:needs_you.list`
#[cfg(unix)]
#[test]
fn shared_sdk_connection_over_gateway_websocket_drop_cancels_pending_approval_with_concurrent_blocked_state_file()
 {
    struct ReleaseFifo {
        release: Option<std::sync::mpsc::Sender<()>>,
        writer: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for ReleaseFifo {
        fn drop(&mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
            if let Some(writer) = self.writer.take() {
                let _ = writer.join();
            }
        }
    }

    let env = TestEnv::new();
    let audit_log = env.folder().join("cloud-audit-b3-2-fifo.jsonl");
    let policy = json!({ "verified_domains": ["orig.test", "site.test"] });
    let gateway = Gateway::start_with_policy(&env, Some(&policy), &audit_log);
    let tool_meta = json!({ "raw": true, "form": "tool", "acting_for_model": true });

    let mut conn0 = gateway.connection_as("collie", "sdk_typescript", None);
    let baseline = conn0.call(
        "identity.import",
        &json!({
            "name": "gw-fifo-acct",
            "source": { "kind": "cookie_header", "header": "orig=v1", "domain": "orig.test" }
        }),
    );
    assert!(baseline.get("result").is_some(), "{baseline}");
    let baseline_updated_at = baseline["result"]["updated_at"].clone();

    let mut person = LocalPersonClient::open(
        &gateway
            .folder
            .join("gateway/engine-1/private-endpoint.json"),
        gateway.folder.clone(),
    );
    let mut seen = std::collections::BTreeSet::new();

    let fifo = env.folder().join("blocked-state-file.json");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo should spawn");
    assert!(made.success(), "mkfifo failed: {made}");

    let (read_begun, reader_waits) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let fifo_for_writer = fifo.clone();
    let writer = std::thread::spawn(move || {
        // Opening a Unix FIFO for writing blocks until the gateway's
        // `read_state_file_domains` opens it for reading.
        let Ok(mut handle) = std::fs::OpenOptions::new()
            .write(true)
            .open(&fifo_for_writer)
        else {
            return;
        };
        let _ = read_begun.send(());
        let _ = released.recv();
        let _ = handle.write_all(b"{}");
    });
    let _fifo_guard = ReleaseFifo {
        release: Some(release),
        writer: Some(writer),
    };

    let mut ws = gateway.connection_as("collie", "sdk_typescript", None);

    // 1. Pause an adapter `identity.import` on `ws` targeting `gw-fifo-acct`.
    let _ = ws.send(
        "identity.import",
        &json!({
            "_meta": tool_meta,
            "name": "gw-fifo-acct",
            "source": { "kind": "cookie_header", "header": "new=v2", "domain": "site.test" }
        }),
    );
    let pause = person.wait_for_pause("import_login", &seen);
    let pause_id = pause["id"].as_str().unwrap().to_owned();
    seen.insert(pause_id.clone());

    // 2. Start a concurrent call on the SAME `ws` that blocks inside
    //    `read_state_file_domains` reading the FIFO while holding `OwnedPeer { links }`.
    let _ = ws.send(
        "identity.import",
        &json!({
            "name": "gw-fifo-blocker",
            "source": { "kind": "state_file", "path": fifo.display().to_string() }
        }),
    );
    reader_waits
        .recv_timeout(Duration::from_secs(10))
        .expect("gateway must enter read_state_file_domains on the FIFO");

    // 3. Drop the client WebSocket while the FIFO reader is STILL blocked.
    drop(ws);
    person.wait_for_no_pauses();

    // 4. Post-drop approval must fail and `gw-fifo-acct` must stay unchanged.
    let late = person.call(
        "human_pause.answer",
        &json!({ "pause": pause_id, "answer": "approve" }),
    );
    assert!(
        late.get("error").is_some(),
        "post-drop approve while sibling task blocked in read_state_file_domains must fail: {late}"
    );
    let listed = conn0.call("identity.list", &json!({}));
    let acct = listed["result"]["identities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "gw-fifo-acct")
        .expect("gw-fifo-acct must remain intact");
    assert_eq!(acct["domains"], json!(["orig.test"]));
    assert_eq!(acct["updated_at"], baseline_updated_at);
}

/// Interrupted, the gateway kills each engine it started and exits only
/// once it has reaped them, so no engine outlives it holding the test's
/// stderr.
#[cfg(target_os = "linux")]
#[test]
fn an_interrupted_gateway_exits_once_it_has_reaped_its_engines() {
    let env = TestEnv::new();
    let gateway = Gateway::start(&env);
    let mut on_collie = gateway.connection("collie");
    on_collie.start("run.start", &json!({}));
    let mut on_foxhound = gateway.connection("foxhound");
    on_foxhound.start("crawl.start", &crawl_of_nothing());
    let engines = children_of(gateway.process.child().id());

    let status = gateway.process.interrupt_and_wait(STOP_DEADLINE).unwrap();

    let left: Vec<u32> = engines
        .iter()
        .copied()
        .filter(|engine| Path::new(&format!("/proc/{engine}")).exists())
        .collect();
    assert_eq!(
        (engines.len(), status.success(), left),
        (2, true, Vec::new())
    );
}

/// The processes whose parent is `pid`, from each process's `stat`.
#[cfg(target_os = "linux")]
fn children_of(pid: u32) -> Vec<u32> {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| {
            let child: u32 = entry.ok()?.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(format!("/proc/{child}/stat")).ok()?;
            // The parent's ID is the second field after the command's
            // closing parenthesis.
            let parent: u32 = stat
                .rsplit_once(')')?
                .1
                .split_whitespace()
                .nth(1)?
                .parse()
                .ok()?;
            (parent == pid).then_some(child)
        })
        .collect()
}
