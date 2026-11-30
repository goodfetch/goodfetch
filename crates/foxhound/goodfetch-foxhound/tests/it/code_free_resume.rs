//! A code-free crawl started again under its Run ID (spec #582; ADRs
//! 0102 and 0103), on Foxhound's composition with its fetch tiers serving a
//! site from memory, on the paused current-thread runtime with blocking
//! work inline: the start's `extraction` replaces the one the Run began
//! with, as its Datasets do, so the pages the resume fetches are read and
//! checked by the extraction their schema was generated from. Each start
//! under the Run's ID answers as the start table says (ADR 0102), across
//! the engine's restarts in one home.
#![expect(
    clippy::disallowed_methods,
    reason = "the engines run on the test Clock and Entropy (ADR 0059)"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::daemon::{DaemonOptions, Drain, Holds, Succession};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::ops::Ops;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, InMemoryDialer, Network};
use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
use goodfetch_memory_site::{MemorySite, Page, Url};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::connection::{HELLO, Surface};
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::home::{RUN_FILE, RUN_TRACE_SETTINGS, RUNS, per_major};
use goodfetch_test_client::Hello;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

/// The Run ID of the crawl the cases start again.
const RUN_ID: &str = "restarted";

/// The Product version the engine runs as.
const PRODUCT_VERSION: &str = "1.4.0";

/// The site's page at `url`, served from memory: `/a`, `/b` and `/c`, each
/// page naming itself in its `<title>`, its `<h1>` and its `<h2>`.
fn page(url: &Url) -> Page {
    let name = url.path().trim_start_matches('/');
    if ["a", "b", "c"].contains(&name) {
        Page::html(format!(
            "<!doctype html><html><head><title>Title {name}</title></head><body><h1>Heading {name}</h1><h2>Price {name}</h2></body></html>"
        ))
    } else {
        Page::not_found()
    }
}

/// Sends `hello` followed by `calls` on `connection`, waiting for each reply
/// in order, closes the write half, drains remaining messages, and returns
/// the replies to `calls`.
async fn send_calls(
    connection: transport::Connection,
    hello: (&str, Value),
    calls: &[(&str, Value)],
) -> Vec<Value> {
    let (reader, mut writer) = connection.split();
    let mut lines = BufReader::new(reader).lines();
    let mut replies = Vec::new();
    for (index, (method, params)) in std::iter::once(&hello).chain(calls).enumerate() {
        let mut line = serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "id": index, "method": method, "params": params,
        }))
        .unwrap();
        line.push(b'\n');
        writer.write_all(&line).await.unwrap();
        loop {
            let line = lines.next_line().await.unwrap().unwrap();
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == json!(index) {
                replies.push(message);
                break;
            }
        }
    }
    writer.shutdown().await.unwrap();
    while let Ok(Some(_)) = lines.next_line().await {}
    replies.split_off(1)
}

/// Runs a Foxhound engine whose fetch tiers serve [`page`]'s site on the home
/// `home`, its paused clock starting at `start`, sends `hello` and then
/// each of `calls`, each `(method, params)`, once the previous one was
/// answered, and answers each call's reply.
fn session(home: &Path, start: SystemTime, seed: u64, calls: &[(&str, Value)]) -> Vec<Value> {
    let tiers = MemorySite::new(page).tiers();
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse(PRODUCT_VERSION).unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition_with(tiers);
    let engine = Engine::new(identity, &composition).unwrap();
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(start);
        // The dispatch records go into the test's exercise record (ADR
        // 0072), timed by the engine's Clock.
        let wall = clock;
        let _subscriber =
            tracing::subscriber::set_default(goodfetch_test_support::subscriber(move || {
                wall.wall()
            }));
        let (network, dialer) = transport::in_memory();
        let client = async {
            let connection = dialer.connect().await.unwrap();
            let hello = (
                HELLO,
                Hello::needing(Product::Foxhound)
                    .surface(Surface::Rust)
                    .with(|params| {
                        params.product_version = ProductVersion::parse(PRODUCT_VERSION).unwrap();
                        params.settings = connection_settings();
                    })
                    .params(),
            );
            send_calls(connection, hello, calls).await
        };
        let dependencies = Dependencies {
            environment: std::collections::BTreeMap::new(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(home.to_owned()),
            clock,
            entropy: Entropy::seeded(seed),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        };
        let (served, replies) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            client
        );
        served.unwrap();
        replies
    })
}

/// The Connection's own settings, which each start of the Run inherits: a
/// 15 s Run, which only the Connection sets (ADR 0083).
fn connection_settings() -> serde_json::Map<String, Value> {
    json!({ "timeout": { "run": 15_000 } })
        .as_object()
        .cloned()
        .unwrap()
}

/// The Run's settings, at its start and at its resume: its pages fetched on
/// the `http` tier and one request every 10 s, so the Run, under its
/// Connection's 15 s, stops with `/c` pending.
fn settings() -> Value {
    json!({
        "fetch": { "tier": "http" },
        "politeness": { "domain": { "delay": 0 } },
        "admission": { "max_requests_per_minute": 6 },
        "network": { "resolve": { "site.test": ["127.0.0.1"] } },
        "egress": { "private_ranges": ["site.test"] },
    })
}

/// The code-free `crawl.start` of the Run of `/a`, `/b` and `/c`, reading
/// `extraction`.
fn start(extraction: &Value) -> (&'static str, Value) {
    let seeds = ["a", "b", "c"]
        .map(|name| json!({ "url": format!("http://site.test/{name}"), "label": "page" }));
    (
        "crawl.start",
        json!({
            "run_id": RUN_ID,
            "seeds": seeds,
            "datasets": [],
            "extraction": extraction,
            "settings": settings(),
        }),
    )
}

/// `run.finish` of the Run.
fn finish() -> (&'static str, Value) {
    ("run.finish", json!({ "run_id": RUN_ID }))
}

/// The Run's folder under `home`.
fn run_folder(home: &Path, run_id: &str) -> PathBuf {
    let version = ProductVersion::parse(PRODUCT_VERSION).unwrap();
    per_major(home, &version).join(RUNS).join(run_id)
}

/// The run file of the Run.
fn run_file(home: &Path) -> Connection {
    Connection::open(run_folder(home, RUN_ID).join(RUN_FILE)).unwrap()
}

/// The JSON lines recorded in `run_id`'s `trace/settings.jsonl`.
fn settings_trace(home: &Path, run_id: &str) -> Vec<Value> {
    let path = run_folder(home, run_id).join(RUN_TRACE_SETTINGS);
    std::fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("a settings trace line is JSON"))
        .collect()
}

/// The data of each Record of `pages`, in number order.
fn pages(home: &Path) -> Vec<Value> {
    let connection = run_file(home);
    let mut select = connection
        .prepare("SELECT data FROM records WHERE dataset = 'pages' ORDER BY number")
        .unwrap();
    select
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|data| serde_json::from_str(&data.unwrap()).unwrap())
        .collect()
}

/// Each work item of the Run's file: its URL, its status and its Error
/// code, in order.
fn work_items(home: &Path) -> Vec<(String, String, Option<String>)> {
    let connection = run_file(home);
    let mut select = connection
        .prepare("SELECT url, status, error_code FROM work_items ORDER BY position")
        .unwrap();
    select
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// A code-free crawl stopped with `/c` pending and started again under
/// its Run ID with another extraction, a field added, a format added or
/// removed, or a field read anew, resumes under it: `/c` is fetched,
/// read by the new extraction and checked against the schema generated
/// from it, so it succeeds holding what the new extraction reads.
///
/// Covers: story:6-304, story:3-166, operation:crawl.start
#[rstest]
#[case::a_field_added(
    json!({ "formats": {}, "fields": { "title": { "locator": { "kind": "css", "selector": "h1" } } } }),
    json!({ "formats": {}, "fields": {
        "title": { "locator": { "kind": "css", "selector": "h1" } },
        "price": { "locator": { "kind": "css", "selector": "h2" } },
    } }),
    json!({ "title": "Heading c", "price": "Price c" }),
)]
#[case::a_format_added(
    json!({ "formats": { "links": true } }),
    json!({ "formats": { "links": true, "html": true } }),
    json!({ "links": [], "html": true }),
)]
#[case::a_format_removed(
    json!({ "formats": { "links": true, "html": true } }),
    json!({ "formats": { "links": true } }),
    json!({ "links": [], "html": false }),
)]
#[case::a_field_read_anew(
    json!({ "formats": {}, "fields": { "title": { "locator": { "kind": "css", "selector": "h1" } } } }),
    json!({ "formats": {}, "fields": { "title": { "locator": { "kind": "css", "selector": "title" } } } }),
    json!({ "title": "Title c" }),
)]
fn a_code_free_crawl_started_again_with_another_extraction_resumes_under_it(
    #[case] began_with: Value,
    #[case] again: Value,
    #[case] expected: Value,
) {
    let env = TestEnv::new();
    let stopped = session(
        env.home(),
        env.start_time(),
        env.seed(),
        &[start(&began_with), finish()],
    );
    let resumed = session(
        env.home(),
        env.start_time() + Duration::from_secs(3_600),
        env.seed(),
        &[start(&again), finish()],
    );

    let last = pages(env.home()).pop().unwrap_or_default();
    // What `/c`'s Record holds of `expected`'s fields: `html` as whether
    // it holds the format at all.
    let read: serde_json::Map<String, Value> = expected
        .as_object()
        .unwrap()
        .keys()
        .map(|key| match key.as_str() {
            "html" => (key.clone(), Value::Bool(last.get("html").is_some())),
            _ => (key.clone(), last[key].clone()),
        })
        .collect();
    assert_eq!(
        (
            &stopped[1]["result"]["lifecycle"],
            &resumed[0]["result"]["started_as"],
            &resumed[1]["result"]["lifecycle"],
            work_items(env.home()),
            Value::Object(read),
        ),
        (
            &json!("stopped"),
            &json!("resumed"),
            &json!("finished"),
            vec![
                (
                    "http://site.test/a".to_owned(),
                    "succeeded".to_owned(),
                    None
                ),
                (
                    "http://site.test/b".to_owned(),
                    "succeeded".to_owned(),
                    None
                ),
                (
                    "http://site.test/c".to_owned(),
                    "succeeded".to_owned(),
                    None
                ),
            ],
            expected,
        )
    );
}

/// What a start answered: its `started_as`, or its error's code.
fn answered(reply: &Value) -> &str {
    reply["result"]["started_as"]
        .as_str()
        .or_else(|| reply["error"]["data"]["code"].as_str())
        .unwrap_or_else(|| panic!("a start answered neither: {reply}"))
}

/// Each start under the Run's ID answers as the start table says, in the
/// table's order, across the engine's restarts in one home: `new` for a
/// Run with no state; while it runs, `run_conflict` for other seeds, then
/// `setting_not_applicable` for another value of a key fixed for the Run's
/// life (`crawl.scope.strategy`), then `run_in_use`; once a stop left it
/// interrupted, `resumed`; once it finished, `ended`; and once its run file
/// cannot be read, `run_state_unavailable`.
///
/// Covers: story:3-177, error:run_conflict, error:run_in_use,
/// error:setting_not_applicable, error:run_state_unavailable,
/// operation:crawl.start
#[test]
fn each_start_under_a_run_id_answers_as_the_start_table_says_across_restarts() {
    let env = TestEnv::new();
    let extraction = json!({ "formats": { "links": true } });
    let (method, began) = start(&extraction);
    let mut other_seeds = began.clone();
    other_seeds["seeds"] = json!([{ "url": "http://site.test/a", "label": "page" }]);
    let mut other_scope = began.clone();
    other_scope["settings"]["crawl"] = json!({ "scope": { "strategy": "same_domain" } });
    let hour = Duration::from_secs(3_600);

    let running = session(
        env.home(),
        env.start_time(),
        env.seed(),
        &[
            (method, began.clone()),
            (method, other_seeds),
            (method, other_scope),
            (method, began.clone()),
            finish(),
        ],
    );
    let resumed = session(
        env.home(),
        env.start_time() + hour,
        env.seed(),
        &[(method, began.clone()), finish()],
    );
    let ended = session(
        env.home(),
        env.start_time() + hour * 2,
        env.seed(),
        &[(method, began.clone())],
    );
    run_file(env.home())
        .execute_batch("DROP TABLE run")
        .unwrap();
    let unreadable = session(
        env.home(),
        env.start_time() + hour * 3,
        env.seed(),
        &[(method, began)],
    );

    assert_eq!(
        (
            running[..4].iter().map(answered).collect::<Vec<_>>(),
            &running[4]["result"]["lifecycle"],
            answered(&resumed[0]),
            &resumed[1]["result"]["lifecycle"],
            answered(&ended[0]),
            answered(&unreadable[0]),
        ),
        (
            vec![
                "new",
                "run_conflict",
                "setting_not_applicable",
                "run_in_use"
            ],
            &json!("stopped"),
            "resumed",
            &json!("finished"),
            "ended",
            "run_state_unavailable",
        )
    );
}

/// A setting changed on a resume (`crawl.start` resuming an interrupted Run
/// or `run.resume`), whether set to a new value or omitted so it falls back
/// to a lower layer, applies from the resume on and is recorded in the Run
/// trace (`trace/settings.jsonl`) with its key, layer and run epoch and
/// never its value; an unchanged resume adds no line (ADR 0102).
///
/// Covers: story:3-175, operation:crawl.start, operation:run.resume
#[test]
fn a_changed_setting_on_resume_applies_and_is_recorded_in_the_run_trace_with_its_layer() {
    let env = TestEnv::new();
    let extraction = json!({ "formats": { "links": true } });
    let (method, mut began) = start(&extraction);
    began["settings"]["timeout"] = json!({ "wait": 4_000 });

    // Session 1: starts with `timeout.wait: 4000` and `max_requests_per_minute: 6`,
    // stopping on `timeout.run` with `/c` still pending.
    let stopped = session(
        env.home(),
        env.start_time(),
        env.seed(),
        &[(method, began), finish()],
    );

    // Session 2: resumes via `crawl.start`, raising `max_requests_per_minute` to 60,
    // turning on `crawl.keep_alive`, and omitting `timeout.wait` (fallback to default).
    // Then pauses, resumes unchanged via `run.resume` (no new trace line), pauses again,
    // and resumes via `run.resume` setting `timeout.wait: 6000` (epoch 4).
    let mut resumed_settings = settings();
    resumed_settings["admission"] = json!({ "max_requests_per_minute": 60 });
    resumed_settings["crawl"] = json!({ "keep_alive": true });
    let (_, mut resumed_start) = start(&extraction);
    resumed_start["settings"] = resumed_settings.clone();

    let mut epoch4_settings = resumed_settings.clone();
    epoch4_settings["timeout"] = json!({ "wait": 6_000 });

    let resumed = session(
        env.home(),
        env.start_time() + Duration::from_secs(3_600),
        env.seed(),
        &[
            (method, resumed_start),
            ("run.pause", json!({ "run_id": RUN_ID })),
            (
                "run.resume",
                json!({ "run_id": RUN_ID, "settings": resumed_settings }),
            ),
            ("run.pause", json!({ "run_id": RUN_ID })),
            (
                "run.resume",
                json!({ "run_id": RUN_ID, "settings": epoch4_settings }),
            ),
            finish(),
        ],
    );

    let mut trace = settings_trace(env.home(), RUN_ID);
    assert!(
        trace.iter().all(|line| line
            .as_object()
            .is_some_and(|obj| !obj.contains_key("value"))),
        "settings trace must never record raw values: {trace:?}"
    );
    trace.sort_by(|left, right| {
        (left["epoch"].as_u64(), left["key"].as_str())
            .cmp(&(right["epoch"].as_u64(), right["key"].as_str()))
    });
    assert_eq!(
        (
            &stopped[1]["result"]["lifecycle"],
            answered(&resumed[0]),
            answered(&resumed[2]),
            answered(&resumed[4]),
            &resumed[5]["result"]["lifecycle"],
            work_items(env.home()),
            trace,
        ),
        (
            &json!("stopped"),
            "resumed",
            "resumed",
            "resumed",
            &json!("finished"),
            vec![
                (
                    "http://site.test/a".to_owned(),
                    "succeeded".to_owned(),
                    None,
                ),
                (
                    "http://site.test/b".to_owned(),
                    "succeeded".to_owned(),
                    None,
                ),
                (
                    "http://site.test/c".to_owned(),
                    "succeeded".to_owned(),
                    None,
                ),
            ],
            vec![
                json!({ "key": "admission.max_requests_per_minute", "layer": "run", "epoch": 2 }),
                json!({ "key": "crawl.keep_alive", "layer": "run", "epoch": 2 }),
                json!({ "key": "timeout.wait", "layer": "default", "epoch": 2 }),
                json!({ "key": "timeout.wait", "layer": "run", "epoch": 4 }),
            ],
        )
    );
}

/// Every Schedule reserved tag (`goodfetch.schedule:*`, `occurrence`,
/// `trigger`, `creator`, `role`) is refused from a Client on both
/// `run.start` and `crawl.start` with `invalid_params` naming the tag
/// before any Run begins, while non-reserved tags start cleanly (ADR 0036).
///
/// Covers: story:3-173, operation:run.start, operation:crawl.start
#[test]
fn a_clients_start_refuses_every_schedules_reserved_tag_and_accepts_other_tags() {
    let env = TestEnv::new();
    let reserved = [
        "goodfetch.schedule:nightly",
        "goodfetch.occurrence:2026-11-30T00:00:00Z",
        "goodfetch.trigger:time",
        "goodfetch.creator:ada",
        "goodfetch.role:watch",
    ];
    let mut calls = Vec::new();
    for (index, tag) in reserved.iter().enumerate() {
        calls.push((
            "run.start",
            json!({ "run_id": format!("refused-run-{index}"), "tags": ["nightly", tag] }),
        ));
        calls.push((
            "crawl.start",
            json!({
                "run_id": format!("refused-crawl-{index}"),
                "seeds": [{ "url": "http://site.test/a", "label": "page" }],
                "datasets": [],
                "extraction": { "formats": { "links": true } },
                "tags": [tag],
            }),
        ));
    }
    calls.push((
        "run.start",
        json!({ "run_id": "allowed-tags", "tags": ["nightly", "goodfetch.recipe:prices"] }),
    ));
    calls.push(("run.finish", json!({ "run_id": "allowed-tags" })));

    let replies = session(env.home(), env.start_time(), env.seed(), &calls);

    for (index, tag) in reserved.iter().enumerate() {
        for (offset, prefix) in [(0, "refused-run"), (1, "refused-crawl")] {
            let reply = &replies[index * 2 + offset];
            let message = reply["error"]["message"].as_str().unwrap_or_default();
            assert_eq!(
                (
                    answered(reply),
                    message.contains(tag),
                    run_folder(env.home(), &format!("{prefix}-{index}")).exists(),
                ),
                ("invalid_params", true, false),
                "reserved tag `{tag}` must fail before creating a Run: {reply}"
            );
        }
    }
    assert_eq!(answered(&replies[reserved.len() * 2]), "new");
    assert_eq!(
        replies[reserved.len() * 2 + 1]["result"]["lifecycle"],
        json!("finished")
    );
}

/// Succession standing in for the Daemon's pick in in-memory Daemon tests.
struct AlwaysPick;

impl Succession for AlwaysPick {
    fn is_pick(&self) -> bool {
        true
    }

    fn begin_handover(&self) -> Box<dyn Send> {
        Box::new(())
    }
}

/// Sends `hello` (with `surface` and `token`) then each `(method, params)`
/// on one Connection to `dialer`, closes the Connection, and answers the
/// replies to `calls`.
async fn daemon_session(
    dialer: &InMemoryDialer,
    surface: Surface,
    token: &str,
    calls: &[(&str, Value)],
) -> Vec<Value> {
    let connection = dialer.connect().await.unwrap();
    let hello = (
        HELLO,
        Hello::needing(Product::Foxhound)
            .surface(surface)
            .with(|params| {
                params.product_version = ProductVersion::parse(PRODUCT_VERSION).unwrap();
                params.token = Some(token.to_owned());
            })
            .params(),
    );
    send_calls(connection, hello, calls).await
}

fn test_daemon_options(token: &str) -> DaemonOptions {
    DaemonOptions {
        token: token.to_owned(),
        endpoint: DaemonEndpoint::Unix("daemon.sock".into()),
        pid: 4242,
        idle_timeout: Duration::from_secs(600),
        keep_alive: false,
        holds: Holds::new(),
        succession: Arc::new(AlwaysPick),
        drain: Drain {
            asked: None,
            grace: Duration::from_secs(110),
        },
        install: None,
        ops: Ops::default(),
        websocket: None,
        live_view: None,
        accounts: None,
        http_listener: None,
    }
}

/// A code-free `crawl.start` with `detached: true` that resumes an
/// interrupted Run on a Foxhound Daemon outlives the SDK Connection that
/// resumed it, until another Client finishes it (ADRs 0078 and 0102).
///
/// Covers: story:3-174, operation:crawl.start, operation:run.pause, operation:run.finish
#[test]
fn a_detached_code_free_crawl_resumed_on_the_daemon_outlives_its_connection() {
    const TOKEN: &str = "detached-resume-token";
    let env = TestEnv::new();
    let tiers = MemorySite::new(page).tiers();
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse(PRODUCT_VERSION).unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition_with(tiers);
    let engine = Engine::new(identity, &composition).unwrap();

    let mut detached_settings = settings();
    detached_settings["crawl"] = json!({ "keep_alive": true });
    let start_params = json!({
        "run_id": "detached-resumed",
        "seeds": [{ "url": "http://site.test/a", "label": "page" }],
        "datasets": [],
        "extraction": { "formats": { "links": true } },
        "settings": detached_settings,
        "detached": true,
    });

    let (resumed_as, live_after_close, finished_lifecycle) = goodfetch_test_support::runtime()
        .block_on(async {
            let clock = Clock::paused(env.start_time());
            let wall = clock;
            let _subscriber =
                tracing::subscriber::set_default(goodfetch_test_support::subscriber(move || {
                    wall.wall()
                }));
            let (network, dialer) = transport::in_memory();
            let (listener, _) = Network::InMemory(network)
                .listen(Path::new("daemon.sock"))
                .unwrap();
            let dependencies = Dependencies {
                environment: std::collections::BTreeMap::new(),
                keychain: goodfetch_engine::secrets::Keychain::absent(),
                home: Home::new(env.home().to_owned()),
                clock,
                entropy: Entropy::seeded(env.seed()),
                blocking: BlockingPolicy::Inline,
                run_state_location: RunStateLocation::PerMajor,
                run_state: RunStateOptions::default(),
                politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
            };

            let client = async {
                let first = daemon_session(
                    &dialer,
                    Surface::Rust,
                    TOKEN,
                    &[
                        ("crawl.start", start_params.clone()),
                        ("run.pause", json!({ "run_id": "detached-resumed" })),
                    ],
                )
                .await;
                assert_eq!(answered(&first[0]), "new");
                assert_eq!(first[1]["result"]["lifecycle"], json!("stopped"));

                let second = daemon_session(
                    &dialer,
                    Surface::Rust,
                    TOKEN,
                    &[("crawl.start", start_params)],
                )
                .await;
                tokio::time::sleep(Duration::from_secs(60)).await;

                let third = daemon_session(
                    &dialer,
                    Surface::Cli,
                    TOKEN,
                    &[
                        ("daemon.status", json!({})),
                        ("run.finish", json!({ "run_id": "detached-resumed" })),
                        ("daemon.stop", json!({})),
                    ],
                )
                .await;
                (
                    answered(&second[0]).to_owned(),
                    third[0]["result"]["live_runs"].clone(),
                    third[1]["result"]["lifecycle"].clone(),
                )
            };

            let (_, result) = tokio::join!(
                engine.run_daemon(listener, dependencies, test_daemon_options(TOKEN)),
                client
            );
            result
        });

    assert_eq!(
        (resumed_as.as_str(), live_after_close, finished_lifecycle),
        ("resumed", json!(1), json!("finished"))
    );
}
