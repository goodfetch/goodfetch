//! Foxhound's executable, driven as its Clients drive it, for what only
//! Foxhound carries (ADR 0094); everything Collie carries is tested on
//! Collie's executable. The executable is found through
//! `CARGO_BIN_EXE_goodfetch-foxhound`.

use std::process::Command;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_test_client::{Attached, DaemonClient, Hello};
use goodfetch_test_support::{Daemon, MESSAGE_DEADLINE, TestEnv};

/// Foxhound's executable, which every test drives.
const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// The Datasets a crawl these tests start declares when its `crawl.start`
/// names none (ADR 0103): those their handlers push Records into, with no
/// schema or key.
const PUSHED_INTO: [&str; 4] = ["pages", "books", "items", "links"];

/// The Run file of `run_id` in `env`'s home, opened.
#[expect(
    clippy::disallowed_methods,
    reason = "test opens SQLite directly to seed or inspect fixture database"
)]
pub(crate) fn run_file(env: &TestEnv, run_id: &str) -> rusqlite::Connection {
    rusqlite::Connection::open(goodfetch_test_client::HomeLayout::of(env.home()).run_file(run_id))
        .unwrap()
}

/// Recursively collects every regular file under `root` for canary leak scans.
pub(crate) fn collect_files(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    collect_files_excluding(root, None)
}

/// Recursively collects every regular file under `root` for canary leak scans,
/// skipping `excluded` and its subtree when present (for example, Playwright's
/// read-only Chrome for Testing bundle under `browser_cache`).
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test walking its own temporary folder after the engine exits"
)]
pub(crate) fn collect_files_excluding(
    root: &std::path::Path,
    excluded: Option<&std::path::Path>,
) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if excluded.is_some_and(|skip| dir == skip) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if excluded.is_some_and(|skip| path == skip) {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                files.push(path);
            }
        }
    }
    files
}

/// Builds a `secret_headers` map carrying `Authorization: Bearer <placeholder>`.
pub(crate) fn bearer_header(placeholder: &str) -> serde_json::Value {
    serde_json::json!({
        "Authorization": {
            "form": "value",
            "placeholder": placeholder,
            "prefix": "Bearer ",
        }
    })
}

/// Asserts that none of `canaries` leaked into `replies`, `stderr`, or any file
/// under `env.folder()` (excluding `excluded_dir`, e.g., Chrome for Testing).
pub(crate) fn assert_no_canary_leaks(
    canaries: &goodfetch_test_support::Canaries,
    env: &TestEnv,
    excluded_dir: Option<&std::path::Path>,
    replies: &[serde_json::Value],
    stderr: &str,
) {
    let replies_bytes = serde_json::to_vec(replies).unwrap();
    let files = collect_files_excluding(env.folder(), excluded_dir);
    let mut outputs = vec![
        goodfetch_test_support::Output::Bytes {
            name: "replies",
            bytes: &replies_bytes,
        },
        goodfetch_test_support::Output::Bytes {
            name: "stderr",
            bytes: stderr.as_bytes(),
        },
    ];
    outputs.extend(
        files
            .iter()
            .map(|path| goodfetch_test_support::Output::Path(path)),
    );
    let leaks = canaries.leaks(&outputs).unwrap();
    assert!(leaks.is_empty(), "secret canary leaked: {leaks:?}");
}

/// Reads `trace/plugin-calls.jsonl` for `run_id` in `env`'s home, returning an
/// empty list if no Plugin call was recorded.
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test reading a finished Run's plugin-calls trace file"
)]
pub(crate) fn plugin_calls(env: &TestEnv, run_id: &str) -> Vec<serde_json::Value> {
    let trace = goodfetch_test_client::HomeLayout::of(env.home())
        .run_trace(run_id, goodfetch_protocol::home::RUN_TRACE_PLUGIN_CALLS);
    let Ok(text) = std::fs::read_to_string(&trace) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Which of `arrived`, a host's requests in order of arrival, its robots.txt
/// first, reached it before their turn under `delay` microseconds between
/// starts. The first after robots.txt counts its delay from that file's
/// response and each later one from the start before it, so the request `n`
/// places after robots.txt leaves at least `n` delays after the file's request
/// arrived, and arrives later still: no way to the site can bring it closer, so
/// this holds with no allowance. A gap between two requests alone is not
/// judged: it also holds the difference of their ways to the site, which no
/// figure bounds on a loaded host.
pub(crate) fn before_their_turn(arrived: &[(String, u64)], delay: u64) -> Vec<String> {
    let Some((_, read)) = arrived.first() else {
        return Vec::new();
    };
    arrived
        .iter()
        .zip(0..)
        .filter(|((_, at), places)| *at < read + places * delay)
        .map(|((target, _), _)| target.clone())
        .collect()
}

/// Foxhound's Attached engine, its logs at `trace`, once it answered the
/// Python SDK's `hello`; a `crawl.start` sent through it that declares no
/// Dataset declares [`PUSHED_INTO`].
fn attached(env: &TestEnv) -> Attached {
    attached_with(env, None, |_| {})
}

/// [`attached`], `prepare` setting the engine's command first, such as the
/// browsers' folder its pages launch from, and each wait for its output
/// bounded by `deadline` when given.
fn attached_with(
    env: &TestEnv,
    deadline: Option<Duration>,
    prepare: impl FnOnce(&mut Command),
) -> Attached {
    opened(Attached::start_with(
        env,
        FOXHOUND,
        deadline.unwrap_or(MESSAGE_DEADLINE),
        prepare,
    ))
}

/// [`attached`] as `command` starts it, such as Foxhound's executable run
/// in a mount namespace of its own.
fn attached_spawned(env: &TestEnv, deadline: Option<Duration>, command: &mut Command) -> Attached {
    opened(Attached::spawned(
        env,
        deadline.unwrap_or(MESSAGE_DEADLINE),
        command,
    ))
}

/// A Client Connection to `daemon`, once it answered the Python SDK's
/// `hello` with its token.
fn on_the_daemon(daemon: &Daemon) -> DaemonClient {
    let mut client = DaemonClient::connect(daemon.endpoint());
    let hello = client.open(
        &Hello::needing(Product::Foxhound)
            .id("hello")
            .token(&daemon.description().token),
    );
    assert_eq!(hello["result"]["product"], "foxhound", "{hello}");
    client
}

fn opened(engine: Attached) -> Attached {
    opened_by(engine, Hello::needing(Product::Foxhound))
}

/// [`attached`], on a Connection whose `hello` sets `settings`, its own,
/// which each crawl it starts takes beneath its own (ADR 0083).
fn attached_setting(env: &TestEnv, settings: &serde_json::Value) -> Attached {
    let settings = settings
        .as_object()
        .cloned()
        .expect("a Connection's settings are a map");
    opened_by(
        Attached::start_with(env, FOXHOUND, MESSAGE_DEADLINE, |_| {}),
        Hello::needing(Product::Foxhound).with(|params| params.settings = settings),
    )
}

/// [`opened`] by `hello`.
fn opened_by(mut engine: Attached, hello: Hello) -> Attached {
    let opened = engine.open(&hello.id("hello"));
    assert_eq!(opened["result"]["product"], "foxhound");
    engine.declaring_by_default(&PUSHED_INTO)
}

/// An Attached Foxhound engine connected as the CLI surface so tests may
/// answer engine-raised Human pauses with `page.pause_answer` (ADR 0092).
pub(crate) fn cli_engine(env: &TestEnv) -> Attached {
    let cache = goodfetch_test_support::browser_cache(env)
        .expect("Playwright's Chrome for Testing is installed");
    opened_by(
        Attached::start_with(env, FOXHOUND, Duration::from_secs(60), |command| {
            command.env(goodfetch_test_support::BROWSERS_PATH_VARIABLE, &cache);
        }),
        Hello::needing(Product::Foxhound).surface(goodfetch_protocol::connection::Surface::Cli),
    )
}

/// Sends one `run.progress` poll on `engine` for `run_id`.
pub(crate) fn send_progress_poll(
    engine: &mut Attached,
    run_id: &str,
    seq: &mut u64,
    after: Option<u64>,
) {
    *seq += 1;
    let mut params = serde_json::json!({ "run_id": run_id });
    if let Some(after) = after {
        params["after"] = serde_json::json!(after);
    }
    engine.send(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": format!("progress-{seq}"),
        "method": "run.progress",
        "params": params,
    }));
}

mod addresses;
mod admission;
mod analysis_budget;
mod answered_calls;
mod attached;
mod backoff_classes;
mod body_limits;
mod bounds;
mod browser_fetch;
mod browser_redirects;
mod certificates;
mod checkpoint_resume;
mod client_conformance;
mod code_free;
mod code_free_resume;
mod command_line;
mod completeness;
mod content_types;
mod crawl;
mod crawl_command_line;
mod crawl_commands;
// The crawl benchmark's scenario, which `in_memory_crawl` checks.
#[path = "../../benches/scenarios.rs"]
#[expect(
    clippy::disallowed_methods,
    reason = "the scenario runs on the test Clock and Entropy (ADR 0059)"
)]
#[expect(
    dead_code,
    reason = "the seed admission's scenario, which the `admit_seeds` benchmarks run and no test does"
)]
mod crawl_scenario;
// The run-state rows' plants, which `in_memory_crawl` proves.
#[path = "../../benches/plants.rs"]
mod crawl_plants;
mod daemon;
mod dataset_pages;
mod datasets;
mod declaration;
mod decoding;
mod discovered_api;
mod discovery_clicks;
mod docs_samples;
mod effect_window;
mod enqueue_links;
mod erase;
mod escalation;
mod export_formats;
mod exports;
mod extra_loopback;
mod fetch_backend;
mod fetch_backend_retry;
mod fetch_tiers;
mod field_evidence;
mod foxhound_heavy;
mod frontier;
mod governor;
mod hooks;
mod http_cookies;
mod http_identity;
mod in_memory_crawl;
mod journeys;
mod kept_responses;
mod kept_tree;
mod key_value_batches;
mod label_pools;
mod label_secrets;
mod learned_rules;
// Lightpanda pins no Windows build, so Windows cannot take the tier.
#[cfg(not(windows))]
mod light_browser;
mod limits;
mod mcp;
mod metamorphic;
mod metamorphic_browser;
mod navigation_gate;
mod needs_you;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod no_console;
mod older_engine;
mod operator_policy;
mod outcomes;
mod pacing;
mod pacing_browser;
mod partition_handoff;
mod partitioned_crawl;
mod path_budgets;
mod payload;
mod personal_data;
mod plugin;
mod politeness;
mod politeness_records;
mod pool_proxies;
mod provenance;
mod proxy_limits;
mod rate_limit_retry;
mod records;
mod redundant_requests;
mod rejections;
mod retry_failed;
mod robots_txt;
mod run_timeline;
mod sample_comparison;
mod saved_identities;
mod scope;
mod sdk;
mod search;
mod secret_isolation;
mod seeds;
mod served_calls;
mod service_manager;
mod session_pool;
mod sink_cli;
mod sink_plugin;
mod sinks;
mod sinks_security;
mod site;
mod sitemap;
mod skill_install;
mod soak;
mod sql_tab;
mod staging;
mod starts;
mod static_export;
mod strict_http;
mod strict_replay;
mod tier_race;
mod trap_links;
mod unbuilt_settings;
mod url_fragments;
mod url_identity;
mod use_signals;
mod waiting;
mod warc;
mod workers;
mod writer_lock;

/// Whether the Run warning `code` is the one a Run carries while it holds
/// to Clean-up rules older than 14 days: every Run that holds to the
/// embedded part carries it from 14 days after the part's date on, and a
/// test of the executable runs on the real calendar, which no build lets
/// it set (TESTING.md › Time). A test that is not about the Clean-up rules
/// compares the other warnings, so its outcome never depends on the date
/// it runs on; Collie's `clean_up_rules` tests prove the rule itself.
fn on_the_calendar(code: &str) -> bool {
    code == goodfetch_protocol::run::warning::CLEAN_UP_RULES_STALE
}

/// Minimal RFC 6455 client over loopback TCP shared across Foxhound
/// integration tests driving Lent page CDP endpoints and inspecting raw CDP
/// replies, events, and WebSocket Close frames.
#[expect(
    clippy::disallowed_types,
    reason = "integration test loopback WebSocket client outside the engine (ADR 0060)"
)]
pub(crate) struct CdpWs {
    stream: std::net::TcpStream,
}

impl CdpWs {
    #[expect(
        clippy::disallowed_types,
        reason = "integration test loopback WebSocket client outside the engine (ADR 0060)"
    )]
    pub(crate) fn connect(ws_url: &str, auth_header: &str) -> Result<Self, String> {
        use std::io::{Read as _, Write as _};

        let stripped = ws_url
            .strip_prefix("ws://")
            .ok_or_else(|| format!("expected ws:// url, got {ws_url}"))?;
        let (host_port, path) = stripped
            .split_once('/')
            .map_or((stripped, "/"), |(hp, rest)| (hp, rest));
        let path = if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("/{path}")
        };
        let mut stream = std::net::TcpStream::connect(host_port).map_err(|e| e.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .map_err(|e| e.to_string())?;
        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host_port}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Authorization: {auth_header}\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| e.to_string())?;
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            let n = stream.read(&mut byte).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("EOF during WebSocket handshake".to_owned());
            }
            head.push(byte[0]);
        }
        let head_str = String::from_utf8_lossy(&head);
        if !head_str.starts_with("HTTP/1.1 101") {
            return Err(format!("handshake refused: {head_str}"));
        }
        Ok(Self { stream })
    }

    pub(crate) fn send_cmd(
        &mut self,
        id: u64,
        session_id: Option<&str>,
        method: &str,
        params: &serde_json::Value,
    ) {
        let mut msg = serde_json::json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            msg["sessionId"] = serde_json::json!(sid);
        }
        self.send_text(&msg.to_string());
    }

    pub(crate) fn send_text(&mut self, text: &str) {
        use std::io::Write as _;

        let payload = text.as_bytes();
        let mask = [0x12_u8, 0x34, 0x56, 0x78];
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.push(0x81);
        if payload.len() < 126 {
            frame.push(0x80 | u8::try_from(payload.len()).unwrap());
        } else if let Ok(len16) = u16::try_from(payload.len()) {
            frame.push(0x80 | 0x7e);
            frame.extend_from_slice(&len16.to_be_bytes());
        } else {
            frame.push(0x80 | 0x7f);
            frame.extend_from_slice(&u64::try_from(payload.len()).unwrap().to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        self.stream.write_all(&frame).unwrap();
    }

    pub(crate) fn read_frame(&mut self) -> Option<(u8, Vec<u8>)> {
        use std::io::Read as _;

        let mut hdr = [0_u8; 2];
        self.stream.read_exact(&mut hdr).ok()?;
        let opcode = hdr[0] & 0x0f;
        let masked = (hdr[1] & 0x80) != 0;
        let len_code = hdr[1] & 0x7f;
        let len = match len_code.cmp(&126) {
            std::cmp::Ordering::Less => usize::from(len_code),
            std::cmp::Ordering::Equal => {
                let mut ext = [0_u8; 2];
                self.stream.read_exact(&mut ext).ok()?;
                usize::from(u16::from_be_bytes(ext))
            }
            std::cmp::Ordering::Greater => {
                let mut ext = [0_u8; 8];
                self.stream.read_exact(&mut ext).ok()?;
                usize::try_from(u64::from_be_bytes(ext)).ok()?
            }
        };
        let mask = if masked {
            let mut m = [0_u8; 4];
            self.stream.read_exact(&mut m).ok()?;
            Some(m)
        } else {
            None
        };
        let mut payload = vec![0_u8; len];
        self.stream.read_exact(&mut payload).ok()?;
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i % 4];
            }
        }
        Some((opcode, payload))
    }

    pub(crate) fn call(
        &mut self,
        id: u64,
        session_id: Option<&str>,
        method: &str,
        params: &serde_json::Value,
    ) -> (serde_json::Value, Vec<serde_json::Value>) {
        self.send_cmd(id, session_id, method, params);
        let mut events = Vec::new();
        loop {
            let (opcode, payload) = self
                .read_frame()
                .unwrap_or_else(|| panic!("WebSocket closed waiting for {method} (id={id})"));
            if opcode == 0x1 {
                let parsed: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                if parsed.get("id") == Some(&serde_json::json!(id)) {
                    return (parsed, events);
                }
                events.push(parsed);
            } else if opcode == 0x8 {
                let reason = if payload.len() >= 2 {
                    String::from_utf8_lossy(&payload[2..]).into_owned()
                } else {
                    String::new()
                };
                panic!("WebSocket closed ({reason}) waiting for {method} (id={id})");
            }
        }
    }

    pub(crate) fn wait_for_close_reason(&mut self) -> Option<String> {
        loop {
            let (opcode, payload) = self.read_frame()?;
            if opcode == 0x8 {
                if payload.len() >= 2 {
                    return Some(String::from_utf8_lossy(&payload[2..]).into_owned());
                }
                return Some(String::new());
            }
        }
    }

    pub(crate) fn wait_for_close_and_frames(&mut self) -> (Vec<serde_json::Value>, Option<String>) {
        let mut frames = Vec::new();
        loop {
            let Some((opcode, payload)) = self.read_frame() else {
                return (frames, None);
            };
            if opcode == 0x1 {
                if let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&payload) {
                    frames.push(parsed);
                }
            } else if opcode == 0x8 {
                let reason = if payload.len() >= 2 {
                    String::from_utf8_lossy(&payload[2..]).into_owned()
                } else {
                    String::new()
                };
                return (frames, Some(reason));
            }
        }
    }
}
