//! A Run on Collie's executable over stdio (spec #213's Seam 1): its file in
//! the per-user, per-major data folder of the Goodfetch home, or of the OS's
//! usual folders when `GOODFETCH_HOME` is unset (ADR 0059), in WAL mode
//! under its writer's lock, listed in the Run index, with its three axes
//! when it ends, and its stop once its `timeout.run` passed.

#![expect(
    clippy::disallowed_methods,
    reason = "a test's own statements, on no Shared path (ADR 0140)"
)]

use std::path::Path;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::run::RunInstance;
use goodfetch_test_client::HomeLayout;
#[cfg(unix)]
use goodfetch_test_support::MESSAGE_DEADLINE;
use goodfetch_test_support::TestEnv;
use rusqlite::Connection;
use serde_json::{Value, json};

use goodfetch_test_client::{Attached, Hello, hello};

use crate::COLLIE;

/// Starts and finishes the Run `run_id`, and answers its report.
fn start_and_finish(engine: &mut Attached, run_id: &str) -> Value {
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    engine.ask(1, "run.start", &json!({ "run_id": run_id }));
    engine.ask(2, "run.finish", &json!({ "run_id": run_id }))
}

fn journal_mode(file: &Path) -> String {
    Connection::open(file)
        .unwrap()
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap()
}

/// Covers: `story:3-25`, `story:3-28`, `operation:run.start`, `operation:run.finish`
#[test]
fn a_run_on_collies_executable_keeps_its_own_wal_file_in_the_goodfetch_homes_per_major_folder() {
    let env = TestEnv::new();
    let mut engine = Attached::start(&env, COLLIE);

    let report = start_and_finish(&mut engine, "first");
    let (rest, exited) = engine.finish();

    let layout = HomeLayout::of(env.home());
    let file = layout.run_file("first");
    let listed: String = Connection::open(layout.run_index())
        .unwrap()
        .query_row(
            "SELECT lifecycle FROM runs WHERE run_id = 'first'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        (
            (
                &report["result"]["lifecycle"],
                &report["result"]["completeness"]
            ),
            journal_mode(&file),
            layout.run_folder("first").join("run.lock").exists(),
            listed,
            (rest, exited),
        ),
        (
            (&json!("finished"), &json!("complete")),
            "wal".to_owned(),
            true,
            "finished".to_owned(),
            (vec![], true),
        )
    );
}

/// Without `GOODFETCH_HOME`, the run files go to the OS's usual data folder
/// (ADR 0059). Windows' Known Folders ignore the environment, so the case
/// runs where the environment moves the data folder.
///
/// Covers: `story:3-28`
#[cfg(unix)]
#[test]
fn without_goodfetch_home_a_run_goes_to_the_oss_usual_data_folder() {
    let env = TestEnv::new();
    let mut engine = Attached::start_with(&env, COLLIE, MESSAGE_DEADLINE, |command| {
        command.env_remove("GOODFETCH_HOME");
    });

    start_and_finish(&mut engine, "usual");
    let _ = engine.finish();

    let data = if cfg!(target_os = "macos") {
        Path::new(&env.env()["HOME"])
            .join("Library")
            .join("Application Support")
    } else {
        Path::new(&env.env()["XDG_DATA_HOME"]).to_owned()
    };
    let file = HomeLayout::of(&data.join("goodfetch")).run_file("usual");
    assert_eq!(
        (file.exists(), HomeLayout::of(env.home()).runs().exists()),
        (true, false)
    );
}

/// A Run past its `timeout.run` stops at its next safe point, at once for a
/// Run its program drives, `stopped` and `incomplete` with the stop reason
/// `timeout` and no Error code of its own; the test sets a short value on
/// the Connection, the one scope that sets it (ADR 0083), as every duration
/// the engine waits on is a setting (ADR 0059).
///
/// Covers: `story:3-52`, `setting:timeout.run`, `operation:events.subscribe`, `event:run.axes_changed`
#[test]
fn a_run_past_a_short_run_timeout_stops_with_the_stop_reason_timeout() {
    let env = TestEnv::new();
    let mut engine = Attached::start(&env, COLLIE);
    let timed = Hello::needing(Product::Collie).with(|params| {
        params.settings = json!({ "timeout": { "run": 200 } })
            .as_object()
            .cloned()
            .unwrap();
    });
    engine.send(&timed.message());
    let _ = engine.next();
    engine.send(
        &json!({ "jsonrpc": "2.0", "id": "events", "method": "events.subscribe", "params": {} }),
    );
    engine.send(&json!({ "jsonrpc": "2.0", "method": "$/credit", "params": { "id": "events", "credits": 16 } }));
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "start", "method": "run.start",
        "params": { "run_id": "timed" },
    }));

    let stopped = loop {
        let message = engine.next().unwrap();
        let events = message["params"]["events"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if let Some(event) = events.into_iter().find(|event| {
            event["event"] == "run.axes_changed" && event["data"]["lifecycle"] == "stopped"
        }) {
            break event;
        }
    };
    engine.send(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "run.finish", "params": { "run_id": "timed" },
    }));
    // The Run's last progress value may come between.
    let report = loop {
        let message = engine.next().unwrap();
        if message["id"] == 1 {
            break message;
        }
    };
    let (_, exited) = engine.finish();

    assert_eq!(
        (
            &stopped["data"]["run_id"],
            &report["result"]["lifecycle"],
            &report["result"]["completeness"],
            &report["result"]["stop_reason"],
            exited,
        ),
        (
            &json!("timed"),
            &json!("stopped"),
            &json!("incomplete"),
            &json!({ "kind": "timeout" }),
            true,
        )
    );
}

/// A progress value but its position and the moment it was read, which
/// only order values.
fn settled(mut progress: Value) -> Value {
    if let Some(fields) = progress.as_object_mut() {
        fields.remove("position");
        fields.remove("at");
    }
    progress
}

/// The program's own status line on Collie's executable (RT-15): carried
/// on `run.progress`, in the Run's state and in its Run index row.
///
/// Covers: `story:3-129`, `operation:run.set_progress_message`, `event:run.progress`
#[test]
fn a_progress_message_on_collies_executable_is_carried_on_progress_and_kept() {
    let env = TestEnv::new();
    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    engine.send(
        &json!({ "jsonrpc": "2.0", "id": "events", "method": "events.subscribe", "params": {} }),
    );
    engine.send(&json!({ "jsonrpc": "2.0", "method": "$/credit", "params": { "id": "events", "credits": 16 } }));
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "start", "method": "run.start", "params": { "run_id": "noted" },
    }));
    while engine.next().unwrap()["id"] != "start" {}
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "message", "method": "run.set_progress_message",
        "params": { "run_id": "noted", "message": "Reading page 3 of 10" },
    }));

    let (mut answer, mut progress) = (None, None);
    while answer.is_none() || progress.is_none() {
        let message = engine.next().unwrap();
        if message["id"] == "message" {
            answer = Some(message);
            continue;
        }
        let events = message["params"]["events"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if let Some(event) = events
            .into_iter()
            .find(|event| event["event"] == "run.progress")
        {
            progress = Some(event["data"].clone());
        }
    }
    let (_, exited) = engine.finish();

    let layout = HomeLayout::of(env.home());
    let in_index: Option<String> = Connection::open(layout.run_index())
        .unwrap()
        .query_row(
            "SELECT progress_message FROM runs WHERE run_id = 'noted'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let (in_state, instance_bytes): (Option<String>, Vec<u8>) =
        Connection::open(layout.run_file("noted"))
            .unwrap()
            .query_row("SELECT progress_message, instance_id FROM run", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
    let run_instance = RunInstance::from_bytes(
        <[u8; 16]>::try_from(instance_bytes.as_slice()).expect("16-byte instance_id"),
    );
    let expected = json!({
        "run_id": "noted",
        "run_instance": run_instance,
        "lifecycle": "running",
        "writer": "live",
        "epoch": 1,
        "pauses": [],
        "message": "Reading page 3 of 10",
        "last": false,
    });
    assert_eq!(
        (
            settled(answer.unwrap()["result"].clone()),
            settled(progress.unwrap()),
            in_state,
            in_index,
            exited,
        ),
        (
            expected.clone(),
            expected,
            Some("Reading page 3 of 10".to_owned()),
            Some("Reading page 3 of 10".to_owned()),
            true,
        )
    );
}

/// A Collie engine leaves the Politeness file's domain limits, which are
/// Foxhound's, untouched (ADR 0098), and a Collie Run takes
/// `politeness.sharing`, which also governs its proxies' limits (ADR 0088),
/// marked in its result when not `shared`.
///
/// Covers: `story:3-85`, `setting:politeness.sharing`, `format:politeness-file`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test reads the Politeness file's bytes itself"
)]
fn a_collie_run_leaves_the_politeness_files_domain_limits_untouched() {
    let env = TestEnv::new();
    let file = env.home().join("politeness.sqlite");
    Connection::open(&file)
        .unwrap()
        .execute_batch(
            "CREATE TABLE domain_limits (key TEXT NOT NULL PRIMARY KEY, ready_at INTEGER,
                 backoffs INTEGER NOT NULL, ceiling INTEGER, ceiling_changed_at INTEGER,
                 last_start INTEGER) STRICT;
             INSERT INTO domain_limits VALUES ('shop.test', 1767603602000, 1, 2, 1767603600000, 1767603600000);",
        )
        .unwrap();
    let before = std::fs::read(&file).unwrap();
    let mut engine = Attached::start(&env, COLLIE);

    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    engine.ask(
        1,
        "run.start",
        &json!({ "run_id": "program", "settings": { "politeness": { "sharing": "per_daemon" } } }),
    );
    let report = engine.ask(2, "run.finish", &json!({ "run_id": "program" }));
    let (_, exited) = engine.finish();

    assert_eq!(
        (
            &report["result"]["weakened"],
            exited,
            std::fs::read(&file).unwrap() == before,
        ),
        (
            &json!([{ "key": "politeness.sharing", "value": "per_daemon", "layer": "run", "origin": "settings" }]),
            true,
            true,
        )
    );
}

/// Covers: `story:12-13`
#[test]
fn run_list_keeps_missing_and_erased_rows() {
    let env = TestEnv::new();
    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    for (id, run_id) in [(1, "kept"), (2, "missing"), (3, "erased")] {
        engine.ask(id, "run.start", &json!({ "run_id": run_id }));
        engine.ask(id + 10, "run.finish", &json!({ "run_id": run_id }));
    }
    let discarded = engine.ask(30, "run.discard", &json!({ "run_id": "erased" }));
    assert!(discarded.get("result").is_some(), "{discarded}");
    let _ = engine.finish();

    // Remove the run folder on disk so `missing` has no files left while its index row stays.
    std::fs::remove_dir_all(HomeLayout::of(env.home()).run_folder("missing")).unwrap();

    let reindexed = goodfetch_test_support::cli(&env, COLLIE)
        .args(["runs", "reindex", "--json"])
        .run()
        .unwrap();
    assert_eq!(reindexed.exit, Some(0), "{}", reindexed.stderr);

    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let listed = engine.ask(1, "run.list", &json!({}));
    let _ = engine.finish();

    let rows: Vec<(&str, &str)> = listed["result"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| Some((row["run_id"].as_str()?, row["presence"].as_str()?)))
        .collect();
    assert!(rows.contains(&("kept", "present")), "{listed}");
    assert!(rows.contains(&("missing", "missing")), "{listed}");
    assert!(rows.contains(&("erased", "erased")), "{listed}");
}

/// Covers: `story:6-20`, `story:6-22`
#[test]
fn run_downloads_save_from_run_folder_and_are_removed_on_run_discard() {
    use goodfetch_protocol::download::DownloadId;
    use goodfetch_protocol::run::RunId;

    const BYTES: &[u8] = b"hello";
    const SHA256: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    let env = TestEnv::new();
    let mut engine = Attached::start(&env, COLLIE);
    let _ = start_and_finish(&mut engine, "dl-run");
    let _ = engine.finish();

    // Store a download file in the Run's folder (`files/<sha256>`) and its `run_downloads` row.
    let layout = HomeLayout::of(env.home());
    let files_dir = layout.run_folder("dl-run").join("files");
    std::fs::create_dir_all(&files_dir).unwrap();
    let stored = files_dir.join(SHA256);
    std::fs::write(&stored, BYTES).unwrap();
    Connection::open(layout.run_file("dl-run"))
        .unwrap()
        .execute(
            "INSERT INTO run_downloads (position, url, suggested_filename, state, size, sha256) VALUES (1, 'https://example.test/report.csv', 'report.csv', 'complete', ?1, ?2)",
            rusqlite::params![i64::try_from(BYTES.len()).unwrap(), SHA256],
        )
        .unwrap();

    let download_id = DownloadId::of(&RunId::parse("dl-run").unwrap(), 1);
    let saved_path = env.folder().join("saved-report.csv");
    let after_discard_path = env.folder().join("after-discard.csv");

    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let saved = engine.ask(
        1,
        "download.save_as",
        &json!({ "download_id": download_id, "path": saved_path.display().to_string() }),
    );
    assert!(saved.get("result").is_some(), "{saved}");
    assert_eq!(std::fs::read(&saved_path).unwrap(), BYTES);

    let discarded = engine.ask(2, "run.discard", &json!({ "run_id": "dl-run" }));
    assert!(discarded.get("result").is_some(), "{discarded}");
    assert!(!stored.exists(), "discarded run download must be removed");

    let after = engine.ask(
        3,
        "download.save_as",
        &json!({ "download_id": download_id, "path": after_discard_path.display().to_string() }),
    );
    let _ = engine.finish();

    assert_eq!(
        after["error"]["data"]["code"],
        json!("run_not_found"),
        "{after}"
    );
    assert!(!after_discard_path.exists());
}

/// Covers: `story:3-38`
#[test]
fn run_resume_refuses_newer_checkpoint_format_and_older_major_names_upgrade_files() {
    use goodfetch_protocol::catalog::ProtocolVersion;
    use goodfetch_protocol::formats::{Compatibility, Format, RUN_STATE};

    let env = TestEnv::new();
    let ckpt = env.folder().join("ckpt-38.sqlite");
    let location = ckpt.display().to_string();

    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let started = engine.ask(1, "run.start", &json!({ "run_id": "src-38" }));
    assert!(started.get("result").is_some(), "{started}");
    let migrated = engine.ask(
        2,
        "run.migrate",
        &json!({ "run_id": "src-38", "location": location }),
    );
    assert!(migrated.get("result").is_some(), "{migrated}");
    let _ = engine.finish();

    Connection::open(&ckpt)
        .unwrap()
        .execute(
            "UPDATE format SET version = '0.2' WHERE name = 'run-state'",
            [],
        )
        .unwrap();

    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let refused = engine.ask(
        1,
        "run.resume",
        &json!({ "run_id": "resumed-38", "checkpoint": location }),
    );
    let _ = engine.finish();

    assert_eq!(
        refused["error"]["data"]["code"],
        json!("format_version_unsupported"),
        "{refused}"
    );
    let message = refused["error"]["message"].as_str().unwrap().to_lowercase();
    assert!(
        message.contains("upgrade"),
        "expected upgrade guidance in message: {refused}"
    );

    let reader = Format {
        version: ProtocolVersion { major: 1, minor: 0 },
        ..RUN_STATE
    };
    let older =
        goodfetch_engine::call_error::format_refusal(&reader, "0.1", Compatibility::OlderMajor);
    assert_eq!(older.code(), "format_version_unsupported");
    assert!(
        older.message().contains("upgrade-files"),
        "{}",
        older.message()
    );
}

/// Covers: `story:3-131`
#[test]
fn run_abort_and_migrate_emit_lifecycle_and_checkpoint_events() {
    let env = TestEnv::new();
    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "sub",
        "method": "events.subscribe",
        "params": {},
    }));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/credit",
        "params": { "id": "sub", "credits": 32 },
    }));

    let collect_until = |engine: &mut Attached, reply_id: u64| -> Vec<String> {
        let mut seen = Vec::new();
        loop {
            let msg = engine.next().expect("engine closed before lifecycle reply");
            if msg["id"] == json!(reply_id) {
                assert!(msg.get("result").is_some(), "{msg}");
                return seen;
            }
            if let Some(events) = msg["params"]["events"].as_array() {
                for event in events {
                    if let Some(name) = event["event"].as_str() {
                        seen.push(name.to_owned());
                    }
                }
            }
        }
    };

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "run.start",
        "params": { "run_id": "aborted-131" },
    }));
    let _ = collect_until(&mut engine, 2);
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "run.abort",
        "params": { "run_id": "aborted-131" },
    }));
    let abort_events = collect_until(&mut engine, 3);
    assert!(
        abort_events.iter().any(|e| e == "run.aborting"),
        "{abort_events:?}"
    );
    assert!(
        abort_events.iter().any(|e| e == "run.checkpointing"),
        "{abort_events:?}"
    );

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "run.start",
        "params": { "run_id": "migrated-131" },
    }));
    let _ = collect_until(&mut engine, 4);
    let location = env
        .folder()
        .join("migrated-131.sqlite")
        .display()
        .to_string();
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "run.migrate",
        "params": { "run_id": "migrated-131", "location": location },
    }));
    let migrate_events = collect_until(&mut engine, 5);
    let _ = engine.finish();

    assert!(
        migrate_events.iter().any(|e| e == "run.migrating"),
        "{migrate_events:?}"
    );
    assert!(
        migrate_events.iter().any(|e| e == "run.checkpointing"),
        "{migrate_events:?}"
    );
}
