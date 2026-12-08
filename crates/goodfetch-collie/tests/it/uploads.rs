//! Program file uploads and file choosers through Collie's executable
//! (spec #577, issue #3287; ADRs 0056 and 0085; SA-13; pitfall B23):
//! - `locator.set_input_files` with a local `path`, with in-memory bytes
//!   (`name` + `content_base64`), and with a streamed `run.upload_file`
//!   handle (`upload_id`) uploads the exact bytes the Proving ground
//!   (`navigation/6`) receives, through both an Attached engine and a
//!   Daemon (#220), staging files into `<run_folder>/uploads/...` and
//!   setting them through `DOM.setFileInputFiles`.
//! - On a Daemon with accounts (`accounts.enabled = true`, or an Exposed
//!   Daemon `daemon run`), an engine-local `path` is refused before any
//!   filesystem read, while streamed `run.upload_file` + `upload_id` and
//!   in-memory uploads succeed.
//! - `page.on` `"file_chooser"` intercepts native file chooser dialogs,
//!   emits `page.file_chooser`, and `file_chooser.set_files` attaches
//!   chosen files through `DOM.setFileInputFiles` (enforcing single-file
//!   multiplicity immediately with `target_unsupported`).
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests stage local fixture files, inspect staged uploads, and poll the Proving ground oracle on their own thread"
)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use data_encoding::BASE64;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::page::PageOpened;
use goodfetch_test_client::{Attached, DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, ProvingGround, RuntimeFile, TestEnv, ToolStatus, browser_cache, cli,
};
use rstest::rstest;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::daemon::{StopsTheDaemon, runtime_file, short_idle};
use crate::daemon_run::{ANY_PORT, Foreground, token as foreground_token};
use crate::page::{BROWSER_DEADLINE, allow_private};
use crate::{COLLIE, daemon_hello};

const SEED: u64 = 3287;
const EFFECT_WAIT: Duration = Duration::from_secs(10);
const UPLOAD_BYTES: &[u8] = b"goodfetch-upload\n";

/// A JSON-RPC Client talking to either an Attached engine over stdio or a
/// Daemon over its socket / TCP listener.
enum Peer {
    Attached(Attached),
    Daemon(DaemonClient),
}

impl Peer {
    fn send(&mut self, message: &Value) {
        match self {
            Self::Attached(engine) => engine.send(message),
            Self::Daemon(client) => client.send(message),
        }
    }

    fn next(&mut self) -> Value {
        match self {
            Self::Attached(engine) => engine.next().expect("attached engine closed unexpectedly"),
            Self::Daemon(client) => client.next().expect("daemon closed unexpectedly"),
        }
    }

    fn finish(self) {
        if let Self::Attached(engine) = self {
            let _ = engine.finish();
        }
    }
}

/// Thin JSON-RPC exchange helper over [`Peer`] supporting streaming
/// `run.upload_file` (`$/credit` + `$/upload_chunk`) and `page.on` events.
struct Session {
    peer: Peer,
    next_id: i64,
}

impl Session {
    fn new(peer: Peer) -> Self {
        Self { peer, next_id: 1 }
    }

    fn request(&mut self, method: &str, params: &Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        self.peer.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        id
    }

    fn notify(&mut self, method: &str, params: &Value) {
        self.peer.send(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }));
    }

    fn answer(&mut self, id: i64) -> Value {
        loop {
            let message = self.peer.next();
            if message.get("method").is_none() && message["id"] == json!(id) {
                return message;
            }
        }
    }

    fn call(&mut self, method: &str, params: &Value) -> Value {
        let id = self.request(method, params);
        self.answer(id)
    }

    /// Streams `bytes` into `run_id` using `run.upload_file` and
    /// `$/upload_chunk`, strictly respecting `$/credit` grants.
    fn upload_file(
        &mut self,
        run_id: &str,
        name: &str,
        mime_type: Option<&str>,
        bytes: &[u8],
        chunk_size: usize,
    ) -> Value {
        let mut params = json!({ "run_id": run_id, "name": name });
        if let Some(mime) = mime_type {
            params["mime_type"] = json!(mime);
        }
        let id = self.request("run.upload_file", &params);

        let chunks: Vec<&[u8]> = if bytes.is_empty() {
            vec![&[]]
        } else {
            bytes.chunks(chunk_size.max(1)).collect()
        };
        let mut sent = 0usize;
        let mut credits = 0u64;

        loop {
            let message = self.peer.next();
            if message.get("method").is_none() && message["id"] == json!(id) {
                return message;
            }
            if message["method"] == json!("$/credit") && message["params"]["id"] == json!(id) {
                credits =
                    credits.saturating_add(message["params"]["credits"].as_u64().unwrap_or(0));
                while credits > 0 && sent < chunks.len() {
                    let chunk = chunks[sent];
                    let end = sent + 1 == chunks.len();
                    credits -= 1;
                    sent += 1;
                    self.notify(
                        "$/upload_chunk",
                        &json!({
                            "id": id,
                            "data_base64": BASE64.encode(chunk),
                            "end": end,
                        }),
                    );
                }
            }
        }
    }

    /// Arms a `page.on` `"file_chooser"` listener and grants credits.
    fn listen_file_chooser(&mut self, page_id: &str) -> i64 {
        let id = self.request(
            "page.on",
            &json!({ "page_id": page_id, "event": "file_chooser" }),
        );
        self.notify("$/credit", &json!({ "id": id, "credits": 32 }));
        id
    }

    /// Clicks `selector` and waits for both the `locator.click` response and
    /// the `page.file_chooser` event on `listen_id`.
    fn click_for_file_chooser(
        &mut self,
        page_id: &str,
        selector: &str,
        listen_id: i64,
    ) -> (Value, Value) {
        let click_id = self.request(
            "locator.click",
            &json!({ "locator": { "page_id": page_id, "selector": selector } }),
        );
        let mut click_answer: Option<Value> = None;
        let mut chooser_event: Option<Value> = None;
        while click_answer.is_none() || chooser_event.is_none() {
            let message = self.peer.next();
            if message.get("method").is_none() && message["id"] == json!(click_id) {
                click_answer = Some(message);
                continue;
            }
            if message["method"] == json!("$/events")
                && message["params"]["id"] == json!(listen_id)
                && let Some(events) = message["params"]["events"].as_array()
            {
                for event in events {
                    if event["event"] == json!("page.file_chooser") && chooser_event.is_none() {
                        chooser_event = Some(event["data"].clone());
                    }
                }
            }
        }
        (click_answer.unwrap(), chooser_event.unwrap())
    }

    fn eval(&mut self, page_id: &str, function: &str) -> Value {
        let answer = self.call(
            "page.evaluate",
            &json!({ "page_id": page_id, "function": function, "world": "isolated" }),
        );
        assert!(answer.get("result").is_some(), "{answer}");
        answer["result"]["value"].clone()
    }

    fn finish(self) {
        self.peer.finish();
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn run_settings(proving_ground: &ProvingGround) -> Map<String, Value> {
    let resolve: Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), json!([address])))
        .collect();
    let mut settings = Map::new();
    allow_private(&mut settings, resolve.keys());
    settings.insert("network".to_owned(), json!({ "resolve": resolve }));
    settings
}

fn wait_oracle(proving_ground: &ProvingGround, task: &str) -> Value {
    let started = Instant::now();
    loop {
        let verdict = proving_ground.judge(task, ToolStatus::Success).unwrap();
        if verdict["outcome"] == "verified" || started.elapsed() > EFFECT_WAIT {
            return verdict;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn start_attached(env: &TestEnv, cache: &Path) -> Session {
    let mut engine = Attached::start_with(env, COLLIE, BROWSER_DEADLINE, |command| {
        command.env(BROWSERS_PATH_VARIABLE, cache);
    });
    let opened = engine.open(&Hello::needing(Product::Collie).surface(Surface::SdkTypescript));
    assert!(opened.get("result").is_some(), "{opened}");
    Session::new(Peer::Attached(engine))
}

fn start_local_daemon<'a>(
    env: &'a TestEnv,
    cache: &Path,
    extra_config: &str,
) -> (StopsTheDaemon<'a>, Session) {
    if extra_config.is_empty() {
        short_idle(env, 60_000);
    } else {
        env.user_configuration(&format!("daemon.idle_timeout = 60000\n{extra_config}"));
    }
    let stops = StopsTheDaemon::of(env, COLLIE);
    let output = cli(env, COLLIE)
        .env(BROWSERS_PATH_VARIABLE, cache)
        .args(["daemon", "start", "--json"])
        .run()
        .unwrap();
    assert_eq!(output.exit, Some(0), "{}", output.stderr);
    let found = RuntimeFile::read(&runtime_file(env)).unwrap();
    let mut client = DaemonClient::connect_within(&found.endpoint, BROWSER_DEADLINE);
    let opened = client.open(&daemon_hello(&found.token));
    assert!(opened.get("result").is_some(), "{opened}");
    (stops, Session::new(Peer::Daemon(client)))
}

fn start_run_on_upload_page(
    session: &mut Session,
    proving_ground: &ProvingGround,
    run_id: &str,
) -> String {
    let started = session.call(
        "run.start",
        &json!({ "run_id": run_id, "settings": run_settings(proving_ground) }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let opened = session.call("run.new_page", &json!({ "run_id": run_id }));
    let page: PageOpened = serde_json::from_value(opened["result"].clone())
        .unwrap_or_else(|error| panic!("{error}: {opened}"));
    let url = proving_ground.start_url("navigation/6").unwrap();
    let went = session.call("page.goto", &json!({ "page_id": page.page_id, "url": url }));
    assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");
    page.page_id.0
}

fn has_staged_upload(env: &TestEnv, run_id: &str, expected_name: &str) -> bool {
    let uploads_dir = HomeLayout::of(env.home())
        .run_folder(run_id)
        .join("uploads");
    if !uploads_dir.is_dir() {
        return false;
    }
    let mut stack: Vec<PathBuf> = vec![uploads_dir];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().and_then(|n| n.to_str()) == Some(expected_name) {
                return true;
            }
        }
    }
    false
}

#[derive(Clone, Copy, Debug)]
enum EngineKind {
    Attached,
    Daemon,
}

#[derive(Clone, Copy, Debug)]
enum UploadSource {
    Path,
    InMemory,
    Streamed,
}

/// Pitfall B23: `locator.set_input_files` with a local `path`, with an
/// in-memory file (`name` + `content_base64`), and with a streamed
/// `run.upload_file` (`upload_id`) stages into the Run's directory and
/// uploads the exact bytes the Proving ground (`navigation/6`) receives,
/// through both an Attached engine and a Daemon (#220).
///
/// Covers: story:5-36, operation:locator.set_input_files, operation:run.upload_file
#[rstest]
#[case::attached_path(EngineKind::Attached, UploadSource::Path)]
#[case::attached_in_memory(EngineKind::Attached, UploadSource::InMemory)]
#[case::attached_streamed(EngineKind::Attached, UploadSource::Streamed)]
#[case::daemon_path(EngineKind::Daemon, UploadSource::Path)]
#[case::daemon_in_memory(EngineKind::Daemon, UploadSource::InMemory)]
#[case::daemon_streamed(EngineKind::Daemon, UploadSource::Streamed)]
fn b23_set_input_files_uploads_to_proving_ground(
    #[case] engine_kind: EngineKind,
    #[case] source: UploadSource,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let run_id = "b23-upload";

    let (_stops, mut session) = match engine_kind {
        EngineKind::Attached => (None, start_attached(&env, &cache)),
        EngineKind::Daemon => {
            let (stops, session) = start_local_daemon(&env, &cache, "");
            (Some(stops), session)
        }
    };
    let page_id = start_run_on_upload_page(&mut session, &proving_ground, run_id);

    let file_spec = match source {
        UploadSource::Path => {
            let local_file = env.folder().join("upload.txt");
            std::fs::write(&local_file, UPLOAD_BYTES).unwrap();
            json!({ "path": local_file.to_string_lossy() })
        }
        UploadSource::InMemory => json!({
            "name": "upload.txt",
            "mime_type": "text/plain",
            "content_base64": BASE64.encode(UPLOAD_BYTES),
        }),
        UploadSource::Streamed => {
            let uploaded =
                session.upload_file(run_id, "upload.txt", Some("text/plain"), UPLOAD_BYTES, 6);
            assert!(uploaded.get("result").is_some(), "{uploaded}");
            assert_eq!(uploaded["result"]["name"], json!("upload.txt"));
            assert_eq!(uploaded["result"]["size"], json!(UPLOAD_BYTES.len()));
            assert_eq!(
                uploaded["result"]["sha256"],
                json!(sha256_hex(UPLOAD_BYTES))
            );
            json!({ "upload_id": uploaded["result"]["upload_id"] })
        }
    };

    let set = session.call(
        "locator.set_input_files",
        &json!({
            "locator": { "page_id": page_id, "selector": "#file" },
            "files": [file_spec],
        }),
    );
    assert_eq!(set["result"], json!({}), "{set}");
    assert!(
        has_staged_upload(&env, run_id, "upload.txt"),
        "uploaded file must be staged inside the Run's uploads directory"
    );

    let verdict = wait_oracle(&proving_ground, "navigation/6");
    let finished = session.call("run.finish", &json!({ "run_id": run_id }));
    assert!(finished.get("result").is_some(), "{finished}");
    session.finish();

    assert_eq!(verdict["outcome"], json!("verified"), "{verdict}");
}

#[derive(Clone, Copy, Debug)]
enum SharedDaemonKind {
    LocalWithAccounts,
    ExposedForeground,
}

/// Pitfall B23 & ADR 0056: on a Daemon with accounts (`accounts.enabled = true`)
/// or an Exposed Daemon (`daemon run`), passing a `path` on the engine's
/// machine to `locator.set_input_files` or `file_chooser.set_files` is refused
/// before touching disk, while streamed `run.upload_file` (`upload_id`) and
/// in-memory uploads succeed and deliver exact bytes to the Proving ground.
///
/// Covers: story:5-36, setting:accounts.enabled, operation:run.upload_file, operation:locator.set_input_files, operation:page.on, event:page.file_chooser, operation:file_chooser.set_files
#[rstest]
#[case::local_daemon_with_accounts(SharedDaemonKind::LocalWithAccounts)]
#[case::exposed_daemon(SharedDaemonKind::ExposedForeground)]
fn b23_daemon_with_accounts_refuses_engine_path_and_allows_streamed_and_in_memory(
    #[case] kind: SharedDaemonKind,
) {
    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let env = if matches!(kind, SharedDaemonKind::ExposedForeground) {
        env.with_variable(BROWSERS_PATH_VARIABLE, cache.to_str().unwrap())
    } else {
        env
    };
    let proving_ground = ProvingGround::start(&env, SEED + 1).unwrap();
    let run_id = "b23-accounts";

    // Sentinel file on the engine's machine that MUST NEVER be read.
    let sentinel = env.folder().join("engine-secret.txt");
    std::fs::write(&sentinel, b"engine-machine-secret\n").unwrap();

    let (_stops, mut foreground, mut session) = match kind {
        SharedDaemonKind::LocalWithAccounts => {
            let (stops, session) = start_local_daemon(&env, &cache, "accounts.enabled = true\n");
            (Some(stops), None, session)
        }
        SharedDaemonKind::ExposedForeground => {
            env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
            let mut daemon = Foreground::start(&env, COLLIE, &[]);
            let endpoint = daemon.serving();
            let tok = foreground_token(&env);
            let mut client = DaemonClient::connect_within(&endpoint, BROWSER_DEADLINE);
            let opened = client.open(&daemon_hello(&tok));
            assert!(opened.get("result").is_some(), "{opened}");
            (None, Some(daemon), Session::new(Peer::Daemon(client)))
        }
    };

    let page_id = start_run_on_upload_page(&mut session, &proving_ground, run_id);

    // 1. `locator.set_input_files` with an engine-local `path` is refused.
    let refused_locator = session.call(
        "locator.set_input_files",
        &json!({
            "locator": { "page_id": page_id, "selector": "#file" },
            "files": [{ "path": sentinel.to_string_lossy() }],
        }),
    );
    assert_eq!(
        refused_locator["error"]["data"]["code"],
        json!("invalid_params"),
        "{refused_locator}"
    );
    assert!(
        refused_locator["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Daemon with accounts"),
        "{refused_locator}"
    );
    assert_eq!(
        session.eval(
            &page_id,
            "() => document.querySelector('#file').files.length"
        ),
        json!(0)
    );

    // 2. `file_chooser.set_files` with an engine-local `path` is also refused.
    let listen_id = session.listen_file_chooser(&page_id);
    let (clicked, chooser) = session.click_for_file_chooser(&page_id, "#file", listen_id);
    assert_eq!(clicked["result"], json!({}), "{clicked}");
    let chooser_id = chooser["file_chooser_id"].as_str().unwrap().to_owned();

    let refused_chooser = session.call(
        "file_chooser.set_files",
        &json!({
            "file_chooser_id": chooser_id,
            "files": [{ "path": sentinel.to_string_lossy() }],
        }),
    );
    assert_eq!(
        refused_chooser["error"]["data"]["code"],
        json!("invalid_params"),
        "{refused_chooser}"
    );
    assert_eq!(
        session.eval(
            &page_id,
            "() => document.querySelector('#file').files.length"
        ),
        json!(0)
    );

    // 3. Streamed `run.upload_file` -> `file_chooser.set_files` succeeds and passes the oracle.
    let uploaded = session.upload_file(run_id, "upload.txt", Some("text/plain"), UPLOAD_BYTES, 5);
    assert!(uploaded.get("result").is_some(), "{uploaded}");
    let upload_id = uploaded["result"]["upload_id"].as_str().unwrap().to_owned();

    let set_streamed = session.call(
        "file_chooser.set_files",
        &json!({
            "file_chooser_id": chooser_id,
            "files": [{ "upload_id": upload_id }],
        }),
    );
    assert_eq!(set_streamed["result"], json!({}), "{set_streamed}");
    let verdict = wait_oracle(&proving_ground, "navigation/6");
    assert_eq!(verdict["outcome"], json!("verified"), "{verdict}");

    // 4. In-memory upload via `locator.set_input_files` also succeeds on Daemon with accounts.
    let set_mem = session.call(
        "locator.set_input_files",
        &json!({
            "locator": { "page_id": page_id, "selector": "#file" },
            "files": [{
                "name": "in-mem.txt",
                "mime_type": "text/plain",
                "content_base64": BASE64.encode(b"mem-ok\n"),
            }],
        }),
    );
    assert_eq!(set_mem["result"], json!({}), "{set_mem}");
    assert_eq!(
        session.eval(
            &page_id,
            "async () => { const f = document.querySelector('#file').files[0]; return { name: f.name, text: await f.text() }; }",
        ),
        json!({ "name": "in-mem.txt", "text": "mem-ok\n" })
    );

    session.notify("$/cancel", &json!({ "id": listen_id }));
    let cancelled = session.answer(listen_id);
    assert_eq!(
        cancelled["error"]["data"]["code"],
        json!("call_cancelled"),
        "{cancelled}"
    );
    let finished = session.call("run.finish", &json!({ "run_id": run_id }));
    assert!(finished.get("result").is_some(), "{finished}");
    session.finish();
    if let Some(mut daemon) = foreground.take() {
        assert!(daemon.terminate());
    }
}

/// Through a Daemon (#220), `page.on` `"file_chooser"` intercepts both single
/// and multiple `<input type="file">` choosers, `file_chooser.set_files`
/// refuses wrong multiplicity immediately with `target_unsupported`, and
/// multi-chunk streaming (> 128 KiB across multiple 64 KiB `$/upload_chunk`
/// frames under `$/credit` flow control) preserves exact bytes end-to-end.
///
/// Covers: story:5-36, operation:run.upload_file, operation:page.on, event:page.file_chooser, operation:file_chooser.set_files, error:target_unsupported
#[test]
fn file_chooser_and_multi_chunk_streaming_work_through_daemon() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 2).unwrap();
    let cache = browser_cache(&env).unwrap();
    let run_id = "daemon-file-chooser";

    let (_stops, mut session) = start_local_daemon(&env, &cache, "");
    let page_id = start_run_on_upload_page(&mut session, &proving_ground, run_id);

    let listen_id = session.listen_file_chooser(&page_id);

    // 1. Single-file chooser: multiple files fail at once with `target_unsupported`.
    let (clicked, chooser) = session.click_for_file_chooser(&page_id, "#file", listen_id);
    assert_eq!(clicked["result"], json!({}), "{clicked}");
    assert_eq!(chooser["is_multiple"], json!(false), "{chooser}");
    let chooser_id = chooser["file_chooser_id"].as_str().unwrap().to_owned();

    let before = Instant::now();
    let wrong_multiplicity = session.call(
        "file_chooser.set_files",
        &json!({
            "file_chooser_id": chooser_id,
            "files": [
                { "name": "one.txt", "content_base64": BASE64.encode(b"1") },
                { "name": "two.txt", "content_base64": BASE64.encode(b"2") },
            ],
        }),
    );
    assert_eq!(
        wrong_multiplicity["error"]["data"]["code"],
        json!("target_unsupported"),
        "{wrong_multiplicity}"
    );
    assert!(before.elapsed() < Duration::from_secs(3));

    // 2. Single-file chooser succeeds with streamed `upload.txt` -> oracle verifies.
    let small = session.upload_file(run_id, "upload.txt", Some("text/plain"), UPLOAD_BYTES, 8);
    assert!(small.get("result").is_some(), "{small}");
    let set_single = session.call(
        "file_chooser.set_files",
        &json!({
            "file_chooser_id": chooser_id,
            "files": [{ "upload_id": small["result"]["upload_id"] }],
        }),
    );
    assert_eq!(set_single["result"], json!({}), "{set_single}");
    let verdict = wait_oracle(&proving_ground, "navigation/6");
    assert_eq!(verdict["outcome"], json!("verified"), "{verdict}");

    // 3. Multi-chunk binary upload (150 KiB across 3 chunks, exercising `$/credit` refill)
    //    attached alongside an in-memory file through a multi-file chooser.
    let large_bytes: Vec<u8> = (0..150_000usize)
        .map(|i| u8::try_from((i * 31 + 7) % 251).unwrap())
        .collect();
    let expected_large_sha = sha256_hex(&large_bytes);
    let large_uploaded = session.upload_file(
        run_id,
        "payload.bin",
        Some("application/octet-stream"),
        &large_bytes,
        65_536,
    );
    assert!(large_uploaded.get("result").is_some(), "{large_uploaded}");
    assert_eq!(large_uploaded["result"]["size"], json!(large_bytes.len()));
    assert_eq!(
        large_uploaded["result"]["sha256"],
        json!(expected_large_sha)
    );

    let _ = session.eval(
        &page_id,
        "() => { const el = document.createElement('input'); el.id = 'multi'; el.type = 'file'; el.multiple = true; document.body.appendChild(el); return true; }",
    );
    let (multi_clicked, multi_chooser) =
        session.click_for_file_chooser(&page_id, "#multi", listen_id);
    assert_eq!(multi_clicked["result"], json!({}), "{multi_clicked}");
    assert_eq!(multi_chooser["is_multiple"], json!(true), "{multi_chooser}");
    let multi_chooser_id = multi_chooser["file_chooser_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let set_multi = session.call(
        "file_chooser.set_files",
        &json!({
            "file_chooser_id": multi_chooser_id,
            "files": [
                { "upload_id": large_uploaded["result"]["upload_id"] },
                { "name": "note.txt", "content_base64": BASE64.encode(b"hello-multi") },
            ],
        }),
    );
    assert_eq!(set_multi["result"], json!({}), "{set_multi}");

    // Verify exact size and every byte of the streamed 150 KiB payload inside Chromium.
    let expected_fnv = large_bytes.iter().fold(0x811c_9dc5u32, |hash, &byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    let browser_check = session.eval(
        &page_id,
        r#"async () => {
            const files = Array.from(document.querySelector('#multi').files);
            const bytes = new Uint8Array(await files[0].arrayBuffer());
            let hash = 0x811c9dc5 >>> 0;
            for (let i = 0; i < bytes.length; i++) {
                hash = Math.imul(hash ^ bytes[i], 0x01000193) >>> 0;
            }
            return {
                count: files.length,
                first: { name: files[0].name, size: files[0].size, fnv32: hash },
                second: { name: files[1].name, text: await files[1].text() },
            };
        }"#,
    );
    assert_eq!(
        browser_check,
        json!({
            "count": 2,
            "first": { "name": "payload.bin", "size": large_bytes.len(), "fnv32": expected_fnv },
            "second": { "name": "note.txt", "text": "hello-multi" },
        })
    );

    session.notify("$/cancel", &json!({ "id": listen_id }));
    let cancelled = session.answer(listen_id);
    assert_eq!(
        cancelled["error"]["data"]["code"],
        json!("call_cancelled"),
        "{cancelled}"
    );
    let finished = session.call("run.finish", &json!({ "run_id": run_id }));
    assert!(finished.get("result").is_some(), "{finished}");
    session.finish();
}
