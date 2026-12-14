//! Multi-process Daemon group erasure broadcast and rejoin-sync tests on
//! Collie's executable (ADRs 0046 and 0055, issue 821).
#![expect(
    clippy::disallowed_types,
    reason = "loopback test HTTP server binds a local TcpListener, wakes it via TcpStream on drop, and coordinates shutdown with an AtomicBool"
)]
#![expect(
    clippy::too_many_lines,
    reason = "end-to-end three-Group-member Daemon group scenarios verify form, cache, erasure, rejoin, and canary checks in sequence"
)]

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::GROUP_STORE;
use goodfetch_test_client::{DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{Canaries, Output, RuntimeFile, SecretKind, TestEnv, browser_cache};
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::daemon::{StopsTheDaemon, runtime_file, short_idle};
use crate::group::{
    allow_per_daemon_politeness, answered_with_browsers as answered, spawn_launched_daemon,
};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// A minimal loopback HTTP server serving one cacheable HTML page carrying
/// `body` with `Cache-Control: public, max-age=3600`.
struct CacheableSite {
    addr: SocketAddr,
    url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl CacheableSite {
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous loopback test HTTP server runs on a dedicated std::thread::spawn thread"
    )]
    fn start(path: &str, body: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: public, max-age=3600\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let handle = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0_u8; 2048];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        Self {
            addr,
            url: format!("http://127.0.0.1:{}{path}", addr.port()),
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for CacheableSite {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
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
/// `bodies/` directory into `target` so every Group member holds cached entries
/// for the same Run ID with the exact engine schema.
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous multi-process test helper copies Response cache files between test homes"
)]
fn replicate_cache_dir(source: &TestEnv, target: &TestEnv) {
    let source_dir = cache_dir(source);
    let target_dir = cache_dir(target);
    let source_index = source_dir.join("index.sqlite");
    let conn = Connection::open(&source_index).unwrap();
    let _: i64 = conn
        .prepare_cached("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap()
        .query_row([], |row| row.get(0))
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
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous multi-process test helper lists Response cache body files for canary scans"
)]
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

fn pending_erasure_count(lead: &TestEnv) -> i64 {
    let path = HomeLayout::of(lead.home()).per_major().join(GROUP_STORE);
    let conn = Connection::open(Path::new(&path)).unwrap();
    conn.prepare_cached("SELECT COUNT(*) FROM pending_erasures")
        .unwrap()
        .query_row([], |row| row.get(0))
        .unwrap()
}

/// A three-Group-member Daemon group receives an erasure on the Lead Daemon:
/// every Group member deletes the matching Response cache entries and
/// acknowledges, `cache stats` on each Group member shows none left, and the
/// Secret canary search over every Group member's cache bodies and index finds
/// none (ADRs 0046 and 0055, issue 821).
///
/// Covers: `story:6-45`, `command:cache.stats`
#[test]
fn three_group_member_erasure_broadcast_clears_every_group_members_cache_and_canaries() {
    let lead = TestEnv::new();
    let group_member_a = TestEnv::new();
    let group_member_b = TestEnv::new();
    short_idle(&lead, 60_000);
    short_idle(&group_member_a, 60_000);
    short_idle(&group_member_b, 60_000);
    allow_per_daemon_politeness(&lead);
    let _stop_lead = StopsTheDaemon::of(&lead, COLLIE);
    let _stop_a = StopsTheDaemon::of(&group_member_a, COLLIE);
    let _stop_b = StopsTheDaemon::of(&group_member_b, COLLIE);

    let browsers = browser_cache(&lead)
        .expect("Playwright's Chrome for Testing is installed")
        .to_string_lossy()
        .into_owned();

    let mut canaries = Canaries::new(lead.seed());
    let canary = canaries.plant(SecretKind::HeaderValue).value().to_owned();
    let site = CacheableSite::start("/erased", &format!("<html><body>{canary}</body></html>"));

    // Form a three-Group-member Daemon group: lead, group-member-a, group-member-b.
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

    // Seed group-member-a and group-member-b with the same Run's cached response before they join.
    replicate_cache_dir(&lead, &group_member_a);
    replicate_cache_dir(&lead, &group_member_b);

    for (name, env) in [
        ("group-member-a", &group_member_a),
        ("group-member-b", &group_member_b),
    ] {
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
                name,
                "--peer-address",
                "127.0.0.1:0",
            ],
            "GroupJoined",
        );
    }

    // Confirm every Group member holds the cached entry and canary before erasure.
    for (name, env) in [
        ("lead", &lead),
        ("group-member-a", &group_member_a),
        ("group-member-b", &group_member_b),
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

    // Every Group member must have deleted the entries and acknowledged; no canary remains.
    assert_eq!(pending_erasure_count(&lead), 0);
    for (name, env) in [
        ("lead", &lead),
        ("group-member-a", &group_member_a),
        ("group-member-b", &group_member_b),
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
/// Covers: `story:6-45`
#[test]
fn unreachable_group_member_applies_erasure_on_rejoin_before_serving_any_entry() {
    let lead = TestEnv::new();
    let group_member_a = TestEnv::new();
    let group_member_b = TestEnv::new();
    short_idle(&lead, 60_000);
    short_idle(&group_member_a, 60_000);
    short_idle(&group_member_b, 60_000);
    allow_per_daemon_politeness(&lead);
    let _stop_lead = StopsTheDaemon::of(&lead, COLLIE);
    let _stop_a = StopsTheDaemon::of(&group_member_a, COLLIE);
    let _stop_b = StopsTheDaemon::of(&group_member_b, COLLIE);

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

    replicate_cache_dir(&lead, &group_member_a);
    replicate_cache_dir(&lead, &group_member_b);

    // Join group-member-a normally.
    let minted_a = answered(&lead, &browsers, &["group", "token"], "JoinTokenMinted");
    let _joined_a = answered(
        &group_member_a,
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
            "group-member-a",
            "--peer-address",
            "127.0.0.1:0",
        ],
        "GroupJoined",
    );

    // Start group-member-b as a tracked process so we can take it offline cleanly.
    let group_member_b_proc = spawn_launched_daemon(&group_member_b, &browsers);
    let minted_b = answered(&lead, &browsers, &["group", "token"], "JoinTokenMinted");
    let _joined_b = answered(
        &group_member_b,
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
            "group-member-b",
            "--peer-address",
            "127.0.0.1:0",
        ],
        "GroupJoined",
    );

    // Take group-member-b offline before the Lead Daemon broadcasts the erasure.
    let _ = group_member_b_proc.child().kill();
    let _ = group_member_b_proc.child().wait();
    drop(group_member_b_proc);

    // Broadcast erasure on the Lead Daemon while group-member-b is unreachable.
    discard_run_on_lead(&lead, run_id);

    // Lead Daemon and group-member-a have cleared their caches; group-member-b is queued pending.
    for (name, env) in [("lead", &lead), ("group-member-a", &group_member_a)] {
        let stats = cache_stats(env, &browsers);
        assert_eq!(stats["entries"].as_u64().unwrap(), 0, "{name}: {stats}");
        let leaks = canary_leaks_in_cache(&canaries, env);
        assert!(leaks.is_empty(), "{name} leaked canary: {leaks:?}");
    }
    assert_eq!(pending_erasure_count(&lead), 1);
    assert!(
        !canary_leaks_in_cache(&canaries, &group_member_b).is_empty(),
        "offline group-member-b still holds the canary on disk before rejoin"
    );

    // Stop the origin site so any cache hit on group-member-b under
    // `cache.mode: revalidate` (matching `Cache-Control: public, max-age=3600`)
    // could only come from its Response cache.
    let erased_url = site.url.clone();
    drop(site);

    // Restart group-member-b: it must sync and apply pending erasures before serving any call.
    let _rejoined_b = spawn_launched_daemon(&group_member_b, &browsers);

    // Immediately (no sleep) verify cache stats is 0, canary is gone, and Lead
    // Daemon has cleared the pending erasure acknowledgement.
    let stats_b = cache_stats(&group_member_b, &browsers);
    assert_eq!(
        stats_b["entries"].as_u64().unwrap(),
        0,
        "rejoined group-member-b must have 0 cache entries immediately on rejoin: {stats_b}"
    );
    let leaks_b = canary_leaks_in_cache(&canaries, &group_member_b);
    assert!(
        leaks_b.is_empty(),
        "Secret canary leaked in rejoined group-member-b's cache: {leaks_b:?}"
    );
    assert_eq!(
        pending_erasure_count(&lead),
        0,
        "Lead Daemon must have received group-member-b's erasure acknowledgement on rejoin"
    );

    // Verify group-member-b's rejoined Daemon refuses to serve the erased entry
    // under `cache.mode: revalidate` (matching the mode that cached it).
    let mut client_b = connect_daemon(&group_member_b);
    let started = client_b.call(
        1,
        "run.start",
        &json!({
            "run_id": "run-verify-no-serve-821",
            "group_member": "group-member-b",
            "settings": {
                "cache": { "mode": "revalidate" },
                "egress": { "private_ranges": ["127.0.0.1"] },
            },
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let page = client_b.call(
        2,
        "run.new_page",
        &json!({ "run_id": "run-verify-no-serve-821" }),
    );
    assert!(page.get("result").is_some(), "{page}");
    let page_id = page["result"]["page_id"].as_str().unwrap().to_owned();
    let goto = client_b.call(
        3,
        "page.goto",
        &json!({ "page_id": page_id, "url": erased_url }),
    );
    assert_eq!(
        goto["error"]["data"]["code"],
        json!("navigation_failed"),
        "rejoined group-member-b must NOT serve the erased entry from cache: {goto}"
    );
    let stopped = client_b.call(
        4,
        "run.stop",
        &json!({ "run_id": "run-verify-no-serve-821" }),
    );
    assert!(stopped.get("result").is_some(), "{stopped}");
}
