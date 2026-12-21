//! Heavy Foxhound soak, kill, scale, tmpfs-full-filesystem, adaptive-delay,
//! and multi-daemon partition-handoff integration tests (`[profile.heavy]`,
//! split from `learned_rules`, `exports`, `outcomes`, `governor`, `pacing`,
//! `partition_handoff`, and `seeds` so T2 `hermetic` stays fast while T3 keeps
//! full coverage).
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous integration tests inspect files, SQLite state, tmpfs mounts, and Proving ground observations"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use goodfetch_test_client::Attached;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    Canaries, DAEMON_DEADLINE, Daemon, Output, ProvingGround, ReceivedRequests, SecretKind, Suite,
    TestEnv,
};
#[cfg(target_os = "linux")]
use goodfetch_test_support::{fill_filesystem, free_filesystem, inside_mount, tmpfs_mounted_home};
use rstest::rstest;
use rusqlite::Connection;
use serde_json::{Value, json};

#[cfg(target_os = "linux")]
use crate::attached_spawned;
use crate::exports::{book, crawl, export, finish, names_in, run_folder, save_as, sha256};
use crate::governor::{in_flight, release, start as start_governor_crawl};
use crate::learned_rules::{crawl_under, ground};
use crate::pacing::{
    SEED as PACING_SEED, SLOW as PACING_SLOW, articles, crawl_at_once, gaps, home as pacing_home,
    settings as pacing_settings,
};
use crate::partition_handoff::{
    LEAD_NAME, StopsDaemon, WORKER_A_NAME, cli_json, join_member, open_daemon, resolving_settings,
    setup_two_member_group, start_two_partition_crawl, wait_for_group_members,
    wait_for_replicated_user_setting,
};
use crate::seeds::{Came, STREAM, next_for_stream, send_seed_batch, start_keep_alive_with};
use crate::site::Site;
use crate::{attached, on_the_daemon};

mod package_consumer;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// The calendar's months, alike and paging on without end, close as a
/// trap once 100 of them after the first brought no new page and no URL
/// outside it: `month(101)` is admitted and fetched before the HTTP run
/// commits (issue #1775), then `month(102)` is refused with `trap_path`,
/// and the Run is `unverified`, naming the count. The agenda's 100 months,
/// one short of it, close nothing, and the Run is `complete`.
///
/// Covers: `story:6-216`, `story:6-310`, `operation:crawl_request.enqueue`
#[test]
fn a_calendar_trap_closes_after_a_hundred_months_and_leaves_the_run_unverified() {
    let no_delay = json!({ "politeness": { "domain": { "delay": 0 } } });
    let (env, proving_ground) = ground();
    let calendar = crawl_under(
        &env,
        &proving_ground,
        "calendar",
        &[("learning.test", "/calendar/2026/01")],
        no_delay.clone(),
    );
    let (agenda_env, agenda_ground) = ground();
    let agenda = crawl_under(
        &agenda_env,
        &agenda_ground,
        "agenda",
        &[("learning.test", "/agenda/2026/01")],
        no_delay,
    );

    let month = |index: u32| {
        proving_ground.url(
            "learning.test",
            &format!("/calendar/{}/{:02}", 2026 + index / 12, index % 12 + 1),
        )
    };
    let refused: Vec<&String> = calendar
        .answers
        .iter()
        .filter(|(_, answer)| *answer == "trap_path")
        .map(|(url, _)| url)
        .collect();
    assert_eq!(
        (
            refused,
            calendar.fetched.get("learning.test"),
            &calendar.report["learned_rules"],
            &calendar.report["completeness"],
            &calendar.report["completeness_reasons"],
        ),
        (
            // HTTP Frontier lessons are noted only when the HTTP run commits
            // (after its handler returns, issue #1775), so `month(100)`'s
            // handler admits `month(101)` before the trap closes at batch end,
            // and `month(101)`'s handler's enqueue of `month(102)` is refused.
            vec![&month(102)],
            Some(&103),
            &json!([{
                "kind": "trap_path",
                "host": "learning.test",
                "path": "/calendar/{number}/{number}",
                "evidence": format!(
                    "100 pages under `/calendar/{{number}}/{{number}}` in a row, from {} to {}, \
                     brought no new page signature and no URL outside it.",
                    month(1),
                    month(100)
                ),
                "merged": [month(102)],
            }]),
            &json!("unverified"),
            &json!([{
                "code": "trap_path",
                "message": "A learned trap refused 1 URL the crawl would otherwise have admitted.",
                "count": 1,
            }]),
        )
    );
    assert_eq!(
        (
            agenda.fetched.get("learning.test"),
            &agenda.report["learned_rules"],
            &agenda.report["completeness"],
        ),
        (Some(&101), &json!([]), &json!("complete"))
    );
}

/// An Export the engine answered is whole even when the engine is killed
/// during the next call, another Export: a new engine on the same home
/// saves it with the bytes its SHA-256 names, and every file the Run's
/// Exports folder shows is whole, named by its own bytes' SHA-256, a killed
/// write leaving at most a hidden temporary file; the same Export made there
/// has the same SHA-256.
///
/// Covers: `story:6-280`, `operation:run.export`, `operation:export.save_as`
#[test]
fn an_export_answered_is_whole_after_the_engine_is_killed_during_the_next_call() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = site.engine(&env);
    crawl((&mut engine, &site), "killed", 200);
    finish(&mut engine, "killed", book);
    let held = export(&mut engine, "killed", "json");
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "next", "method": "run.export",
        "params": { "run_id": "killed", "dataset": "books", "format": "jsonl" },
    }));
    engine.kill();

    let mut later = attached(&env);
    let saved_to = env.home().join("books.json");
    let saved = save_as(&mut later, &held["result"]["export_id"], &saved_to);
    let exports = run_folder(&env, "killed").join("exports").join("1");
    let visible_whole: Vec<bool> = names_in(&exports)
        .into_iter()
        .filter(|name| !name.starts_with('.'))
        .map(|name| sha256(&std::fs::read(exports.join(&name)).unwrap()) == name)
        .collect();
    // The same Export again, on the engine that exits as it should.
    let again = export(&mut later, "killed", "json");
    assert!(later.finished());
    let file = std::fs::read(&saved_to).unwrap();
    let values: Vec<Value> = serde_json::from_slice(&file).unwrap();
    assert_eq!(
        (
            &saved["result"]["sha256"],
            sha256(&file).as_str() == held["result"]["sha256"],
            values.len(),
            !visible_whole.is_empty() && visible_whole.iter().all(|whole| *whole),
            &again["result"]["sha256"],
        ),
        (
            &held["result"]["sha256"],
            true,
            200,
            true,
            &held["result"]["sha256"]
        )
    );
}

#[cfg(target_os = "linux")]
const MIB: u64 = 1 << 20;

/// The tmpfs's size over the home.
#[cfg(target_os = "linux")]
const SIZE: u64 = 64 * MIB;

/// An Attached engine on a tmpfs of its own over the test's home, whose
/// user configuration holds `settings`, with a finished crawl `run_id` of
/// 40 Records of about 50 kB each in `books`. The tmpfs is Linux's: its
/// mount runs through `unshare`.
#[cfg(target_os = "linux")]
fn crawled_on_a_tmpfs((env, site): (&TestEnv, &Site), settings: &str, run_id: &str) -> Attached {
    env.user_configuration(settings);
    let mut command = tmpfs_mounted_home(env, SIZE, FOXHOUND);
    command.arg("attached-engine");
    let mut engine =
        attached_spawned(env, None, &mut command).settings_by_default(&site.settings());
    crawl((&mut engine, site), run_id, 40);
    finish(
        &mut engine,
        run_id,
        |page| json!({ "page": page, "text": "é".repeat(25_000) }),
    );
    engine
}

/// A write the engine's storage refuses mid-file fails `run.export` with
/// `file_write_failed`, side `engine`, reason `storage_full`, naming the
/// Run's folder, and leaves no unfinished file there, hidden or not; once
/// space is freed the same call writes the Export.
///
/// Covers: `story:6-280`, `operation:run.export`, `error:file_write_failed`
#[cfg(target_os = "linux")]
#[test]
fn a_write_the_full_filesystem_refuses_fails_with_file_write_failed_and_leaves_no_file() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = crawled_on_a_tmpfs(
        (&env, &site),
        "storage.low_free = 0\nstorage.critical_free = 0\n",
        "full",
    );
    let pid = engine.pid();
    let folder = run_folder(&env, "full");
    let filler = fill_filesystem(pid, env.home(), 512 * 1024);
    let failed = export(&mut engine, "full", "json");
    let exports = folder.join("exports").join("1");
    let left = names_in(&inside_mount(pid, &exports));
    free_filesystem(&filler);
    let written = export(&mut engine, "full", "json");
    let kept = names_in(&inside_mount(pid, &exports));
    assert!(engine.finished());

    let data = &failed["error"]["data"];
    assert_eq!(
        (
            (
                &data["code"],
                &data["side"],
                &data["reason"],
                &data["os_code"]
            ),
            &data["path"],
            left,
            (&written["result"]["records"], kept),
        ),
        (
            (
                &json!("file_write_failed"),
                &json!("engine"),
                &json!("storage_full"),
                &json!("ENOSPC")
            ),
            &json!(folder.display().to_string()),
            Vec::<String>::new(),
            (
                &json!(40),
                vec![written["result"]["sha256"].as_str().unwrap().to_owned()]
            ),
        )
    );
}

/// While the Run folder's filesystem is at the `critical` storage level,
/// `run.export` fails at once with `file_write_failed`, side `engine`,
/// reason `storage_full`, before writing a byte: the Run's folder holds no
/// Exports folder at all (ADR 0122).
///
/// Covers: `story:6-280`, `operation:run.export`, `error:file_write_failed`, `setting:storage.critical_free`
#[cfg(target_os = "linux")]
#[test]
fn an_export_at_the_critical_storage_level_fails_before_writing() {
    let env = TestEnv::new();
    let site = Site::start(&env);
    let mut engine = crawled_on_a_tmpfs(
        (&env, &site),
        "storage.low_free = 41943040\nstorage.critical_free = 20971520\n",
        "critical",
    );
    let pid = engine.pid();
    let folder = run_folder(&env, "critical");
    let filler = fill_filesystem(pid, env.home(), 10 * MIB);
    let failed = export(&mut engine, "critical", "json");
    let exports = inside_mount(pid, &folder.join("exports")).exists();
    free_filesystem(&filler);
    assert!(engine.finished());

    let data = &failed["error"]["data"];
    assert_eq!(
        (
            (&data["code"], &data["side"], &data["reason"]),
            &data["path"],
            exports,
        ),
        (
            (
                &json!("file_write_failed"),
                &json!("engine"),
                &json!("storage_full")
            ),
            &json!(folder.display().to_string()),
            false,
        )
    );
}

/// Drives the `canaries/3` login flow on `handle`'s page, visits
/// `account_url`, writes `storage_canary` into `localStorage` and
/// `sessionStorage`, and returns `(status, saw_storage, title)`.
fn log_in_and_plant_storage(
    inside: &mut crate::frontier::Inside<'_>,
    handle: &Value,
    (username, password): (&str, &str),
    account_url: &str,
    storage_canary: &str,
) -> (Value, bool, String) {
    let page_id = handle["page_id"].clone();
    for (selector, value) in [
        ("input[name=username]", username),
        ("input[name=password]", password),
    ] {
        let filled = inside.call(
            "locator.fill",
            &json!({
                "locator": { "page_id": page_id, "selector": selector },
                "value": value,
            }),
        );
        assert!(filled.get("result").is_some(), "{filled}");
    }
    let clicked = inside.call(
        "locator.click",
        &json!({
            "locator": { "page_id": page_id, "selector": "button[type=submit]" },
        }),
    );
    assert!(clicked.get("result").is_some(), "{clicked}");
    let waited = inside.call(
        "page.wait_for_url",
        &json!({
            "page_id": page_id,
            "url": { "kind": "glob", "pattern": "**/account" },
        }),
    );
    assert!(waited.get("result").is_some(), "{waited}");
    let visited = inside.call(
        "page.goto",
        &json!({ "page_id": page_id, "url": account_url }),
    );
    assert!(visited.get("result").is_some(), "{visited}");
    let status = visited["result"]["response"]["status"].clone();
    let planted_storage = inside.call(
        "page.evaluate",
        &json!({
            "page_id": page_id,
            "function": "(token) => { localStorage.setItem('session_token', token); sessionStorage.setItem('session_token', token); return [localStorage.getItem('session_token'), sessionStorage.getItem('session_token'), document.title]; }",
            "arg": storage_canary,
        }),
    );
    let values = planted_storage["result"]["value"]
        .as_array()
        .unwrap_or_else(|| panic!("expected evaluation array: {planted_storage}"));
    let saw_storage =
        values[0].as_str() == Some(storage_canary) && values[1].as_str() == Some(storage_canary);
    let title = values[2].as_str().unwrap_or("account").to_owned();
    (status, saw_storage, title)
}

/// An Export of a crawl that logged in carries no Session cookie or browser
/// storage value (ADRs 0015 and 0067): a browser-tier crawl logs into the
/// Proving ground's `canaries/3` login flow (which plants a `SessionCookie`
/// canary in the Session's cookies) and writes a storage canary into both
/// `localStorage` and `sessionStorage`, verifies all three are active in the
/// Session, commits a Record from the authenticated page, and exports the
/// Dataset as JSON, JSONL and CSV; searching every Export finds zero canary
/// leaks.
///
/// Covers: `story:4-114`, `operation:run.export`, `operation:export.save_as`
#[test]
fn an_export_of_a_logged_in_crawl_carries_no_session_cookie_or_storage() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 683).unwrap();
    let mut canaries = Canaries::new(env.seed());
    let planted_cookie = canaries
        .plant_through(&proving_ground, SecretKind::SessionCookie)
        .unwrap();
    let account = planted_cookie.account().unwrap().clone();
    let storage_canary = canaries.plant(SecretKind::CallerAnswer).value().to_owned();
    let login = proving_ground.start_url("canaries/3").unwrap();
    let account_url = login.replace("/login", "/account");
    let mut engine = crate::fetch_tiers::engine(&env);
    let mut account_status = Value::Null;
    let mut saw_storage = false;

    let finished = crate::frontier::crawl_declaring(
        &mut engine,
        "logged-in-export",
        &[json!({ "url": login, "label": "page" })],
        &json!({ "page": {} }),
        &crate::fetch_tiers::settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "browser" },
                "crawl": { "handler": { "concurrency": 1 } },
                "politeness": { "domain": { "delay": 0 } },
                "site_preferences": { "respect_robots_txt": false },
            }),
        ),
        &mut |inside, handle| {
            let (status, stored, title) = log_in_and_plant_storage(
                inside,
                handle,
                (account.username.as_str(), account.password.as_str()),
                &account_url,
                &storage_canary,
            );
            account_status = status;
            saw_storage = stored;
            inside.push(
                handle,
                "pages",
                json!({ "url": account_url, "title": title }),
            );
            json!({ "result": {} })
        },
    );
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    assert_eq!(
        account_status,
        json!(200),
        "authenticated /account page loaded"
    );
    assert_ne!(
        canaries.sightings(&proving_ground).unwrap().len(),
        0,
        "the login flow planted and sent the HttpOnly session cookie canary"
    );
    assert!(saw_storage, "the session stored the browser storage canary");

    let out_dir = env.folder().join("exported");
    let saved_files: Vec<(&str, Vec<u8>)> = ["json", "jsonl", "csv"]
        .into_iter()
        .map(|format| {
            let exported = engine.call(
                &format!("export-{format}"),
                "run.export",
                &json!({ "run_id": "logged-in-export", "dataset": "pages", "format": format }),
                &mut |_| None,
            );
            assert_eq!(exported["result"]["records"], json!(1), "{exported}");
            let path = out_dir.join(format!("pages.{format}"));
            let saved = engine.call(
                &format!("save-{format}"),
                "export.save_as",
                &json!({ "export_id": exported["result"]["export_id"], "path": path }),
                &mut |_| None,
            );
            assert!(saved.get("result").is_some(), "{saved}");
            (format, std::fs::read(&path).unwrap())
        })
        .collect();
    assert!(engine.finished());

    let outputs: Vec<Output<'_>> = saved_files
        .iter()
        .map(|(name, bytes)| Output::Bytes { name, bytes })
        .collect();
    assert_eq!(canaries.leaks(&outputs).unwrap(), Vec::new());
}

/// The Proving ground's seed for the stalled-reader outcomes crawl.
const OUTCOMES_SEED: u64 = 1545;

/// How many `scale.test` items the crawl fetches: more than the handler
/// concurrency, so the crawl leases its work items again and again while
/// the reader stalls.
const OUTCOMES_PAGES: u64 = 200;

/// How many reads the stalled reader sends: their answers, each up to 200
/// outcomes, fill its socket many times over.
const STALLED_READS: usize = 64;

/// Covers: `story:3-149`, `operation:run.outcomes`
#[test]
fn a_reader_that_stalls_does_not_hold_back_a_crawl_of_the_proving_ground() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, OUTCOMES_SEED).unwrap();
    let daemon = Daemon::start_program(&env, Path::new(FOXHOUND), DAEMON_DEADLINE).unwrap();
    let mut crawler = on_the_daemon(&daemon);
    let mut stalled = on_the_daemon(&daemon);
    let seeds: Vec<Value> = (1..=OUTCOMES_PAGES)
        .map(|item| {
            json!({ "url": proving_ground.url("scale.test", &format!("/items/{item}")), "label": "item" })
        })
        .collect();
    let mut handler = |ctx: &mut crate::site::HandlerContext<'_>, params: &Value| {
        let url = params["crawl_request"]["url"].as_str().unwrap();
        ctx.push(params, "items", json!({ "url": url }));
        Some(json!({ "result": {} }))
    };
    crate::site::call_handling(
        &mut crawler,
        "start",
        "crawl.start",
        &json!({
            "run_id": "scale",
            "seeds": seeds,
            "datasets": [{ "name": "items" }],
            "settings": crate::fetch_tiers::settings(
                &proving_ground,
                &json!({
                    "fetch": { "tier": "http" },
                    "politeness": { "domain": { "delay": 0 } },
                }),
            ),
            "labels": { "item": {} },
        }),
        &mut handler,
    );
    for read in 0..STALLED_READS {
        stalled.send(&json!({
            "jsonrpc": "2.0", "id": read, "method": "run.outcomes", "params": { "run_id": "scale" },
        }));
    }

    let report = crate::site::call_handling(
        &mut crawler,
        "finish",
        "run.finish",
        &json!({ "run_id": "scale" }),
        &mut handler,
    );
    let fetched = proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|request| request.host == "scale.test")
        .count();
    let mut prefixes = 0;
    for _ in 0..STALLED_READS {
        let answer = stalled.next().expect("the Daemon closed");
        let positions: Vec<u64> = answer["result"]["outcomes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|outcome| outcome["position"].as_u64().unwrap())
            .collect();
        let count = u64::try_from(positions.len()).unwrap();
        if count > 0 && positions == (1..=count).collect::<Vec<_>>() {
            prefixes += 1;
        }
    }
    let read = stalled.call_handling(
        "all",
        "run.outcomes",
        &json!({ "run_id": "scale", "kinds": ["succeeded"] }),
        &mut |_| Some(json!({ "result": {} })),
    );
    drop((crawler, stalled));
    daemon.stop(&env).unwrap();

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            fetched,
            prefixes,
            read["result"]["outcomes"].as_array().unwrap().len(),
            &read["result"]["ended"],
        ),
        (
            &json!("finished"),
            usize::try_from(OUTCOMES_PAGES).unwrap(),
            STALLED_READS,
            usize::try_from(OUTCOMES_PAGES).unwrap(),
            &json!(true),
        )
    );
}

/// The Runs `flying`'s requests are of, in order.
fn runs(flying: &[(String, String)]) -> Vec<String> {
    let mut runs: Vec<String> = flying.iter().map(|(run_id, _)| run_id.clone()).collect();
    runs.sort();
    runs
}

/// With `governor.http` fixed at 2, the crawl that started first takes
/// both admissions though it could fetch 3 pages at once; the second
/// waits; once the first gives them back, they go to each crawl in turn,
/// and once the first is done, both to the second.
///
/// Covers: `story:3-55`
#[test]
fn two_crawls_take_the_governors_http_admissions_in_turn() {
    let env = TestEnv::new();
    env.user_configuration("governor.http.floor = 2\ngovernor.http.ceiling = 2\n");
    let site = Site::start(&env);
    let mut engine = site.engine(&env);
    let crawls: &[(&str, u64)] = &[("first", 3), ("second", 3)];

    start_governor_crawl(
        &mut engine,
        &site,
        "first",
        &["a.test", "b.test", "api.test"],
    );
    let alone = in_flight(&mut engine, (&crawls[..1], 2), 0);
    start_governor_crawl(
        &mut engine,
        &site,
        "second",
        &["other.test", "many.test", "capped.test"],
    );
    let mut flying = in_flight(&mut engine, (crawls, 2), 0);
    let mut turns = vec![runs(&alone), runs(&flying)];
    let mut done = 0;
    while !flying.is_empty() {
        release(&site, &flying);
        done += u64::try_from(flying.len()).unwrap();
        flying = in_flight(&mut engine, (crawls, 2), done);
        turns.push(runs(&flying));
    }
    for run_id in ["first", "second"] {
        engine.send(&json!({ "jsonrpc": "2.0", "id": run_id, "method": "run.finish", "params": { "run_id": run_id } }));
    }
    assert!(engine.finished());

    assert_eq!(
        turns,
        [
            vec!["first".to_owned(), "first".to_owned()],
            vec!["first".to_owned(), "first".to_owned()],
            vec!["first".to_owned(), "second".to_owned()],
            vec!["second".to_owned(), "second".to_owned()],
            Vec::new(),
        ]
    );
}

/// A crawl of 12 of the host's articles, with the adaptive delay on, a
/// `politeness.domain.delay` of 2 s and a `politeness.backoff.max` of 3 s,
/// while the host slows from about 15 ms an answer to about 4.9 s once
/// three pages were handled: its pages arrive at least the delay apart
/// throughout (within the tenth the robots.txt cases allow, since a delay
/// counts between sends), their gaps lengthen to the cap as the slow
/// answers come in, and none reaches 4 s, short of the 4.9 s the latency
/// alone would space them. (The delay is long enough for that tenth to
/// cover a loaded host: as the host slows, each page goes on a new
/// connection while the earlier ones are held, and there a page reached
/// the Proving ground up to about 180 ms after its engine recorded the
/// send, fix-queue item 79. Under that load a gap also came up to 850 ms
/// past the delay in force, from a send that left late.) A Run whose
/// Politeness is its own, held in memory, paces its pages alike: its grant
/// reserves each send, and each send and latency it notes hold the next
/// (#2171).
///
/// Covers: `story:6-247`, `setting:politeness.domain.adaptive_delay`, `setting:politeness.backoff.max`, `format:politeness-file`
#[rstest]
#[case::shared("shared")]
/// Covers: `setting:politeness.sharing`
#[case::the_runs_own("run")]
fn the_adaptive_delay_lengthens_as_the_host_slows_within_the_delay_and_the_backoff_max(
    #[case] sharing: &str,
) {
    let env = pacing_home();
    let proving_ground = ProvingGround::start(&env, PACING_SEED).unwrap();
    let mut handled = 0;

    crawl_at_once(
        &env,
        &[(
            "adaptive",
            articles(&proving_ground, 1..=12),
            pacing_settings(
                &proving_ground,
                sharing,
                &json!({ "delay": 2_000, "adaptive_delay": true }),
                &json!({ "max": 3_000 }),
            ),
        )],
        &mut || {
            handled += 1;
            if handled == 3 {
                proving_ground.set_time_step(PACING_SLOW).unwrap();
            }
        },
    );
    let gaps = gaps(&proving_ground);

    let never_below = gaps.iter().all(|gap| *gap >= 1_800_000);
    let lengthened = gaps.iter().rev().take(4).all(|gap| *gap >= 2_250_000);
    let never_past = gaps.iter().all(|gap| *gap < 4_000_000);
    assert!(
        gaps.len() == 11 && never_below && lengthened && never_past,
        "{gaps:?}"
    );
}

const WORKER_B_NAME: &str = "member-4";

fn wait_for_observations(proving_ground: &ProvingGround, min_count: usize) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(obs) = proving_ground.observations() {
            let count = ReceivedRequests::of(&obs).of_the_case().count();
            if count >= min_count {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("Proving ground did not observe at least {min_count} requests in time");
}

/// Starts a 2-member Foxhound Daemon group crawling 3 Proving ground sites,
/// adds a 3rd Group member mid-crawl (`member-4`) then removes a member
/// (`member-3` via `group leave`), and proves via Proving ground observations
/// that:
/// - no domain was fetched by two Partitions concurrently (zero overlapping
///   request intervals per host),
/// - the crawl finishes cleanly and the removed member's Partition ends
///   `finished` (never `stopped` or `incomplete`), and
/// - all three sites produce their Dataset records.
///
/// Covers: `story:3-118`
#[test]
fn membership_changes_hand_off_domains_fenced_with_no_concurrent_fetches() {
    let lead = TestEnv::new();
    let worker_a = TestEnv::new();
    let worker_b = TestEnv::new();
    let _stop_lead = StopsDaemon(&lead);
    let _stop_a = StopsDaemon(&worker_a);
    let _stop_b = StopsDaemon(&worker_b);

    let proving_ground = ProvingGround::start(&lead, lead.seed()).expect("Proving ground starts");
    let mut settings = resolving_settings(&proving_ground, 350);
    // Exercise unsealed `durability: batch` sealing on member add / removal drain
    // (`#249`, ADRs 0054 and 0142).
    settings["run_state"] = json!({
        "durability": "batch",
        "commit_interval": 200
    });
    let mut group = setup_two_member_group(&lead, &worker_a, &[&worker_b], &settings);

    let crawl_id = "handoff-live-crawl";
    let started = start_two_partition_crawl(
        &lead,
        &proving_ground,
        crawl_id,
        &settings,
        "live-settings.json",
    );
    let parts = started["partitions"].as_array().unwrap();
    assert_eq!(parts.len(), 2, "{started}");
    let worker_a_part_id = parts.iter().find(|p| p["member"] == WORKER_A_NAME).unwrap()["run_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let lead_part_id = parts.iter().find(|p| p["member"] == LEAD_NAME).unwrap()["run_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Wait until initial Partitions are actively fetching, plant
    // `refetch_stops` and `partition_domain_state` on a domain owned by
    // Worker A (while Worker A still owns it before any membership change),
    // then add Worker B mid-crawl (triggers map_epoch 2 + fenced handoff).
    wait_for_observations(&proving_ground, 1);
    let worker_a_run_file = HomeLayout::of(worker_a.home()).run_file(&worker_a_part_id);
    let planted_domain = plant_handoff_state(&worker_a, &worker_a_run_file, &worker_a_part_id);

    join_member(
        &lead,
        &worker_b,
        &group.peer_address,
        &group.authority_key,
        WORKER_B_NAME,
    );
    wait_for_replicated_user_setting(&worker_b, "network.resolve");
    wait_for_group_members(&lead, 3);

    // Have Worker A leave after Worker B joins. Whether Worker A's Partition is
    // still live (live-source handoff) or already finished while surviving
    // Partitions continue crawling (ended-source handoff, #4473), fenced
    // handoff transfers remaining pending items, `seen_fingerprints`,
    // `refetch_stops`, and `partition_domain_state` to the surviving owners.
    let left = cli_json(&worker_a, &["group", "leave"], "GroupLeft");
    assert_eq!(left["name"], WORKER_A_NAME, "{left}");

    // Verify emptied Partition on Worker A ended `finished` + `complete`
    // (never `stopped` by `StopReason::Drain` or `incomplete`).
    let mut worker_a_client = open_daemon(&worker_a);
    let worker_a_report =
        worker_a_client.call(1, "run.report", &json!({ "run_id": worker_a_part_id }));
    assert!(worker_a_report.get("error").is_none(), "{worker_a_report}");
    assert_eq!(
        worker_a_report["result"]["lifecycle"], "finished",
        "emptied Partition must end `finished`: {worker_a_report}"
    );
    assert_eq!(
        worker_a_report["result"]["completeness"], "complete",
        "emptied Partition must report `complete` over still-owned domains: {worker_a_report}"
    );
    let worker_a_requests = worker_a_report["result"]["usage"]["requests"]
        .as_u64()
        .unwrap_or(0);

    // Wait for the Partitioned crawl to complete and verify its report
    // preserves Worker A's archived usage & records.
    let report = group
        .lead_client
        .call(3, "run.report", &json!({ "run_id": crawl_id }));
    assert!(report.get("error").is_none(), "{report}");
    assert_eq!(
        report["result"]["lifecycle"], "finished",
        "Partitioned crawl must finish cleanly after membership changes: {report}"
    );
    let total_requests = report["result"]["usage"]["requests"].as_u64().unwrap_or(0);
    assert!(
        total_requests >= worker_a_requests,
        "aggregated report must preserve departed Partition usage ({total_requests} < {worker_a_requests}): {report}"
    );

    assert_no_concurrent_fetches(
        &proving_ground,
        &["1.catalog.test", "1.extraction.test", "1.parameters.test"],
    );
    assert_no_duplicate_fetches_after_handoff(&proving_ground);

    if let Some(domain) = planted_domain {
        let joined_worker_part_id = format!("{crawl_id}-p2");
        assert_handoff_state_transferred(
            &domain,
            (&worker_a, &worker_a_part_id),
            &[(&lead, &lead_part_id), (&worker_b, &joined_worker_part_id)],
        );
    }

    if worker_a_run_file.is_file() {
        let conn = Connection::open(&worker_a_run_file).unwrap();
        let pending_left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM work_items WHERE status = 'pending'",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        assert_eq!(
            pending_left, 0,
            "removed member's Partition must leave zero pending work items after live or ended-source handoff"
        );
    }
}

fn plant_handoff_state(
    worker_a: &TestEnv,
    worker_a_run_file: &Path,
    worker_a_part_id: &str,
) -> Option<String> {
    if !worker_a_run_file.is_file() {
        return None;
    }
    let conn = Connection::open(worker_a_run_file).ok()?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    let domain: String = conn
        .query_row(
            "SELECT domain_key FROM work_items WHERE domain_key IS NOT NULL AND domain_key <> '' AND status = 'pending' LIMIT 1",
            [],
            |row| row.get(0),
        )
        .or_else(|_| {
            conn.query_row(
                "SELECT domain_key FROM work_items WHERE domain_key IS NOT NULL AND domain_key <> '' LIMIT 1",
                [],
                |row| row.get(0),
            )
        })
        .ok()?;
    conn.execute(
        "INSERT OR REPLACE INTO partition_domain_state (domain_key, area, state_json)
         VALUES (?1, 'wall_allowance', ?2)",
        (
            domain.as_str(),
            r#"{"refetch_stopped":true,"note":"carried_handoff"}"#,
        ),
    )
    .expect("plant partition_domain_state on worker A");
    let worker_index = HomeLayout::of(worker_a.home())
        .per_major()
        .join("run-index.sqlite");
    let idx_conn = Connection::open(&worker_index).expect("open worker A run-index.sqlite");
    let _ = idx_conn.busy_timeout(Duration::from_secs(5));
    idx_conn
        .execute(
            "INSERT OR REPLACE INTO refetch_stops (domain, run_id, cause, project_file, stopped_at)
             VALUES (?1, ?2, 'challenge', NULL, '2026-11-28T00:00:00Z')",
            (domain.as_str(), worker_a_part_id),
        )
        .expect("plant refetch_stops on worker A");
    Some(domain)
}

fn assert_handoff_state_transferred(
    domain: &str,
    source: (&TestEnv, &str),
    survivors: &[(&TestEnv, &str)],
) {
    let mut found_stop = false;
    let mut found_state = false;
    for (env, part_run_id) in survivors {
        let idx_path = HomeLayout::of(env.home())
            .per_major()
            .join("run-index.sqlite");
        if let Ok(conn) = Connection::open(&idx_path)
            && let Ok(count) = conn.query_row(
                "SELECT COUNT(*) FROM refetch_stops WHERE run_id = ?1 AND domain = ?2",
                (*part_run_id, domain),
                |row| row.get::<_, i64>(0),
            )
            && count > 0
        {
            found_stop = true;
        }
        let run_file = HomeLayout::of(env.home()).run_file(part_run_id);
        if run_file.is_file()
            && let Ok(conn) = Connection::open(&run_file)
            && let Ok(state_json) = conn.query_row(
                "SELECT state_json FROM partition_domain_state WHERE domain_key = ?1 AND area = 'wall_allowance'",
                [domain],
                |row| row.get::<_, String>(0),
            )
            && state_json.contains("carried_handoff")
        {
            found_state = true;
        }
    }
    assert!(
        found_stop,
        "partition handoff (live or ended source) must carry Wall allowance refetch stop for `{domain}` to a surviving Partition"
    );
    assert!(
        found_state,
        "partition handoff (live or ended source) must carry `partition_domain_state` for `{domain}` to a surviving Partition"
    );
    let (source_env, source_part_id) = source;
    let source_idx = HomeLayout::of(source_env.home())
        .per_major()
        .join("run-index.sqlite");
    if let Ok(conn) = Connection::open(&source_idx) {
        let remaining_stops: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM refetch_stops WHERE run_id = ?1 AND domain = ?2",
                (source_part_id, domain),
                |row| row.get(0),
            )
            .unwrap_or(0);
        assert_eq!(
            remaining_stops, 0,
            "departing Partition must remove transferred Wall allowance refetch stop for `{domain}` after ack"
        );
    }
    let source_run_file = HomeLayout::of(source_env.home()).run_file(source_part_id);
    if source_run_file.is_file()
        && let Ok(conn) = Connection::open(&source_run_file)
    {
        let remaining_state: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM partition_domain_state WHERE domain_key = ?1 AND area = 'wall_allowance'",
                [domain],
                |row| row.get(0),
            )
            .unwrap_or(0);
        assert_eq!(
            remaining_state, 0,
            "departing Partition must remove transferred `partition_domain_state` for `{domain}` after ack"
        );
    }
}

fn assert_no_duplicate_fetches_after_handoff(proving_ground: &ProvingGround) {
    let observations = proving_ground.observations().unwrap();
    let mut seen: BTreeMap<(String, String), usize> = BTreeMap::new();
    for req in ReceivedRequests::of(&observations).of_the_case() {
        if req.target == "/robots.txt" {
            continue;
        }
        *seen
            .entry((req.host.clone(), req.target.clone()))
            .or_insert(0) += 1;
    }
    let duplicates: Vec<_> = seen.into_iter().filter(|&(_, count)| count > 1).collect();
    assert!(
        duplicates.is_empty(),
        "partition handoff (live or ended source) must carry `seen_fingerprints` so no page is fetched twice: {duplicates:?}"
    );
}

fn assert_no_concurrent_fetches(proving_ground: &ProvingGround, hosts: &[&str]) {
    let observations = proving_ground.observations().unwrap();
    let requests = ReceivedRequests::of(&observations);
    let mut by_host: BTreeMap<String, Vec<(u64, u64, String)>> = BTreeMap::new();
    for req in requests.of_the_case() {
        let arrived = req.timing.arrived_microseconds;
        let answered = req.timing.answered_microseconds.unwrap_or(arrived);
        by_host
            .entry(req.host.clone())
            .or_default()
            .push((arrived, answered, req.target.clone()));
    }
    for host in hosts {
        let host_reqs = by_host
            .get(*host)
            .unwrap_or_else(|| panic!("expected observations for {host}, got {by_host:?}"));
        assert!(!host_reqs.is_empty(), "host {host} must have fetched pages");
        let mut sorted = host_reqs.clone();
        sorted.sort_by_key(|(arrived, _, _)| *arrived);
        for window in sorted.windows(2) {
            let (prev_start, prev_end, ref prev_target) = window[0];
            let (next_start, _, ref next_target) = window[1];
            assert!(
                next_start >= prev_end,
                "concurrent fetch overlap on {host}: {prev_target} [{prev_start}..{prev_end}] overlapped {next_target} at {next_start}"
            );
        }
    }
}

/// The engine's resident memory in bytes, as `ps` reads it; `None` on
/// Windows, which has no `ps`.
fn resident_bytes(env: &TestEnv, pid: u32) -> Option<u64> {
    if cfg!(windows) {
        return None;
    }
    let output = env
        .process_command("/bin/ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let kibibytes: u64 = String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    Some(kibibytes * 1024)
}

/// A million seeds streamed through `run.add_seeds` (a hundred thousand
/// outside the Release suite) are each answered in order, while the engine
/// holds no more than its credits of them: on macOS and Linux, its resident
/// memory once they are all added is within 64 MiB of what it was after the
/// first tenth, where buffering the stream would take hundreds.
///
/// The Run keeps the seeds it admitted in memory up to its
/// `run_state.memory.budget`, since a seed list counts against that budget
/// (ADR 0142), so the crawl runs with a 16 MiB budget: the 64 MiB bound
/// covers it beside the credits' share, where the default 64 MiB budget
/// alone would fill the bound.
///
/// Covers: `story:6-209`, `operation:run.add_seeds`
#[test]
fn a_million_seeds_stream_through_add_seeds_with_the_engines_memory_bounded_by_its_credits() {
    let env = TestEnv::new();
    let count: u64 = match env.suite() {
        Suite::Release => 1_000_000,
        _ => 100_000,
    };
    let site = Site::start(&env);
    let mut engine = site.engine(&env);
    start_keep_alive_with(
        &mut engine,
        "million",
        &site.url("many.test", "/0"),
        &json!({
            "durability": "off",
            "memory": { "budget": 16 * 1024 * 1024 },
        }),
    );
    let mut unanswered = |_: &Value| None;
    engine.send(&json!({
        "jsonrpc": "2.0", "id": STREAM, "method": "run.add_seeds",
        "params": { "run_id": "million" },
    }));
    let prefixes: Vec<String> = (0..64)
        .map(|aisle| site.url("many.test", &format!("/{aisle}/")))
        .collect();
    let mut credits = 0;
    let mut next = 1;
    let mut answered = 0;
    let mut out_of_order = 0;
    let mut after_a_tenth: Option<Option<u64>> = None;
    let mut highest: Option<u64> = None;
    while answered < count {
        if credits > 0 && next <= count {
            let batch_end = (next + credits).min(count + 1);
            let batch_len = usize::try_from(batch_end - next).unwrap();
            let mut batch = Vec::with_capacity(batch_len);
            for n in next..batch_end {
                let prefix = &prefixes[usize::try_from(n % 64).unwrap()];
                let mut url = String::with_capacity(prefix.len() + 10);
                url.push_str(prefix);
                let _ = write!(url, "{n}");
                let mut entry = serde_json::Map::with_capacity(2);
                entry.insert("url".to_owned(), Value::String(url));
                entry.insert("label".to_owned(), Value::String("page".to_owned()));
                batch.push(Value::Object(entry));
            }
            next = batch_end;
            credits -= batch_len as u64;
            send_seed_batch(&mut engine, batch, next > count);
            continue;
        }
        match next_for_stream(&mut engine, &mut unanswered) {
            Came::Credit(granted) => credits += granted,
            Came::Answers(answers) => {
                for answer in answers {
                    answered += 1;
                    let n: u64 = answer["url"]
                        .as_str()
                        .unwrap()
                        .rsplit('/')
                        .next()
                        .unwrap()
                        .parse()
                        .unwrap();
                    if n != answered || answer["kind"] != "added" {
                        out_of_order += 1;
                    }
                }
                if after_a_tenth.is_none() && answered >= count / 10 {
                    after_a_tenth = Some(resident_bytes(&env, engine.pid()));
                }
                if answered % 50_000 == 0 {
                    highest = highest.max(resident_bytes(&env, engine.pid()));
                }
            }
            Came::Reply(reply) => panic!("the stream ended early: {reply}"),
        }
    }
    let reply = next_for_stream(&mut engine, &mut unanswered);
    highest = highest.max(resident_bytes(&env, engine.pid()));
    let exited = engine.finished();

    assert_eq!(
        (out_of_order, exited, reply),
        (
            0,
            true,
            Came::Reply(
                json!({ "jsonrpc": "2.0", "id": STREAM, "result": { "added": count, "not_added": 0 } })
            )
        )
    );
    if let (Some(Some(after_a_tenth)), Some(highest)) = (after_a_tenth, highest) {
        assert!(
            highest < after_a_tenth + 64 * 1024 * 1024,
            "the engine grew from {after_a_tenth} to {highest} bytes"
        );
    }
}
