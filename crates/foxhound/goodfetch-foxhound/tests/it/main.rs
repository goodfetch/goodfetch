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
