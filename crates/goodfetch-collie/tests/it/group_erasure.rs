//! Multi-process Daemon group erasure broadcast and rejoin-sync tests on
//! Collie's executable (ADRs 0046 and 0055, issue 821).
#![expect(
    clippy::disallowed_methods,
    reason = "multi-process tests write settings files, inspect cache directories, and kill/restart test Daemons"
)]
#![expect(
    clippy::disallowed_types,
    reason = "loopback test HTTP server binds a local TcpListener with an AtomicBool stop flag"
)]
#![expect(
    clippy::too_many_lines,
    reason = "end-to-end three-member Daemon group scenarios verify form, cache, erasure, rejoin, and canary checks in sequence"
)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::GROUP_STORE;
use goodfetch_test_client::{Attached, DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, Canaries, Output, RuntimeFile, SecretKind, TestEnv, browser_cache, cli,
};
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::daemon::{StopsTheDaemon, runtime_file, short_idle};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// A minimal loopback HTTP server serving one cacheable HTML page carrying
/// `body` with `Cache-Control: public, max-age=3600`.
struct CacheableSite {
    url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl CacheableSite {
    fn start(path: &str, body: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: public, max-age=3600\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0_u8; 2048];
                        let _ = stream.read(&mut buf);
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("http://127.0.0.1:{}{path}", addr.port()),
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for CacheableSite {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn answered(env: &TestEnv, browsers: &str, args: &[&str], definition: &str) -> Value {
    let checked = cli(env, COLLIE)
        .env(BROWSERS_PATH_VARIABLE, browsers)
        .args(args)
        .arg("--json")
        .json(definition)
        .unwrap();
    assert_eq!(checked.output.exit, Some(0), "{}", checked.output);
    checked.documents[0].clone()
}

fn allow_per_daemon_politeness(env: &TestEnv) {
    let layout = HomeLayout::of(env.home());
    std::fs::create_dir_all(layout.per_major()).unwrap();
    std::fs::write(
        layout.operator_policy(),
        "version = \"0.1\"\n\n[settings.politeness]\nsharing = \"per_daemon\"\n",
    )
    .unwrap();
}

fn cache_dir(env: &TestEnv) -> PathBuf {
    HomeLayout::of(env.home())
        .per_major()
        .join("response-cache")
}

fn cache_stats(env: &TestEnv, browsers: &str) -> Value {
    answered(env, browsers, &["cache", "stats"], "CacheStats")
}

/// Checkpoints `source`'s Response cache WAL and copies its `index.sqlite` and
/// `bodies/` directory into `dest` so every member holds cached entries for the
/// same Run ID with the exact engine schema.
fn replicate_cache_dir(source: &TestEnv, target: &TestEnv) {
    let source_dir = cache_dir(source);
    let target_dir = cache_dir(target);
    let source_index = source_dir.join("index.sqlite");
    let conn = Connection::open(&source_index).unwrap();
    let _: i64 = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .unwrap();
    drop(conn);

    std::fs::create_dir_all(target_dir.join("bodies")).unwrap();
    std::fs::copy(&source_index, target_dir.join("index.sqlite")).unwrap();
    let source_bodies = source_dir.join("bodies");
    if source_bodies.exists() {
        for entry in std::fs::read_dir(&source_bodies).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                std::fs::copy(
                    entry.path(),
                    target_dir.join("bodies").join(entry.file_name()),
                )
                .unwrap();
            }
        }
    }
}

/// Collects every file under `env`'s Response cache (`index.sqlite` and all
/// files under `bodies/`) for Secret canary scanning.
fn cache_files(env: &TestEnv) -> Vec<PathBuf> {
    let dir = cache_dir(env);
    let mut files = Vec::new();
    let index = dir.join("index.sqlite");
    if index.exists() {
        files.push(index);
    }
    let bodies = dir.join("bodies");
    if bodies.exists() {
        for entry in std::fs::read_dir(&bodies).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                files.push(entry.path());
            }
        }
    }
    files
}

fn canary_leaks_in_cache(canaries: &Canaries, env: &TestEnv) -> Vec<String> {
    let files = cache_files(env);
    let refs: Vec<Output<'_>> = files.iter().map(|path| Output::Path(path)).collect();
    canaries
        .leaks(&refs)
        .unwrap()
        .into_iter()
        .map(|hit| format!("{} in {}", hit.canary, hit.output))
        .collect()
}

fn connect_daemon(env: &TestEnv) -> DaemonClient {
    let runtime = RuntimeFile::read(&runtime_file(env)).unwrap();
    let mut client = DaemonClient::connect(&runtime.endpoint);
    let hello = client.open(
        &Hello::needing(Product::Collie)
            .id("hello")
            .surface(Surface::Cli)
            .token(&runtime.token),
    );
    assert!(hello.get("result").is_some(), "{hello}");
    client
}

fn fetch_and_cache_on_lead(lead: &TestEnv, run_id: &str, url: &str) {
    let mut client = connect_daemon(lead);
    let settings = json!({
        "cache": { "mode": "revalidate" },
        "egress": { "private_ranges": ["127.0.0.1"] },
    });
    let started = client.call(
        1,
        "run.start",
        &json!({ "run_id": run_id, "settings": settings }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let page = client.call(2, "run.new_page", &json!({ "run_id": run_id }));
    let page_id = page["result"]["page_id"].as_str().unwrap().to_owned();
    let went = client.call(3, "page.goto", &json!({ "page_id": page_id, "url": url }));
    assert!(went.get("result").is_some(), "{went}");
    let stopped = client.call(4, "run.stop", &json!({ "run_id": run_id }));
    assert!(stopped.get("result").is_some(), "{stopped}");
}

fn discard_run_on_lead(lead: &TestEnv, run_id: &str) {
    let mut client = connect_daemon(lead);
    let discarded = client.call(1, "run.discard", &json!({ "run_id": run_id }));
    assert!(discarded.get("result").is_some(), "{discarded}");
}

fn spawn_launched_daemon(env: &TestEnv, browsers: &str) -> goodfetch_test_support::Process {
    let mut command = env.process_command(COLLIE);
    command
        .env(BROWSERS_PATH_VARIABLE, browsers)
        .args(["daemon", "launched"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let proc = env.spawn(&mut command).unwrap();
    let mut ready_line = String::new();
    BufReader::new(proc.child().stdout.take().unwrap())
        .read_line(&mut ready_line)
        .unwrap();
    let _runtime: RuntimeFile = serde_json::from_str(&ready_line).unwrap();
    proc
}

fn pending_erasure_count(lead: &TestEnv) -> i64 {
    let path = HomeLayout::of(lead.home()).per_major().join(GROUP_STORE);
    let conn = Connection::open(Path::new(&path)).unwrap();
    conn.query_row("SELECT COUNT(*) FROM pending_erasures", [], |row| {
        row.get(0)
    })
    .unwrap()
}

/// A three-member Daemon group receives an erasure on the Lead Daemon: every
/// member deletes the matching Response cache entries and acknowledges,
/// `cache stats` on each member shows none left, and the Secret canary search
/// over every member's cache bodies and index finds none (ADRs 0046 and 0055,
/// issue 821).
///
/// Covers: story:6-45
#[test]
fn three_member_group_erasure_broadcast_clears_every_members_cache_and_canaries() {
    let lead = TestEnv::new();
    let worker_a = TestEnv::new();
    let worker_b = TestEnv::new();
    short_idle(&lead, 60_000);
    short_idle(&worker_a, 60_000);
    short_idle(&worker_b, 60_000);
    allow_per_daemon_politeness(&lead);
    let _stop_lead = StopsTheDaemon::of(&lead, COLLIE);
    let _stop_a = StopsTheDaemon::of(&worker_a, COLLIE);
    let _stop_b = StopsTheDaemon::of(&worker_b, COLLIE);

    let browsers = browser_cache(&lead)
        .expect("Playwright's Chrome for Testing is installed")
        .to_string_lossy()
        .into_owned();

    let mut canaries = Canaries::new(lead.seed());
    let canary = canaries.plant(SecretKind::HeaderValue).value().to_owned();
    let site = CacheableSite::start("/erased", &format!("<html><body>{canary}</body></html>"));

    // Form a 3-member Daemon group: lead, worker-a, worker-b.
    let formed = answered(
        &lead,
        &browsers,
        &[
            "group",
            "init",
            "--name",
            "lead",
            "--peer-address",
            "127.0.0.1:0",
        ],
        "GroupFormed",
    );
    let run_id = "run-group-erasure-821";
    fetch_and_cache_on_lead(&lead, run_id, &site.url);

    // Seed worker-a and worker-b with the same Run's cached response before they join.
    replicate_cache_dir(&lead, &worker_a);
    replicate_cache_dir(&lead, &worker_b);

    for (member, env) in [("worker-a", &worker_a), ("worker-b", &worker_b)] {
        let minted = answered(&lead, &browsers, &["group", "token"], "JoinTokenMinted");
        let _joined = answered(
            env,
            &browsers,
            &[
                "group",
                "join",
                "--lead",
                formed["peer_address"].as_str().unwrap(),
                "--token",
                minted["token"].as_str().unwrap(),
                "--authority-key",
                minted["authority_key"].as_str().unwrap(),
                "--name",
                member,
                "--peer-address",
                "127.0.0.1:0",
            ],
            "GroupJoined",
        );
    }

    // Confirm every member holds the cached entry and canary before erasure.
    for (name, env) in [
        ("lead", &lead),
        ("worker-a", &worker_a),
        ("worker-b", &worker_b),
    ] {
        let stats = cache_stats(env, &browsers);
        assert!(
            stats["entries"].as_u64().unwrap() >= 1,
            "{name} must hold cached entry before erasure: {stats}"
        );
        assert!(
            !canary_leaks_in_cache(&canaries, env).is_empty(),
            "{name} must hold canary in cache before erasure"
        );
    }

    // Trigger erasure on the Lead Daemon by discarding the Run.
    discard_run_on_lead(&lead, run_id);

    // Every member must have deleted the entries and acknowledged; no canary remains.
    assert_eq!(pending_erasure_count(&lead), 0);
    for (name, env) in [
        ("lead", &lead),
        ("worker-a", &worker_a),
        ("worker-b", &worker_b),
    ] {
        let stats = cache_stats(env, &browsers);
        assert_eq!(
            stats["entries"].as_u64().unwrap(),
            0,
            "{name} cache stats must show 0 entries after erasure: {stats}"
        );
        let leaks = canary_leaks_in_cache(&canaries, env);
        assert!(
            leaks.is_empty(),
            "Secret canary leaked in {name}'s cache after erasure: {leaks:?}"
        );
    }
}

/// A Group member that was unreachable during an erasure broadcast applies and
/// acknowledges the erasure when it rejoins, before it serves any cached entry
/// the erasure covers, and leaves no Secret canary in its cache bodies
/// (ADRs 0046 and 0055, issue 821).
///
/// Covers: story:6-45
#[test]
fn unreachable_member_applies_erasure_on_rejoin_before_serving_any_entry() {
    let lead = TestEnv::new();
    let worker_a = TestEnv::new();
    let worker_b = TestEnv::new();
    short_idle(&lead, 60_000);
    short_idle(&worker_a, 60_000);
    short_idle(&worker_b, 60_000);
    allow_per_daemon_politeness(&lead);
    let _stop_lead = StopsTheDaemon::of(&lead, COLLIE);
    let _stop_a = StopsTheDaemon::of(&worker_a, COLLIE);
    let _stop_b = StopsTheDaemon::of(&worker_b, COLLIE);

    let browsers = browser_cache(&lead)
        .expect("Playwright's Chrome for Testing is installed")
        .to_string_lossy()
        .into_owned();

    let mut canaries = Canaries::new(lead.seed());
    let canary = canaries.plant(SecretKind::HeaderValue).value().to_owned();
    let site = CacheableSite::start(
        "/erased-rejoin",
        &format!("<html><body>{canary}</body></html>"),
    );

    let formed = answered(
        &lead,
        &browsers,
        &[
            "group",
            "init",
            "--name",
            "lead",
            "--peer-address",
            "127.0.0.1:0",
        ],
        "GroupFormed",
    );
    let run_id = "run-group-erasure-rejoin-821";
    fetch_and_cache_on_lead(&lead, run_id, &site.url);

    replicate_cache_dir(&lead, &worker_a);
    replicate_cache_dir(&lead, &worker_b);

    // Join worker-a normally.
    let minted_a = answered(&lead, &browsers, &["group", "token"], "JoinTokenMinted");
    let _joined_a = answered(
        &worker_a,
        &browsers,
        &[
            "group",
            "join",
            "--lead",
            formed["peer_address"].as_str().unwrap(),
            "--token",
            minted_a["token"].as_str().unwrap(),
            "--authority-key",
            minted_a["authority_key"].as_str().unwrap(),
            "--name",
            "worker-a",
            "--peer-address",
            "127.0.0.1:0",
        ],
        "GroupJoined",
    );

    // Start worker-b as a tracked process so we can take it offline cleanly.
    let worker_b_proc = spawn_launched_daemon(&worker_b, &browsers);
    let minted_b = answered(&lead, &browsers, &["group", "token"], "JoinTokenMinted");
    let _joined_b = answered(
        &worker_b,
        &browsers,
        &[
            "group",
            "join",
            "--lead",
            formed["peer_address"].as_str().unwrap(),
            "--token",
            minted_b["token"].as_str().unwrap(),
            "--authority-key",
            minted_b["authority_key"].as_str().unwrap(),
            "--name",
            "worker-b",
            "--peer-address",
            "127.0.0.1:0",
        ],
        "GroupJoined",
    );

    // Take worker-b offline before the Lead broadcasts the erasure.
    let _ = worker_b_proc.child().kill();
    let _ = worker_b_proc.child().wait();
    drop(worker_b_proc);

    // Broadcast erasure on Lead while worker-b is unreachable.
    discard_run_on_lead(&lead, run_id);

    // Lead and worker-a have cleared their caches; worker-b is queued pending.
    for (name, env) in [("lead", &lead), ("worker-a", &worker_a)] {
        let stats = cache_stats(env, &browsers);
        assert_eq!(stats["entries"].as_u64().unwrap(), 0, "{name}: {stats}");
        let leaks = canary_leaks_in_cache(&canaries, env);
        assert!(leaks.is_empty(), "{name} leaked canary: {leaks:?}");
    }
    assert_eq!(pending_erasure_count(&lead), 1);
    assert!(
        !canary_leaks_in_cache(&canaries, &worker_b).is_empty(),
        "offline worker-b still holds the canary on disk before rejoin"
    );

    // Stop the origin site so any replay hit on worker-b could only come from its cache.
    let erased_url = site.url.clone();
    drop(site);

    // Restart worker-b: it must sync and apply pending erasures before serving any call.
    let _rejoined_b = spawn_launched_daemon(&worker_b, &browsers);

    // Immediately (no sleep) verify cache stats is 0, replay misses, canary is gone,
    // and Lead has cleared the pending erasure acknowledgement.
    let stats_b = cache_stats(&worker_b, &browsers);
    assert_eq!(
        stats_b["entries"].as_u64().unwrap(),
        0,
        "rejoined worker-b must have 0 cache entries immediately on rejoin: {stats_b}"
    );
    let leaks_b = canary_leaks_in_cache(&canaries, &worker_b);
    assert!(
        leaks_b.is_empty(),
        "Secret canary leaked in rejoined worker-b's cache: {leaks_b:?}"
    );
    assert_eq!(
        pending_erasure_count(&lead),
        0,
        "Lead must have received worker-b's erasure acknowledgement on rejoin"
    );

    // Verify worker-b's cache refuses to serve the erased entry under `cache.mode: replay`.
    let mut attached_b = Attached::start_with(&worker_b, COLLIE, Duration::from_secs(30), |cmd| {
        cmd.env(BROWSERS_PATH_VARIABLE, &browsers);
    });
    let hello_b = attached_b.open(&Hello::needing(Product::Collie).surface(Surface::Cli));
    assert!(hello_b.get("result").is_some(), "{hello_b}");
    let started = attached_b.ask(
        1,
        "run.start",
        &json!({
            "run_id": "run-verify-no-serve-821",
            "settings": {
                "cache": { "mode": "replay" },
                "egress": { "private_ranges": ["127.0.0.1"] },
            },
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let page = attached_b.ask(
        2,
        "run.new_page",
        &json!({ "run_id": "run-verify-no-serve-821" }),
    );
    assert!(page.get("result").is_some(), "{page}");
    let page_id = page["result"]["page_id"].as_str().unwrap().to_owned();
    let goto = attached_b.ask(
        3,
        "page.goto",
        &json!({ "page_id": page_id, "url": erased_url }),
    );
    assert!(
        goto.get("error").is_some(),
        "rejoined worker-b must NOT serve the erased entry from cache: {goto}"
    );
    let _ = attached_b.ask(
        4,
        "run.stop",
        &json!({ "run_id": "run-verify-no-serve-821" }),
    );
    let _ = attached_b.finish();
}
