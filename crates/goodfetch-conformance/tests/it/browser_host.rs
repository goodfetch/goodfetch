//! Browser host conformance and lifecycle tests (ADRs 0022, 0095, 0096, 0129
//! and 0132; spec #577, issue 753).
//!
//! Proves:
//! - Page API conformance cases run through `browser-host` on loopback by
//!   configuring `browser.host` alone (AC1, AC3).
//! - The same program runs locally and through `browser-host` with only
//!   configuration changed; `--listen 127.0.0.1:0 --token-file <path>`
//!   reports its bound port, serves one Session, wipes its ephemeral profile
//!   after it ends, and exits 0; non-loopback without TLS is refused for both
//!   `--listen` and `--connect` (AC3).
//! - `hello` from either Product (`collie` or `foxhound`) is accepted as
//!   Collie, and another protocol major is refused in the reply to `hello`
//!   before any other message (AC4).
//! - Both executables (`goodfetch-collie` and `goodfetch-foxhound`) carry
//!   `browser-host` (AC5).
//! - A Browser host Session refuses `egress.local_addresses` with
//!   `local_address_unavailable` (issue 638).
#![expect(
    clippy::disallowed_types,
    reason = "these tests spawn Browser host processes and loopback TCP forwarders outside the engine (ADR 0060)"
)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use goodfetch_conformance::{
    EngineMode, EngineTarget, ProtocolSuite, ProvingGround, run_protocol_suite,
};
use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::cli::BROWSER_HOST;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::home::{self, RUN_TRACE_PROVENANCE, RUNS};
use goodfetch_protocol::page::browser_host::BrowserHostReady;
use goodfetch_protocol::result_document::{CapabilityResult, CaseOutcome, Outcome};
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, ProvingGround as LocalCopy, TestEnv, Tool, browser_cache,
    record_command, record_command_in, tools,
};
use rstest::rstest;
use serde_json::{Value, json};

/// Visibly fake non-secret test token written to `--token-file` in tests.
const TEST_TOKEN: &str = "browser-host-test-token-not-a-secret";

/// Maximum `browser-host` stderr bytes kept per host/forwarder for failure
/// diagnostics so a verbose child never grows unbounded memory or blocks on
/// a full stderr pipe.
const MAX_STDERR_BYTES: usize = 64 * 1024;

/// Serializes a filesystem path as a valid TOML string literal (escaping
/// Windows backslashes such as `\U` in `C:\Users\...`).
fn toml_path(path: &Path) -> String {
    toml::Value::String(path.display().to_string()).to_string()
}

/// Appends bounded text into `buffer`, truncating at `MAX_STDERR_BYTES`.
fn push_bounded_stderr(buffer: &Mutex<String>, chunk: &str) {
    if let Ok(mut guard) = buffer.lock() {
        let remaining = MAX_STDERR_BYTES.saturating_sub(guard.len());
        if remaining == 0 {
            return;
        }
        if chunk.len() <= remaining {
            guard.push_str(chunk);
        } else {
            let mut end = remaining;
            while end > 0 && !chunk.is_char_boundary(end) {
                end -= 1;
            }
            guard.push_str(&chunk[..end]);
            guard.push_str("... [truncated]");
        }
    }
}

/// Drains `reader` up to `MAX_STDERR_BYTES` into `sink` so the child never
/// blocks on a full stderr pipe.
fn drain_bounded_stderr(mut reader: impl std::io::Read, sink: &Mutex<String>) {
    let mut buf = [0_u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => push_bounded_stderr(sink, &String::from_utf8_lossy(&buf[..n])),
        }
    }
}

/// Spawns a real `<executable> browser-host --listen 127.0.0.1:0 --token-file <path>`
/// process and reads its [`BrowserHostReady`] JSON line from stdout.
struct SpawnedBrowserHost {
    child: Child,
    ready: BrowserHostReady,
    folder: PathBuf,
    home: PathBuf,
    recorded: bool,
    stderr: Arc<Mutex<String>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl SpawnedBrowserHost {
    fn start(executable: &Path, env: &TestEnv, browsers: &Path, token_path: &Path) -> Self {
        Self::start_with_args(executable, env, browsers, token_path, &[])
    }

    fn start_with_args(
        executable: &Path,
        env: &TestEnv,
        browsers: &Path,
        token_path: &Path,
        extra: &[&str],
    ) -> Self {
        let mut child = Command::new(executable)
            .env_clear()
            .envs(env.env())
            .env(BROWSERS_PATH_VARIABLE, browsers)
            .args([BROWSER_HOST, "--listen", "127.0.0.1:0", "--token-file"])
            .arg(token_path)
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = Arc::new(Mutex::new(String::new()));
        let stderr_sink = Arc::clone(&stderr);
        let child_stderr = child.stderr.take().unwrap();
        let stderr_thread = thread::spawn(move || drain_bounded_stderr(child_stderr, &stderr_sink));
        let stdout = child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let read = reader.read_line(&mut line).unwrap();
        if read == 0 {
            let status = child.wait().ok();
            let _ = stderr_thread.join();
            let captured = stderr.lock().map(|g| g.clone()).unwrap_or_default();
            panic!(
                "browser-host exited before printing BrowserHostReady (status={status:?}):\n{captured}"
            );
        }
        let ready: BrowserHostReady = serde_json::from_str(line.trim()).unwrap_or_else(|error| {
            panic!("invalid BrowserHostReady `{line}`: {error}");
        });
        // Keep draining stdout in background so the child never blocks on write.
        thread::spawn(move || {
            let mut sink = String::new();
            let _ = reader.read_to_string(&mut sink);
        });
        Self {
            child,
            ready,
            folder: env.folder().to_path_buf(),
            home: env.home().to_path_buf(),
            recorded: false,
            stderr,
            stderr_thread: Some(stderr_thread),
        }
    }

    fn record_exit(&mut self, exit: Option<i32>) {
        if self.recorded || !self.folder.is_dir() {
            return;
        }
        self.recorded = true;
        if let Err(error) = record_command_in(&self.folder, &[BROWSER_HOST], exit)
            && !std::thread::panicking()
        {
            panic!("the test's command record cannot be written: {error}");
        }
    }

    fn wait_exit(mut self) -> std::process::ExitStatus {
        let status = self.child.wait().unwrap();
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
        self.record_exit(status.code());
        status
    }

    fn wait_exit_with_stderr(mut self) -> (std::process::ExitStatus, String) {
        let status = self.child.wait().unwrap();
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
        self.record_exit(status.code());
        let stderr = self.stderr.lock().map(|g| g.clone()).unwrap_or_default();
        (status, stderr)
    }
}

impl Drop for SpawnedBrowserHost {
    fn drop(&mut self) {
        let exit = match self.child.try_wait() {
            Ok(Some(status)) => status.code(),
            Ok(None) => {
                let _ = self.child.kill();
                self.child.wait().ok().and_then(|status| status.code())
            }
            Err(_) => None,
        };
        self.record_exit(exit);
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Loopback TCP front-end that spawns a fresh `goodfetch-collie browser-host --listen 127.0.0.1:0`
/// for each Session connection from the engine, mirroring how an orchestrator
/// hands each Session an ephemeral Browser host pod without adding any
/// test-only mode to `browser-host`.
struct PerSessionBrowserHost {
    address: SocketAddr,
    stop: Arc<AtomicBool>,
    stderr: Arc<Mutex<String>>,
    handle: Option<JoinHandle<()>>,
}

impl PerSessionBrowserHost {
    fn start(
        executable: PathBuf,
        host_env: std::collections::BTreeMap<String, String>,
        record_folder: PathBuf,
        browsers: PathBuf,
        token_path: PathBuf,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let stderr = Arc::new(Mutex::new(String::new()));
        let stderr_sink = Arc::clone(&stderr);
        let handle = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((client, _)) => {
                        let exe = executable.clone();
                        let env = host_env.clone();
                        let folder = record_folder.clone();
                        let browsers = browsers.clone();
                        let token = token_path.clone();
                        let sink = Arc::clone(&stderr_sink);
                        workers.push(thread::spawn(move || {
                            proxy_one_session(
                                client, &exe, &env, &folder, &browsers, &token, &sink,
                            );
                        }));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            for worker in workers {
                let _ = worker.join();
            }
        });
        Self {
            address,
            stop,
            stderr,
            handle: Some(handle),
        }
    }

    fn stop_and_take_stderr(mut self) -> String {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.address);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.stderr.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl Drop for PerSessionBrowserHost {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.address);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn finish_proxied_child(
    mut child: Child,
    stderr_thread: JoinHandle<()>,
    record_folder: &Path,
    kill: bool,
) {
    if kill {
        let _ = child.kill();
    }
    let exit = child.wait().ok().and_then(|status| status.code());
    if record_folder.is_dir() {
        let _ = record_command_in(record_folder, &[BROWSER_HOST], exit);
    }
    let _ = stderr_thread.join();
}

fn proxy_one_session(
    mut client: TcpStream,
    executable: &Path,
    host_env: &std::collections::BTreeMap<String, String>,
    record_folder: &Path,
    browsers: &Path,
    token_path: &Path,
    stderr_sink: &Arc<Mutex<String>>,
) {
    let Ok(mut child) = Command::new(executable)
        .env_clear()
        .envs(host_env)
        .env(BROWSERS_PATH_VARIABLE, browsers)
        .args([BROWSER_HOST, "--listen", "127.0.0.1:0", "--token-file"])
        .arg(token_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    else {
        return;
    };
    let child_stderr = child.stderr.take().unwrap();
    let sink = Arc::clone(stderr_sink);
    let stderr_thread = thread::spawn(move || drain_bounded_stderr(child_stderr, &sink));
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        finish_proxied_child(child, stderr_thread, record_folder, true);
        return;
    }
    let Ok(ready) = serde_json::from_str::<BrowserHostReady>(line.trim()) else {
        finish_proxied_child(child, stderr_thread, record_folder, true);
        return;
    };
    let Ok(mut backend) = TcpStream::connect(&ready.address) else {
        finish_proxied_child(child, stderr_thread, record_folder, true);
        return;
    };
    let _ = client.set_nonblocking(false);
    let mut client_r = client.try_clone().unwrap();
    let mut backend_w = backend.try_clone().unwrap();
    let c2b = thread::spawn(move || {
        let _ = std::io::copy(&mut client_r, &mut backend_w);
        let _ = backend_w.shutdown(Shutdown::Write);
    });
    let _ = std::io::copy(&mut backend, &mut client);
    let _ = client.shutdown(Shutdown::Write);
    let _ = c2b.join();
    finish_proxied_child(child, stderr_thread, record_folder, false);
}

/// Drives a short JSON-RPC session against an Attached engine executable and
/// returns the title/text evaluated on the Proving ground's home page.
fn run_same_program(env: &TestEnv, browsers: &Path, page_url: &str) -> Value {
    let collie = std::env::var_os("GOODFETCH_TEST_OLDER_ENGINE").map_or_else(
        || tools().unwrap().path(Tool::Collie).unwrap().to_path_buf(),
        PathBuf::from,
    );
    let mut child = Command::new(&collie)
        .env_clear()
        .envs(env.env())
        .env(BROWSERS_PATH_VARIABLE, browsers)
        .arg(goodfetch_protocol::cli::ATTACHED_ENGINE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut rpc = |msg: Value| -> Value {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            let read = stdout.read_line(&mut line).unwrap();
            assert!(read > 0, "engine closed stdout before replying to {msg}");
            let parsed: Value = serde_json::from_str(line.trim()).unwrap();
            if parsed.get("id").is_some() {
                return parsed;
            }
        }
    };

    let hello = rpc(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "hello",
        "params": {
            "protocol_version": PROTOCOL_VERSION.to_string(),
            "surface": "rust",
            "needs": "collie",
            "product_version": "0.0.0",
        }
    }));
    assert!(hello.get("result").is_some(), "{hello}");

    let started = rpc(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "run.start",
        "params": { "run_id": "same-program" }
    }));
    assert!(started.get("result").is_some(), "{started}");

    let session = rpc(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "run.new_session",
        "params": { "run_id": "same-program" }
    }));
    let session_id = session["result"]["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("expected session_id: {session}"))
        .to_owned();

    let page = rpc(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "session.new_page",
        "params": { "session_id": session_id }
    }));
    let page_id = page["result"]["page_id"]
        .as_str()
        .unwrap_or_else(|| panic!("expected page_id: {page}"))
        .to_owned();

    let navigated = rpc(json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "page.goto",
        "params": { "page_id": page_id, "url": page_url }
    }));
    assert!(navigated.get("result").is_some(), "{navigated}");

    let evaluated = rpc(json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "page.evaluate",
        "params": {
            "page_id": page_id,
            "function": "() => ({ title: document.title, href: location.href })"
        }
    }));
    assert!(evaluated.get("result").is_some(), "{evaluated}");

    let closed = rpc(json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "session.close",
        "params": { "session_id": session_id }
    }));
    assert!(closed.get("result").is_some(), "{closed}");

    let finished = rpc(json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "run.finish",
        "params": { "run_id": "same-program" }
    }));
    assert!(finished.get("result").is_some(), "{finished}");

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "engine exited with {status}");
    evaluated["result"]["value"].clone()
}

/// Sends one JSON-RPC line over a TCP stream and reads back the matching
/// JSON-RPC reply line (skipping any intervening server notifications such as
/// `$/run_trace`).
fn tcp_exchange(stream: &mut TcpStream, message: &Value) -> Option<Value> {
    writeln!(stream, "{message}").unwrap();
    stream.flush().unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).unwrap();
        if read == 0 {
            return None;
        }
        let parsed: Value = serde_json::from_str(line.trim()).unwrap();
        if parsed.get("id").is_some() {
            return Some(parsed);
        }
    }
}

/// One part of the Page API conformance suite run through `browser-host`:
/// its name (used in the kept document filename) and its capabilities.
type BrowserHostPagePart = (&'static str, &'static [&'static str]);

const BROWSER_HOST_SESSIONS: BrowserHostPagePart = (
    "sessions",
    &["sessions.default", "sessions", "sessions.page_check"],
);
const BROWSER_HOST_SESSIONS_BLOCKED: BrowserHostPagePart =
    ("sessions-blocked", &["sessions.blocked"]);
const BROWSER_HOST_NAVIGATION_CORE: BrowserHostPagePart = (
    "navigation-core",
    &[
        "navigation",
        "navigation.back_forward_cache",
        "navigation.failures",
    ],
);
const BROWSER_HOST_NAVIGATION_DELIVERY: BrowserHostPagePart = (
    "navigation-delivery",
    &[
        "navigation.redirects",
        "navigation.cut_documents",
        "navigation.decoding",
        "navigation.downloads",
    ],
);
const BROWSER_HOST_FORMATS: BrowserHostPagePart = ("formats", &["formats"]);
const BROWSER_HOST_FORMATS_EXTRACTOR: BrowserHostPagePart =
    ("formats-extractor", &["formats.extractor"]);
const BROWSER_HOST_LOCATORS_GUARD: BrowserHostPagePart = ("locators-guard", &["locators.guard"]);
const BROWSER_HOST_LOCATORS_INPUT: BrowserHostPagePart = ("locators-input", &["locators.input"]);
const BROWSER_HOST_INTERACTION_READ: BrowserHostPagePart =
    ("interaction-read", &["dialogs", "popups", "read"]);
const BROWSER_HOST_WAITS: BrowserHostPagePart = ("waits", &["waits"]);
const BROWSER_HOST_ROUTES: BrowserHostPagePart =
    ("routes", &["routes", "routes.interception_order"]);
const BROWSER_HOST_EVENTS_BODIES: BrowserHostPagePart = ("events-bodies", &["events", "bodies"]);
const BROWSER_HOST_PAGE_STATES: BrowserHostPagePart = (
    "page-states",
    &["page_states.service_workers", "page_states.prerendering"],
);
const BROWSER_HOST_CLEAN_UP_BLOCKING: BrowserHostPagePart = (
    "clean-up-blocking",
    &[
        "clean_up.filter_lists",
        "clean_up.never_block",
        "clean_up.blocking_off",
        "clean_up.block_resources",
    ],
);
const BROWSER_HOST_CLEAN_UP_HIDING: BrowserHostPagePart = ("clean-up-hiding", &["clean_up.hiding"]);
const BROWSER_HOST_CLEAN_UP_CONSENT: BrowserHostPagePart =
    ("clean-up-consent", &["clean_up.consent"]);
const BROWSER_HOST_CLEAN_UP_CONSENT_WALLS: BrowserHostPagePart =
    ("clean-up-consent-walls", &["clean_up.consent_walls"]);
const BROWSER_HOST_PAGE_REQUEST: BrowserHostPagePart = (
    "page-request",
    &[
        "page_request",
        "page_request.fetch_edge",
        "page_request.decoding",
    ],
);
const BROWSER_HOST_PAGE_FUNCTIONS: BrowserHostPagePart = ("page-functions", &["page_functions"]);
const BROWSER_HOST_PAGE_FUNCTIONS_SCROLL: BrowserHostPagePart =
    ("page-functions-scroll", &["page_functions.scroll_collect"]);

/// All 20 balanced parts of the Page API conformance suite driven through
/// `browser-host`, spanning every applicable capability (#753 AC1, #754 AC2).
const BROWSER_HOST_PAGE_PARTS: [BrowserHostPagePart; 20] = [
    BROWSER_HOST_SESSIONS,
    BROWSER_HOST_SESSIONS_BLOCKED,
    BROWSER_HOST_NAVIGATION_CORE,
    BROWSER_HOST_NAVIGATION_DELIVERY,
    BROWSER_HOST_FORMATS,
    BROWSER_HOST_FORMATS_EXTRACTOR,
    BROWSER_HOST_LOCATORS_GUARD,
    BROWSER_HOST_LOCATORS_INPUT,
    BROWSER_HOST_INTERACTION_READ,
    BROWSER_HOST_WAITS,
    BROWSER_HOST_ROUTES,
    BROWSER_HOST_EVENTS_BODIES,
    BROWSER_HOST_PAGE_STATES,
    BROWSER_HOST_CLEAN_UP_BLOCKING,
    BROWSER_HOST_CLEAN_UP_HIDING,
    BROWSER_HOST_CLEAN_UP_CONSENT,
    BROWSER_HOST_CLEAN_UP_CONSENT_WALLS,
    BROWSER_HOST_PAGE_REQUEST,
    BROWSER_HOST_PAGE_FUNCTIONS,
    BROWSER_HOST_PAGE_FUNCTIONS_SCROLL,
];

/// Every applicable Page API capability expected across [`BROWSER_HOST_PAGE_PARTS`].
const EXPECTED_BROWSER_HOST_CAPABILITIES: [&str; 37] = [
    "bodies",
    "clean_up.block_resources",
    "clean_up.blocking_off",
    "clean_up.consent",
    "clean_up.consent_walls",
    "clean_up.filter_lists",
    "clean_up.hiding",
    "clean_up.never_block",
    "dialogs",
    "events",
    "formats",
    "formats.extractor",
    "locators.guard",
    "locators.input",
    "navigation",
    "navigation.back_forward_cache",
    "navigation.cut_documents",
    "navigation.decoding",
    "navigation.downloads",
    "navigation.failures",
    "navigation.redirects",
    "page_functions",
    "page_functions.scroll_collect",
    "page_request",
    "page_request.decoding",
    "page_request.fetch_edge",
    "page_states.prerendering",
    "page_states.service_workers",
    "popups",
    "read",
    "routes",
    "routes.interception_order",
    "sessions",
    "sessions.blocked",
    "sessions.default",
    "sessions.page_check",
    "waits",
];

#[test]
fn browser_host_page_parts_cover_all_applicable_capabilities_once() {
    let mut part_names: Vec<&str> = BROWSER_HOST_PAGE_PARTS
        .iter()
        .map(|(name, _)| *name)
        .collect();
    part_names.sort_unstable();
    let unique_names = part_names.len();
    part_names.dedup();
    assert_eq!(
        part_names.len(),
        unique_names,
        "browser-host page part names must be unique"
    );

    let mut covered: Vec<&str> = BROWSER_HOST_PAGE_PARTS
        .iter()
        .flat_map(|(_, capabilities)| capabilities.iter().copied())
        .collect();
    covered.sort_unstable();
    assert_eq!(
        covered,
        EXPECTED_BROWSER_HOST_CAPABILITIES.as_slice(),
        "browser-host page parts must cover all 37 applicable capabilities without gaps or duplicates"
    );
    ProtocolSuite::page()
        .with_capabilities(&covered)
        .expect("every browser-host capability must exist in ProtocolSuite::page()");
}

/// AC1 + AC3: Page API conformance cases run through `browser-host` on loopback
/// when only `browser.host` is configured in user configuration.
///
/// Split into 20 balanced cases so nextest schedules each group in its own
/// process with its own ephemeral Browser host and keeps every case well under
/// the 300s test timeout even on slower Windows/macOS runners (ADR 0064).
///
/// Covers: `story:5-108`, `setting:browser.host`, `command:browser-host`
#[rstest]
#[case::sessions(BROWSER_HOST_SESSIONS)]
#[case::sessions_blocked(BROWSER_HOST_SESSIONS_BLOCKED)]
#[case::navigation_core(BROWSER_HOST_NAVIGATION_CORE)]
#[case::navigation_delivery(BROWSER_HOST_NAVIGATION_DELIVERY)]
#[case::formats(BROWSER_HOST_FORMATS)]
#[case::formats_extractor(BROWSER_HOST_FORMATS_EXTRACTOR)]
#[case::locators_guard(BROWSER_HOST_LOCATORS_GUARD)]
#[case::locators_input(BROWSER_HOST_LOCATORS_INPUT)]
#[case::interaction_read(BROWSER_HOST_INTERACTION_READ)]
#[case::waits(BROWSER_HOST_WAITS)]
#[case::routes(BROWSER_HOST_ROUTES)]
#[case::events_bodies(BROWSER_HOST_EVENTS_BODIES)]
#[case::page_states(BROWSER_HOST_PAGE_STATES)]
#[case::clean_up_blocking(BROWSER_HOST_CLEAN_UP_BLOCKING)]
#[case::clean_up_hiding(BROWSER_HOST_CLEAN_UP_HIDING)]
#[case::clean_up_consent(BROWSER_HOST_CLEAN_UP_CONSENT)]
#[case::clean_up_consent_walls(BROWSER_HOST_CLEAN_UP_CONSENT_WALLS)]
#[case::page_request(BROWSER_HOST_PAGE_REQUEST)]
#[case::page_functions(BROWSER_HOST_PAGE_FUNCTIONS)]
#[case::page_functions_scroll(BROWSER_HOST_PAGE_FUNCTIONS_SCROLL)]
fn a_session_driven_through_browser_host_passes_page_api_conformance_cases(
    #[case] (part_name, capabilities): BrowserHostPagePart,
) {
    let env = TestEnv::new();
    let host_env = TestEnv::new();
    let browsers = browser_cache(&env).unwrap();
    let collie = tools().unwrap().path(Tool::Collie).unwrap().to_path_buf();
    let copy = LocalCopy::start(&env, env.seed()).unwrap();
    let proving_ground = ProvingGround::local(&copy.address().to_string());

    let token_path = env.folder().join("browser-host.token");
    std::fs::write(&token_path, TEST_TOKEN).unwrap();
    let forwarder = PerSessionBrowserHost::start(
        collie.clone(),
        host_env.env().clone(),
        host_env.folder().to_path_buf(),
        browsers.clone(),
        token_path.clone(),
    );

    env.user_configuration(&format!(
        "browser.host = {{ address = \"{}\", token_file = {} }}\n",
        forwarder.address,
        toml_path(&token_path)
    ));

    let mut environment = env.env().clone();
    environment.insert(
        BROWSERS_PATH_VARIABLE.to_owned(),
        browsers.display().to_string(),
    );
    let target = EngineTarget {
        executable: collie,
        mode: EngineMode::Attached,
        environment,
        folder: env.folder().to_path_buf(),
    };

    let suite = ProtocolSuite::page()
        .with_capabilities(capabilities)
        .unwrap();
    let document = run_protocol_suite(&suite, &target, &proving_ground).unwrap();
    crate::keep(&document, &format!("page-collie-browser-host-{part_name}"));
    let host_stderr = forwarder.stop_and_take_stderr();

    let expected: Vec<(&str, Outcome)> = capabilities
        .iter()
        .map(|capability| (*capability, Outcome::Proved))
        .collect();
    let actual: Vec<(&str, Outcome)> = document
        .capabilities()
        .iter()
        .map(|capability| (capability.name(), capability.outcome()))
        .collect();
    let cases: Vec<(&str, CaseOutcome)> = document
        .capabilities()
        .iter()
        .flat_map(CapabilityResult::cases)
        .map(|case| (case.facts().id.as_str(), case.outcome()))
        .collect();
    let failed_checks: Vec<String> = document
        .capabilities()
        .iter()
        .flat_map(CapabilityResult::cases)
        .flat_map(|case| {
            case.facts().entries.iter().flat_map(|entry| {
                entry
                    .checks
                    .iter()
                    .filter(|check| !check.passed)
                    .map(|check| {
                        format!(
                            "{}: {} (evidence: {:?})",
                            case.facts().id,
                            check.name,
                            entry.evidence
                        )
                    })
            })
        })
        .collect();
    assert_eq!(
        actual, expected,
        "{part_name}: {cases:?}\nfailed checks: {failed_checks:#?}\nbrowser-host stderr:\n{host_stderr}"
    );
}

/// AC3: The same program runs locally and through a single `--listen 127.0.0.1:0`
/// Browser host with only configuration changed; the Browser host reports its
/// bound port, serves one Session, wipes its ephemeral profile folder after it
/// ends, and exits 0.
///
/// Covers: `story:5-108`, `setting:browser.host`, `command:browser-host`
#[test]
fn the_same_program_runs_locally_and_through_browser_host_and_wipes_its_profile() {
    let local_env = TestEnv::new();
    let remote_env = TestEnv::new();
    let host_env = TestEnv::new();
    let copy = LocalCopy::start(&local_env, local_env.seed()).unwrap();
    let url = format!("http://{}/", copy.address());
    let browsers = browser_cache(&local_env).unwrap();
    let collie = tools().unwrap().path(Tool::Collie).unwrap().to_path_buf();

    local_env.user_configuration("egress.private_ranges = [\"127.0.0.0/8\"]\n");
    let local_result = run_same_program(&local_env, &browsers, &url);

    let host_exe = std::env::var_os("GOODFETCH_TEST_OLDER_BROWSER_HOST")
        .map_or_else(|| collie.clone(), PathBuf::from);
    let token_path = host_env.folder().join("host.token");
    std::fs::write(&token_path, TEST_TOKEN).unwrap();
    let host = SpawnedBrowserHost::start(&host_exe, &host_env, &browsers, &token_path);
    let bound: SocketAddr = host.ready.address.parse().unwrap();
    assert!(
        bound.port() > 0,
        "expected ephemeral bound port: {:?}",
        host.ready
    );
    assert_eq!(host.ready.product, Product::Collie);

    remote_env.user_configuration(&format!(
        "egress.private_ranges = [\"127.0.0.0/8\"]\nbrowser.host = {{ address = \"{}\", token_file = {} }}\n",
        host.ready.address,
        toml_path(&token_path)
    ));

    let remote_result = run_same_program(&remote_env, &browsers, &url);
    assert_eq!(remote_result, local_result);

    let host_home = host.home.clone();
    let (exit, host_stderr) = host.wait_exit_with_stderr();
    assert!(
        exit.success(),
        "browser-host exited with {exit}:\n{host_stderr}"
    );

    // Ephemeral profile folder wiped; no Run index entries written in host_home.
    let leftovers: Vec<_> = std::fs::read_dir(&host_home)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("browser-host-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "ephemeral profile folders were not wiped: {leftovers:?}"
    );
}

/// AC3: A listening Browser host serves at most one Session and refuses a
/// second `run.new_session` call.
///
/// Covers: `story:5-108`, `command:browser-host`
#[test]
fn a_listening_browser_host_serves_one_session_and_refuses_a_second() {
    let host_env = TestEnv::new();
    let browsers = browser_cache(&host_env).unwrap();
    let collie = tools().unwrap().path(Tool::Collie).unwrap().to_path_buf();
    let token_path = host_env.folder().join("single.token");
    std::fs::write(&token_path, TEST_TOKEN).unwrap();

    let host = SpawnedBrowserHost::start(&collie, &host_env, &browsers, &token_path);
    let mut stream = TcpStream::connect(&host.ready.address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();

    let hello = tcp_exchange(
        &mut stream,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "hello",
            "params": {
                "protocol_version": PROTOCOL_VERSION.to_string(),
                "surface": "rust",
                "needs": "collie",
                "product_version": "0.0.0",
                "token": TEST_TOKEN,
            }
        }),
    )
    .unwrap();
    assert!(hello.get("result").is_some(), "{hello}");

    let started = tcp_exchange(
        &mut stream,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "run.start",
            "params": { "run_id": "one-session" }
        }),
    )
    .unwrap();
    assert!(started.get("result").is_some(), "{started}");

    let first = tcp_exchange(
        &mut stream,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "run.new_session",
            "params": { "run_id": "one-session" }
        }),
    )
    .unwrap();
    assert!(first.get("result").is_some(), "{first}");

    let second = tcp_exchange(
        &mut stream,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "run.new_session",
            "params": { "run_id": "one-session" }
        }),
    )
    .unwrap();
    assert_eq!(second["error"]["data"]["code"], json!("closed"), "{second}");

    drop(stream);
    assert!(host.wait_exit().success());
}

/// AC3: A non-loopback address without TLS is refused for both `--listen` and
/// `--connect`.
///
/// Covers: `story:5-108`, `command:browser-host`
#[test]
fn browser_host_refuses_non_loopback_address_without_tls() {
    let env = TestEnv::new();
    let collie = tools().unwrap().path(Tool::Collie).unwrap().to_path_buf();
    let token_path = env.folder().join("refused.token");
    std::fs::write(&token_path, TEST_TOKEN).unwrap();

    for args in [
        vec![BROWSER_HOST, "--listen", "192.0.2.1:9444", "--token-file"],
        vec![
            BROWSER_HOST,
            "--connect",
            "ws://192.0.2.1:9444",
            "--token-file",
        ],
    ] {
        let output = Command::new(&collie)
            .env_clear()
            .envs(env.env())
            .args(&args)
            .arg(&token_path)
            .output()
            .unwrap();
        record_command(&env, &[BROWSER_HOST], output.status.code()).unwrap();
        assert!(
            !output.status.success(),
            "expected refusal for {args:?}, got success"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("non-loopback") || stderr.contains("TLS"),
            "expected TLS/non-loopback message for {args:?}, got: {stderr}"
        );
    }
}

/// AC4: A `hello` from an engine of either Product (`collie` or `foxhound`) is
/// accepted as Collie; another protocol major is refused in the reply to
/// `hello` before any other message.
///
/// Covers: `story:5-108`, `command:browser-host`
#[test]
fn browser_host_accepts_hello_from_either_product_as_collie_and_refuses_another_major() {
    let env = TestEnv::new();
    let browsers = browser_cache(&env).unwrap();
    let collie = tools().unwrap().path(Tool::Collie).unwrap().to_path_buf();
    let token_path = env.folder().join("hello.token");
    std::fs::write(&token_path, TEST_TOKEN).unwrap();

    for needed_product in ["collie", "foxhound"] {
        let host = SpawnedBrowserHost::start(&collie, &env, &browsers, &token_path);
        let mut stream = TcpStream::connect(&host.ready.address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let reply = tcp_exchange(
            &mut stream,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "hello",
                "params": {
                    "protocol_version": PROTOCOL_VERSION.to_string(),
                    "surface": "rust",
                    "needs": needed_product,
                    "product_version": "0.0.0",
                    "token": TEST_TOKEN,
                }
            }),
        )
        .unwrap();
        assert_eq!(
            reply["result"]["product"],
            json!("collie"),
            "expected Collie reply for needs={needed_product}: {reply}"
        );
        drop(stream);
        assert!(host.wait_exit().success());
    }

    // Another protocol major is refused in the reply to `hello` before any other message.
    let host = SpawnedBrowserHost::start(&collie, &env, &browsers, &token_path);
    let mut stream = TcpStream::connect(&host.ready.address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let wrong_major = format!("{}.0", PROTOCOL_VERSION.major + 1);
    let reply = tcp_exchange(
        &mut stream,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "hello",
            "params": {
                "protocol_version": wrong_major,
                "surface": "rust",
                "needs": "collie",
                "product_version": "0.0.0",
                "token": TEST_TOKEN,
            }
        }),
    )
    .unwrap();
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("protocol_version_unsupported"),
        "{reply}"
    );
    // Connection closes after refusing `hello`.
    let mut trailing = String::new();
    let mut reader = BufReader::new(stream);
    let after = reader.read_line(&mut trailing).unwrap_or(0);
    assert_eq!(
        after, 0,
        "expected connection close after major refusal, got `{trailing}`"
    );
    drop(host);
}

/// AC5: Both executables (`goodfetch-collie` and `goodfetch-foxhound`) carry
/// the `browser-host` command.
///
/// Covers: `story:5-108`, `command:browser-host`
#[test]
fn both_executables_carry_browser_host_command() {
    let env = TestEnv::new();
    for tool in [Tool::Collie, Tool::Foxhound] {
        let executable = tools().unwrap().path(tool).unwrap().to_path_buf();
        let output = Command::new(&executable)
            .env_clear()
            .envs(env.env())
            .args([BROWSER_HOST, "--help"])
            .output()
            .unwrap();
        record_command(&env, &[BROWSER_HOST], output.status.code()).unwrap();
        assert!(
            output.status.success(),
            "{tool:?} browser-host --help failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        for flag in ["--listen", "--connect", "--token-file"] {
            assert!(
                stdout.contains(flag),
                "{tool:?} browser-host --help missing `{flag}`: {stdout}"
            );
        }
    }
}

/// Issue 638 soft dependency: A Session with `egress.local_addresses` on a
/// Browser host is refused with `local_address_unavailable`.
///
/// Covers: `story:5-108`, `setting:browser.host`, `setting:egress.local_addresses`, `error:local_address_unavailable`
#[test]
fn browser_host_session_refuses_egress_local_addresses() {
    let env = TestEnv::new();
    let browsers = browser_cache(&env).unwrap();
    let collie = tools().unwrap().path(Tool::Collie).unwrap().to_path_buf();
    let token_path = env.folder().join("local-addr.token");
    std::fs::write(&token_path, TEST_TOKEN).unwrap();

    env.user_configuration(&format!(
        "browser.host = {{ address = \"127.0.0.1:9444\", token_file = {} }}\n",
        toml_path(&token_path)
    ));

    let mut child = Command::new(&collie)
        .env_clear()
        .envs(env.env())
        .env(BROWSERS_PATH_VARIABLE, &browsers)
        .arg(goodfetch_protocol::cli::ATTACHED_ENGINE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut rpc = |msg: Value| -> Value {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            let read = stdout.read_line(&mut line).unwrap();
            assert!(read > 0, "engine closed stdout before replying to {msg}");
            let parsed: Value = serde_json::from_str(line.trim()).unwrap();
            if parsed.get("id").is_some() {
                return parsed;
            }
        }
    };

    let hello = rpc(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "hello",
        "params": {
            "protocol_version": PROTOCOL_VERSION.to_string(),
            "surface": "rust",
            "needs": "collie",
            "product_version": "0.0.0",
        }
    }));
    assert!(hello.get("result").is_some(), "{hello}");

    let started = rpc(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "run.start",
        "params": {
            "run_id": "local-addr-refused",
            "settings": {
                "egress": {
                    "local_addresses": ["127.0.0.1"]
                }
            }
        }
    }));
    assert!(started.get("result").is_some(), "{started}");

    let opened = rpc(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "run.new_session",
        "params": { "run_id": "local-addr-refused" }
    }));
    assert_eq!(
        opened["error"]["data"]["code"],
        json!("local_address_unavailable"),
        "{opened}"
    );

    drop(stdin);
    let _ = child.wait();
}

/// Issue 754: A Browser host enforces ADR 0017's egress policy on hosted
/// traffic, refuses `page.lend` unless `--allow-raw-cdp` is passed, allows
/// `page.lend` once enabled, and serves no Daemon/HTTP listener/Run index.
///
/// Covers: `story:5-109`, `command:browser-host`, `operation:page.lend`, `error:egress_refused`, `error:capability_unavailable`
#[test]
fn browser_host_enforces_egress_raw_cdp_opt_in_and_minimal_surface() {
    let host_env = TestEnv::new();
    let engine_env = TestEnv::new();
    let browsers = browser_cache(&host_env).unwrap();
    let collie = tools().unwrap().path(Tool::Collie).unwrap().to_path_buf();
    let token_path = host_env.folder().join("host754.token");
    std::fs::write(&token_path, TEST_TOKEN).unwrap();

    // 1. Default Browser host (WITHOUT --allow-raw-cdp): private address
    //    blocked by egress policy, `page.lend` refused with capability_unavailable.
    let host_default = SpawnedBrowserHost::start(&collie, &host_env, &browsers, &token_path);

    // AC4: verify via /proc/<pid> that the Browser host owns ONLY its single
    // `--listen` TCP listening socket (no MCP, HTTP, or Daemon listeners) and
    // creates no Run index (`runs.sqlite`).
    assert_only_single_listening_socket(host_default.ready.pid, &host_default.ready.address);
    assert!(
        !host_default.home.join("runs.sqlite").exists(),
        "browser-host must not create a Run index"
    );
    engine_env.user_configuration(&format!(
        "browser.host = {{ address = \"{}\", token_file = {} }}\n",
        host_default.ready.address,
        toml_path(&token_path)
    ));

    let mut child = Command::new(&collie)
        .env_clear()
        .envs(engine_env.env())
        .env(BROWSERS_PATH_VARIABLE, &browsers)
        .arg(goodfetch_protocol::cli::ATTACHED_ENGINE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut rpc = |msg: Value| -> Value {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        serde_json::from_str(line.trim()).unwrap()
    };

    let hello = rpc(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "hello",
        "params": {
            "protocol_version": PROTOCOL_VERSION,
            "surface": "rust",
            "needs": "collie",
            "product_version": "0.0.0",
        }
    }));
    assert!(hello.get("result").is_some(), "{hello}");

    let started = rpc(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "run.start",
        "params": { "run_id": "host-754" }
    }));
    assert!(started.get("result").is_some(), "{started}");

    let opened = rpc(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "run.new_session",
        "params": { "run_id": "host-754" }
    }));
    let session_id = opened["result"]["session_id"].as_str().unwrap().to_owned();
    let page = rpc(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "session.new_page",
        "params": { "session_id": session_id }
    }));
    let page_id = page["result"]["page_id"].as_str().unwrap().to_owned();

    // Private address is blocked by the Browser host's egress policy.
    let private_nav = rpc(json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "page.goto",
        "params": { "page_id": page_id, "url": "http://127.0.0.1:8080/" }
    }));
    assert_eq!(
        private_nav["error"]["data"]["code"],
        json!("egress_refused"),
        "hosted Session must block private address: {private_nav}"
    );

    // Without --allow-raw-cdp, page.lend is refused with capability_unavailable.
    let lend_disabled = rpc(json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "page.lend",
        "params": { "page_id": page_id }
    }));
    assert_eq!(
        lend_disabled["error"]["data"]["code"],
        json!("capability_unavailable"),
        "hosted page.lend must be refused without --allow-raw-cdp: {lend_disabled}"
    );

    let _ = rpc(json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "session.close",
        "params": { "session_id": session_id }
    }));
    let _ = rpc(json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "run.finish",
        "params": { "run_id": "host-754" }
    }));
    drop(stdin);
    let _ = child.wait();
    assert!(host_default.wait_exit().success());

    // 2. With --allow-raw-cdp, page.lend succeeds on the hosted page.
    let host_raw = SpawnedBrowserHost::start_with_args(
        &collie,
        &host_env,
        &browsers,
        &token_path,
        &["--allow-raw-cdp"],
    );
    engine_env.user_configuration(&format!(
        "browser.host = {{ address = \"{}\", token_file = {} }}\n",
        host_raw.ready.address,
        toml_path(&token_path)
    ));

    let mut child2 = Command::new(&collie)
        .env_clear()
        .envs(engine_env.env())
        .env(BROWSERS_PATH_VARIABLE, &browsers)
        .arg(goodfetch_protocol::cli::ATTACHED_ENGINE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin2 = child2.stdin.take().unwrap();
    let mut reader2 = BufReader::new(child2.stdout.take().unwrap());
    let mut rpc2 = |msg: Value| -> Value {
        writeln!(stdin2, "{msg}").unwrap();
        stdin2.flush().unwrap();
        let mut line = String::new();
        assert!(reader2.read_line(&mut line).unwrap() > 0);
        serde_json::from_str(line.trim()).unwrap()
    };

    let _ = rpc2(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "hello",
        "params": {
            "protocol_version": PROTOCOL_VERSION,
            "surface": "rust",
            "needs": "collie",
            "product_version": "0.0.0",
        }
    }));
    let _ = rpc2(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "run.start",
        "params": { "run_id": "host-754-raw" }
    }));
    let opened2 = rpc2(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "run.new_session",
        "params": { "run_id": "host-754-raw" }
    }));
    let session_id2 = opened2["result"]["session_id"].as_str().unwrap().to_owned();
    let page2 = rpc2(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "session.new_page",
        "params": { "session_id": session_id2 }
    }));
    let page_id2 = page2["result"]["page_id"].as_str().unwrap().to_owned();

    let lent = rpc2(json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "page.lend",
        "params": { "page_id": page_id2 }
    }));
    assert!(
        lent.get("result").is_some()
            && lent["result"]["url"]
                .as_str()
                .is_some_and(|u| u.starts_with("ws://")),
        "hosted page.lend must succeed with --allow-raw-cdp: {lent}"
    );
    let cdp_endpoint_id = lent["result"]["cdp_endpoint_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let closed_lend = rpc2(json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "cdp_endpoint.close",
        "params": { "cdp_endpoint_id": cdp_endpoint_id }
    }));
    assert!(closed_lend.get("result").is_some(), "{closed_lend}");

    // Prove `cdp_endpoint.close` actually reached the Browser host and ended
    // the lend: a second `page.lend` on the same page succeeds immediately
    // with a fresh endpoint ID (a leaked lend would fail/keep the old attach).
    let re_lent = rpc2(json!({
        "jsonrpc": "2.0",
        "id": 60,
        "method": "page.lend",
        "params": { "page_id": page_id2 }
    }));
    let second_eid = re_lent["result"]["cdp_endpoint_id"]
        .as_str()
        .unwrap_or_else(|| panic!("expected re-lend after cdp_endpoint.close: {re_lent}"))
        .to_owned();
    assert_ne!(second_eid, cdp_endpoint_id);
    let closed_second = rpc2(json!({
        "jsonrpc": "2.0",
        "id": 61,
        "method": "cdp_endpoint.close",
        "params": { "cdp_endpoint_id": second_eid }
    }));
    assert!(closed_second.get("result").is_some(), "{closed_second}");

    let _ = rpc2(json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "session.close",
        "params": { "session_id": session_id2 }
    }));
    let _ = rpc2(json!({
        "jsonrpc": "2.0",
        "id": 8,
        "method": "run.finish",
        "params": { "run_id": "host-754-raw" }
    }));
    drop(stdin2);
    let _ = child2.wait();
    assert!(host_raw.wait_exit().success());
}

/// On Linux, inspects `/proc/<pid>/fd` and `/proc/<pid>/net/tcp{,6}` to prove
/// `browser-host` listens on ONLY its single `--listen` socket (no MCP, HTTP,
/// or Daemon listeners; issue 754 AC4).
fn assert_only_single_listening_socket(pid: u32, expected_addr: &str) {
    #[cfg(target_os = "linux")]
    {
        use std::collections::BTreeSet;
        let expected: SocketAddr = expected_addr.parse().unwrap();
        let fd_dir = format!("/proc/{pid}/fd");
        let mut socket_inodes = BTreeSet::new();
        for entry in std::fs::read_dir(&fd_dir).unwrap().flatten() {
            if let Ok(target) = std::fs::read_link(entry.path())
                && let Some(s) = target.to_str()
                && let Some(inode) = s.strip_prefix("socket:[").and_then(|r| r.strip_suffix(']'))
            {
                socket_inodes.insert(inode.to_owned());
            }
        }
        let mut listening_ports = Vec::new();
        for proc_net in [
            format!("/proc/{pid}/net/tcp"),
            format!("/proc/{pid}/net/tcp6"),
        ] {
            if let Ok(text) = std::fs::read_to_string(&proc_net) {
                for line in text.lines().skip(1) {
                    let cols: Vec<&str> = line.split_whitespace().collect();
                    if cols.len() >= 10
                        && cols[3] == "0A"
                        && socket_inodes.contains(cols[9])
                        && let Some((_, port_hex)) = cols[1].split_once(':')
                        && let Ok(port) = u16::from_str_radix(port_hex, 16)
                    {
                        listening_ports.push(port);
                    }
                }
            }
        }
        assert_eq!(
            listening_ports,
            vec![expected.port()],
            "browser-host (pid {pid}) must listen only on its --listen port {}, found {listening_ports:?}",
            expected.port()
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, expected_addr);
    }
}

/// Issue 753 / D41: `goodfetch-foxhound browser-host` reports `Product::Foxhound`
/// (never hardcoded `Product::Collie`) and serves a Collie engine Session cleanly.
///
/// Covers: `story:5-108`, `command:browser-host`
#[test]
fn foxhound_browser_host_announces_foxhound_product_and_serves_session() {
    let host_env = TestEnv::new();
    let engine_env = TestEnv::new();
    let copy = LocalCopy::start(&engine_env, engine_env.seed()).unwrap();
    let url = format!("http://{}/", copy.address());
    let browsers = browser_cache(&host_env).unwrap();
    let foxhound = tools().unwrap().path(Tool::Foxhound).unwrap().to_path_buf();
    let token_path = host_env.folder().join("fh-host.token");
    std::fs::write(&token_path, TEST_TOKEN).unwrap();

    let host = SpawnedBrowserHost::start(&foxhound, &host_env, &browsers, &token_path);
    assert_eq!(
        host.ready.product,
        Product::Foxhound,
        "foxhound browser-host must report Product::Foxhound: {:?}",
        host.ready
    );

    engine_env.user_configuration(&format!(
        "egress.private_ranges = [\"127.0.0.0/8\"]\nbrowser.host = {{ address = \"{}\", token_file = {} }}\n",
        host.ready.address,
        toml_path(&token_path)
    ));
    let evaluated = run_same_program(&engine_env, &browsers, &url);
    assert!(evaluated.get("title").is_some(), "{evaluated}");
    assert!(host.wait_exit().success());
}

/// Issue 754 AC1 / D22 & Issue 653 AC2: a certificate exception pinned on a
/// Browser host works through the host's relay, reports the terminated host
/// in Provenance (`tls_terminated`) and its first pin back to the engine
/// (`certs.list`), and a subsequent fresh Browser host receives that pin from
/// the engine and stops with `certificate_changed` when the server presents a
/// different key.
///
/// Covers: `story:4-42`, `story:5-109`, `error:certificate_changed`, `setting:tls.accept_invalid_certs`, `operation:certs.list`
#[test]
fn browser_host_syncs_cert_pins_and_reports_first_pin_back_to_engine() {
    let engine_env = TestEnv::new();
    let host1_env = TestEnv::new();
    let host2_env = TestEnv::new();
    let browsers = browser_cache(&engine_env).unwrap();
    let collie = tools().unwrap().path(Tool::Collie).unwrap().to_path_buf();
    let token_path = engine_env.folder().join("cert-pin.token");
    std::fs::write(&token_path, TEST_TOKEN).unwrap();

    let host_name = "expired.certificates.test";
    let copy1 = LocalCopy::start(&engine_env, 101).unwrap();
    let url1 = format!("https://{host_name}:{}/", copy1.address().port());
    let resolve1 = json!({ (host_name): [copy1.address().ip().to_string()] });

    let host1 = SpawnedBrowserHost::start(&collie, &host1_env, &browsers, &token_path);
    engine_env.user_configuration(&format!(
        "egress.private_ranges = [\"127.0.0.0/8\"]\nbrowser.host = {{ address = \"{}\", token_file = {} }}\n",
        host1.ready.address,
        toml_path(&token_path)
    ));

    let run_once = |env: &TestEnv, run_id: &str, resolve: Value, url: &str| -> (Value, Value) {
        let mut child = Command::new(&collie)
            .env_clear()
            .envs(env.env())
            .env(BROWSERS_PATH_VARIABLE, &browsers)
            .arg(goodfetch_protocol::cli::ATTACHED_ENGINE)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut rpc = |msg: Value| -> Value {
            writeln!(stdin, "{msg}").unwrap();
            stdin.flush().unwrap();
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                let parsed: Value = serde_json::from_str(line.trim()).unwrap();
                if parsed.get("id").is_some() {
                    return parsed;
                }
            }
        };
        let _ = rpc(json!({
            "jsonrpc": "2.0", "id": 1, "method": "hello",
            "params": {
                "protocol_version": PROTOCOL_VERSION.to_string(),
                "surface": "rust", "needs": "collie", "product_version": "0.0.0",
            }
        }));
        let _ = rpc(json!({
            "jsonrpc": "2.0", "id": 2, "method": "run.start",
            "params": {
                "run_id": run_id,
                "settings": {
                    "network": { "resolve": resolve },
                    "tls": { "accept_invalid_certs": { (host_name): null } },
                }
            }
        }));
        let opened = rpc(json!({
            "jsonrpc": "2.0", "id": 3, "method": "run.new_session",
            "params": { "run_id": run_id }
        }));
        let sid = opened["result"]["session_id"].as_str().unwrap().to_owned();
        let page = rpc(json!({
            "jsonrpc": "2.0", "id": 4, "method": "session.new_page",
            "params": { "session_id": sid }
        }));
        let pid = page["result"]["page_id"].as_str().unwrap().to_owned();
        let nav = rpc(json!({
            "jsonrpc": "2.0", "id": 5, "method": "page.goto",
            "params": { "page_id": pid, "url": url }
        }));
        let certs = rpc(json!({
            "jsonrpc": "2.0", "id": 6, "method": "certs.list", "params": {}
        }));
        let _ = rpc(json!({
            "jsonrpc": "2.0", "id": 7, "method": "session.close",
            "params": { "session_id": sid }
        }));
        let _ = rpc(json!({
            "jsonrpc": "2.0", "id": 8, "method": "run.finish",
            "params": { "run_id": run_id }
        }));
        drop(stdin);
        let _ = child.wait();
        (nav, certs)
    };

    // Host 1: pins on first use and reports pin back to engine's known_certificates.
    let (nav1, certs1) = run_once(&engine_env, "pin-host-1", resolve1, &url1);
    assert!(
        nav1.get("result").is_some(),
        "first pin navigation failed: {nav1}"
    );
    assert!(host1.wait_exit().success());
    let pins = certs1["result"]["pins"].as_array().unwrap();
    assert!(
        pins.iter().any(|p| p["host"] == json!(host_name)),
        "expected first pin reported back to engine certs.list: {certs1}"
    );
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let provenance_path = home::per_major(engine_env.home(), &version)
        .join(RUNS)
        .join("pin-host-1")
        .join(RUN_TRACE_PROVENANCE);
    let provenance_text = std::fs::read_to_string(&provenance_path).unwrap_or_default();
    let terminated: Vec<Value> = provenance_text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["action"] == json!("tls_terminated"))
        .collect();
    assert!(
        terminated.iter().any(|entry| {
            entry["host"] == json!(host_name)
                && entry["exception"] == json!("trust_on_first_use")
                && entry["spki_sha256"]
                    .as_str()
                    .is_some_and(|key| key.starts_with("sha256/"))
        }),
        "expected Browser host Session to report tls_terminated for {host_name} in {}: {terminated:?}",
        provenance_path.display()
    );
    drop(copy1);

    // Host 2 (fresh ephemeral home) against Proving ground with a different seed/key:
    // engine syncs the pin before run.start, so host 2 stops with certificate_changed.
    let copy2 = LocalCopy::start(&engine_env, 202).unwrap();
    let url2 = format!("https://{host_name}:{}/", copy2.address().port());
    let resolve2 = json!({ (host_name): [copy2.address().ip().to_string()] });
    let host2 = SpawnedBrowserHost::start(&collie, &host2_env, &browsers, &token_path);
    engine_env.user_configuration(&format!(
        "egress.private_ranges = [\"127.0.0.0/8\"]\nbrowser.host = {{ address = \"{}\", token_file = {} }}\n",
        host2.ready.address,
        toml_path(&token_path)
    ));
    let (nav2, _) = run_once(&engine_env, "pin-host-2", resolve2, &url2);
    assert_eq!(
        nav2["error"]["data"]["code"],
        json!("certificate_changed"),
        "second fresh Browser host must receive synced pin and stop with certificate_changed: {nav2}"
    );
    assert!(host2.wait_exit().success());
}

/// Issue 756 AC1–AC2 / D24: a person's own Browser host (`browser-host --connect`)
/// connects out to the engine (`mode = "personal"`), wipes nothing in the
/// person's home, raises a `"your browser is offline"` Human pause when it
/// disconnects, and clears the pause when it reconnects.
///
/// Covers: `story:5-111`, `command:browser-host`, `setting:browser.host`
#[test]
fn personal_browser_host_connects_out_pauses_offline_reconnects_and_wipes_nothing() {
    const MAX_BIND_ATTEMPTS: usize = 16;

    let engine_env = TestEnv::new();
    let person_env = TestEnv::new();
    let copy = LocalCopy::start(&engine_env, engine_env.seed()).unwrap();
    let url = format!("http://{}/", copy.address());
    let browsers = browser_cache(&engine_env).unwrap();
    let collie = tools().unwrap().path(Tool::Collie).unwrap().to_path_buf();
    let token_path = person_env.folder().join("personal.token");
    std::fs::write(&token_path, TEST_TOKEN).unwrap();

    // Sentinel file inside the person's home that `--connect` must never wipe.
    std::fs::create_dir_all(person_env.home()).unwrap();
    let sentinel = person_env.home().join("personal-profile-sentinel.txt");
    std::fs::write(&sentinel, "do-not-wipe").unwrap();

    let start_stdout_reader = |stdout: std::process::ChildStdout| -> mpsc::Receiver<Value> {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(parsed) = serde_json::from_str::<Value>(line.trim())
                    && tx.send(parsed).is_err()
                {
                    break;
                }
                line.clear();
            }
        });
        rx
    };

    let rpc =
        |stdin: &mut std::process::ChildStdin, rx: &mpsc::Receiver<Value>, msg: Value| -> Value {
            let expected_id = msg.get("id").cloned();
            writeln!(stdin, "{msg}").unwrap();
            stdin.flush().unwrap();
            loop {
                let parsed = rx.recv().expect("engine stdout closed before RPC reply");
                if parsed.get("id") == expected_id.as_ref() && parsed.get("method").is_none() {
                    return parsed;
                }
            }
        };

    let spawn_personal_now = |connect_addr: &str| -> Child {
        Command::new(&collie)
            .env_clear()
            .envs(person_env.env())
            .env(BROWSERS_PATH_VARIABLE, &browsers)
            .args([
                BROWSER_HOST,
                "--connect",
                &format!("ws://{connect_addr}"),
                "--token-file",
            ])
            .arg(&token_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };

    // Guard the ephemeral-port TOCTOU window: retry with a fresh loopback port
    // ONLY when `PersonalHostRegistry` reports an OS bind collision (`AddrInUse`).
    let mut attempt = 0;
    let (run_id, listen_addr, mut engine, mut stdin, rx, mut host1, sid) = loop {
        attempt += 1;
        let run_id = if attempt == 1 {
            "personal-756".to_owned()
        } else {
            format!("personal-756-{attempt}")
        };
        let free_port = {
            let probe = TcpListener::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap().port()
        };
        let listen_addr = format!("127.0.0.1:{free_port}");

        engine_env.user_configuration(&format!(
            "egress.private_ranges = [\"127.0.0.0/8\"]\n\
             browser.host = {{ address = \"{listen_addr}\", token_file = {}, mode = \"personal\" }}\n",
            toml_path(&token_path)
        ));

        let mut engine = Command::new(&collie)
            .env_clear()
            .envs(engine_env.env())
            .env(BROWSERS_PATH_VARIABLE, &browsers)
            .arg(goodfetch_protocol::cli::ATTACHED_ENGINE)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = engine.stdin.take().unwrap();
        let rx = start_stdout_reader(engine.stdout.take().unwrap());

        let _ = rpc(
            &mut stdin,
            &rx,
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "hello",
                "params": {
                    "protocol_version": PROTOCOL_VERSION.to_string(),
                    "surface": "rust", "needs": "collie", "product_version": "0.0.0",
                }
            }),
        );
        let _ = rpc(
            &mut stdin,
            &rx,
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "run.start",
                "params": { "run_id": run_id }
            }),
        );

        // Send `run.new_session` (which binds the engine's personal listener and
        // waits for `browser-host --connect`). Poll stdout for an immediate bind
        // error before probing `listen_addr` so bind collisions or non-AddrInUse
        // errors return immediately without spawning `browser-host` against a
        // foreign listener or spinning for 5s.
        writeln!(
            stdin,
            "{}",
            json!({
                "jsonrpc": "2.0", "id": 3, "method": "run.new_session",
                "params": { "run_id": run_id }
            })
        )
        .unwrap();
        stdin.flush().unwrap();

        let mut early_opened: Option<Value> = None;
        for attempt_poll in 0..250 {
            let poll_timeout = if attempt_poll == 0 {
                Duration::from_millis(100)
            } else {
                Duration::from_millis(20)
            };
            match rx.recv_timeout(poll_timeout) {
                Ok(parsed)
                    if parsed.get("id") == Some(&json!(3)) && parsed.get("method").is_none() =>
                {
                    early_opened = Some(parsed);
                    break;
                }
                Ok(_) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    drop(stdin);
                    let _ = engine.wait();
                    panic!("engine stdout closed before run.new_session reply (attempt {attempt})");
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if TcpStream::connect(&listen_addr).is_ok() {
                while let Ok(parsed) = rx.try_recv() {
                    if parsed.get("id") == Some(&json!(3)) && parsed.get("method").is_none() {
                        early_opened = Some(parsed);
                        break;
                    }
                }
                break;
            }
        }

        let (mut host1, opened) = if let Some(opened) = early_opened {
            (None, opened)
        } else {
            let mut host = spawn_personal_now(&listen_addr);
            let opened = loop {
                let Ok(parsed) = rx.recv() else {
                    let _ = host.kill();
                    let _ = host.wait();
                    drop(stdin);
                    let _ = engine.wait();
                    panic!("engine stdout closed before run.new_session reply (attempt {attempt})");
                };
                if parsed.get("id") == Some(&json!(3)) && parsed.get("method").is_none() {
                    break parsed;
                }
            };
            (Some(host), opened)
        };
        if let Some(sid) = opened["result"]["session_id"].as_str() {
            break (
                run_id,
                listen_addr,
                engine,
                stdin,
                rx,
                host1.expect("personal host spawned before session_id"),
                sid.to_owned(),
            );
        }
        let bind_collision = opened["error"]["message"].as_str().is_some_and(|message| {
            let lower = message.to_ascii_lowercase();
            message.contains("could not bind personal Browser host listener")
                && (lower.contains("address in use")
                    || lower.contains("already in use")
                    || lower.contains("only one usage of each socket address"))
        });
        if bind_collision && attempt < MAX_BIND_ATTEMPTS {
            if let Some(mut host) = host1.take() {
                let _ = host.kill();
                let _ = host.wait();
            }
            let _ = rpc(
                &mut stdin,
                &rx,
                json!({
                    "jsonrpc": "2.0", "id": 998, "method": "run.finish",
                    "params": { "run_id": run_id }
                }),
            );
            drop(stdin);
            let _ = engine.wait();
            continue;
        }
        if let Some(mut host) = host1.take() {
            let _ = host.kill();
            let _ = host.wait();
        }
        drop(stdin);
        let _ = engine.wait();
        panic!("expected personal session_id (attempt {attempt}): {opened}");
    };
    let page = rpc(
        &mut stdin,
        &rx,
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "session.new_page",
            "params": { "session_id": sid }
        }),
    );
    let pid = page["result"]["page_id"].as_str().unwrap().to_owned();
    let nav = rpc(
        &mut stdin,
        &rx,
        json!({
            "jsonrpc": "2.0", "id": 5, "method": "page.goto",
            "params": { "page_id": pid, "url": url }
        }),
    );
    assert!(nav.get("result").is_some(), "personal goto failed: {nav}");

    // Simulate machine sleep / disconnect: kill host1 and observe "your browser is offline" pause.
    let _ = host1.kill();
    let status1 = host1.wait().unwrap();
    record_command(&person_env, &[BROWSER_HOST], status1.code()).unwrap();

    let mut saw_offline_pause = false;
    for attempt in 0..40 {
        let progress = rpc(
            &mut stdin,
            &rx,
            json!({
                "jsonrpc": "2.0", "id": 100 + attempt, "method": "run.progress",
                "params": { "run_id": run_id }
            }),
        );
        if let Some(pauses) = progress["result"]["pauses"].as_array()
            && pauses
                .iter()
                .any(|p| p["reason"] == json!("your browser is offline"))
        {
            saw_offline_pause = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        saw_offline_pause,
        "expected Run progress to show Human pause `your browser is offline` after personal Browser host disconnected"
    );

    // Reconnect a second personal Browser host with the same Session token;
    // the offline Human pause must clear automatically.
    let mut host2 = spawn_personal_now(&listen_addr);
    let mut pause_cleared = false;
    for attempt in 0..60 {
        let progress = rpc(
            &mut stdin,
            &rx,
            json!({
                "jsonrpc": "2.0", "id": 200 + attempt, "method": "run.progress",
                "params": { "run_id": run_id }
            }),
        );
        if let Some(pauses) = progress["result"]["pauses"].as_array()
            && pauses.is_empty()
        {
            pause_cleared = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        pause_cleared,
        "expected `your browser is offline` Human pause to clear once personal Browser host reconnected"
    );

    let _ = rpc(
        &mut stdin,
        &rx,
        json!({
            "jsonrpc": "2.0", "id": 999, "method": "run.finish",
            "params": { "run_id": run_id }
        }),
    );
    drop(stdin);
    let _ = engine.wait();
    let _ = host2.kill();
    let status2 = host2.wait().unwrap();
    record_command(&person_env, &[BROWSER_HOST], status2.code()).unwrap();

    // Non-wiping check: sentinel file intact and no ephemeral `browser-host-*` dir left behind.
    assert_eq!(
        std::fs::read_to_string(&sentinel).unwrap(),
        "do-not-wipe",
        "personal browser-host --connect must never wipe the person's home"
    );
}

/// Issue 755 AC2 / D23: over a real TCP Browser host link, when the Browser
/// host answers `hello` with an incompatible protocol version (`2.0` vs engine
/// `0.1`), the engine refuses the handshake and sends NO `run.start` over the
/// wire.
///
/// Covers: `story:5-110`
#[test]
fn lower_minor_browser_host_refuses_newer_calls_before_crossing_wire() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let saw_run_start = Arc::new(AtomicBool::new(false));
    let saw_flag = Arc::clone(&saw_run_start);

    let peer = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        let req: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(req["method"], json!("hello"));
        let reply = json!({
            "jsonrpc": "2.0",
            "id": req["id"],
            "result": {
                "protocol_version": "2.0",
                "product": "collie",
                "product_version": "2.0.0",
                "engine_instance": "newer-major-host",
                "timeouts": [],
            }
        });
        writeln!(stream, "{reply}").unwrap();
        stream.flush().unwrap();

        let mut next = String::new();
        while reader.read_line(&mut next).unwrap_or(0) > 0 {
            if let Ok(msg) = serde_json::from_str::<Value>(next.trim())
                && msg.get("method").and_then(Value::as_str) == Some("run.start")
            {
                saw_flag.store(true, Ordering::SeqCst);
            }
            next.clear();
        }
    });

    let env = TestEnv::new();
    let browsers = browser_cache(&env).unwrap();
    let collie = tools().unwrap().path(Tool::Collie).unwrap().to_path_buf();
    let token_path = env.folder().join("skew.token");
    std::fs::write(&token_path, TEST_TOKEN).unwrap();
    env.user_configuration(&format!(
        "browser.host = {{ address = \"{addr}\", token_file = {} }}\n",
        toml_path(&token_path)
    ));

    let mut child = Command::new(&collie)
        .env_clear()
        .envs(env.env())
        .env(BROWSERS_PATH_VARIABLE, &browsers)
        .arg(goodfetch_protocol::cli::ATTACHED_ENGINE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut rpc = |msg: Value| -> Value {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            let parsed: Value = serde_json::from_str(line.trim()).unwrap();
            if parsed.get("id").is_some() {
                return parsed;
            }
        }
    };

    let _ = rpc(json!({
        "jsonrpc": "2.0", "id": 1, "method": "hello",
        "params": {
            "protocol_version": PROTOCOL_VERSION.to_string(),
            "surface": "rust", "needs": "collie", "product_version": "0.0.0",
        }
    }));
    let _ = rpc(json!({
        "jsonrpc": "2.0", "id": 2, "method": "run.start",
        "params": { "run_id": "skew-755" }
    }));
    let opened = rpc(json!({
        "jsonrpc": "2.0", "id": 3, "method": "run.new_session",
        "params": { "run_id": "skew-755" }
    }));
    assert!(
        opened.get("error").is_some(),
        "expected version refusal over live link: {opened}"
    );
    let msg = opened["error"]["message"].as_str().unwrap();
    assert!(msg.contains("2.0") && msg.contains("0.1"), "{msg}");

    let _ = rpc(json!({
        "jsonrpc": "2.0", "id": 4, "method": "run.finish",
        "params": { "run_id": "skew-755" }
    }));
    drop(stdin);
    let _ = child.wait();
    peer.join().unwrap();
    assert!(
        !saw_run_start.load(Ordering::SeqCst),
        "run.start must never cross the wire when Browser host protocol major differs"
    );
}
