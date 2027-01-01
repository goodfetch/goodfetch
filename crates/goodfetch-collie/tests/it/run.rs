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

    // Store a download file in the Run's folder (`files/<sha256>`) and its `run_files` row.
    let layout = HomeLayout::of(env.home());
    let files_dir = layout.run_folder("dl-run").join("files");
    std::fs::create_dir_all(&files_dir).unwrap();
    let stored = files_dir.join(SHA256);
    std::fs::write(&stored, BYTES).unwrap();
    Connection::open(layout.run_file("dl-run"))
        .unwrap()
        .execute(
            "INSERT INTO run_files (position, kind, name, sha256, size) VALUES (1, 'download', 'report.csv', ?1, ?2)",
            rusqlite::params![SHA256, i64::try_from(BYTES.len()).unwrap()],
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

/// Registered `run-trace` contract over Collie's real executable (`#1048`):
/// 1. Committed `compat/run-trace/head/` archives read cleanly as Timelines
///    (preserving all step kinds, handles, decoded artifacts, gaps, and masking)
///    and newer-version refusal manifests fail with `format_version_unsupported`.
/// 2. Across real process restarts, `run.timeline`, `run.trace`, `trace.save_as`,
///    and `trace.stream` retain equivalent evidence and capture-time masking.
/// 3. Forcing a missing mask mapping (`DELETE FROM trace_mask_map`) after
///    restart fails closed before delivering any bytes or replacing a file.
///
/// Covers: `story:12-74`, `format:run-trace`, `operation:run.trace`, `operation:trace.save_as`, `operation:trace.stream`, `operation:run.timeline`
#[test]
fn registered_trace_contract_head_corpus_and_post_restart_missing_mask_map_fail_closed() {
    use std::io::Write as _;
    use std::time::Duration;

    use data_encoding::BASE64;
    use goodfetch_engine::run_trace::{
        ArchiveTimelineRead, TRACE_MANIFEST_FILE, TraceArchiveError, read_archive_manifest,
        read_archive_step_artifact, read_archive_timeline,
    };
    use goodfetch_protocol::run::RunId;
    use goodfetch_protocol::run_trace::{
        RUN_TRACE_FORMAT_VERSION, RunTimelineResult, TimelineKind, TraceGapReason,
        TraceMaskingStatus,
    };
    use goodfetch_test_support::{Canaries, SecretKind};

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");

    // 1. Committed `compat/run-trace/head/` archives read cleanly as Timelines.
    let head_zip = std::fs::read(repo_root.join("compat/run-trace/head/trace.zip"))
        .expect("compat/run-trace/head/trace.zip must exist");
    let head_manifest = read_archive_manifest(&head_zip).expect("head trace manifest must verify");
    assert_eq!(head_manifest.format_version, RUN_TRACE_FORMAT_VERSION);
    assert_eq!(
        head_manifest.masking.status,
        TraceMaskingStatus::CaptureMasked
    );
    let head_tl = read_archive_timeline(&head_zip, ArchiveTimelineRead::default())
        .expect("head trace archive must read as a Timeline");
    assert!(head_tl.ended);
    assert!(head_tl.no_trace.is_none());
    assert!(head_tl.steps.iter().any(|s| s.kind == TimelineKind::Action));
    assert!(head_tl.steps.iter().any(|s| s.kind == TimelineKind::Effect));
    assert!(head_tl.steps.iter().any(|s| s.kind == TimelineKind::Frame));
    assert!(
        head_tl
            .steps
            .iter()
            .any(|s| s.kind == TimelineKind::Network)
    );
    assert!(
        head_tl
            .steps
            .iter()
            .any(|s| s.kind == TimelineKind::Console)
    );
    assert!(
        head_tl
            .gaps
            .iter()
            .any(|g| g.reason == TraceGapReason::FramesEvicted),
        "head trace archive must retain declared gaps: {head_tl:?}"
    );
    let action_step = head_tl
        .steps
        .iter()
        .find(|s| s.kind == TimelineKind::Action)
        .expect("head trace has action step");
    let frame_handle = action_step.frame.as_ref().expect("action step has frame");
    let frame_art =
        read_archive_step_artifact(&head_zip, &frame_handle.handle_id, &frame_handle.digest)
            .expect("head frame artifact must verify")
            .expect("head frame artifact must exist");
    assert!(frame_art.1.starts_with(&[0xff, 0xd8]));
    let dom_handle = action_step
        .dom_snapshot
        .as_ref()
        .expect("action step has dom_snapshot");
    let dom_art = read_archive_step_artifact(&head_zip, &dom_handle.handle_id, &dom_handle.digest)
        .expect("head DOM artifact must verify")
        .expect("head DOM artifact must exist");
    assert!(String::from_utf8_lossy(&dom_art.1).contains("%api_token%"));

    let stopped_zip = std::fs::read(repo_root.join("compat/run-trace/head/stopped-trace.zip"))
        .expect("compat/run-trace/head/stopped-trace.zip must exist");
    let stopped_tl = read_archive_timeline(&stopped_zip, ArchiveTimelineRead::default())
        .expect("head stopped trace archive must read as a Timeline");
    assert_eq!(
        stopped_tl
            .no_trace
            .as_ref()
            .map(|mark| mark.reason.as_str()),
        Some("storage_critical")
    );
    assert_eq!(stopped_tl.steps.len(), 1);

    // 2. Generated newer-version refusal manifests fail with `format_version_unsupported`.
    for refusal_file in ["newer-major.json", "newer-preview.json"] {
        let case: Value = serde_json::from_slice(
            &std::fs::read(
                repo_root
                    .join("crates/goodfetch-protocol/generated/refusals/run-trace")
                    .join(refusal_file),
            )
            .expect("generated run-trace refusal fixture must exist"),
        )
        .unwrap();
        assert_eq!(case["format"], json!("run-trace"), "{case}");
        let found = case["found"].as_str().expect("refusal case has found");
        let refusal_manifest = serde_json::to_vec(&json!({
            "format_version": found,
            "future_unknown_field": true,
        }))
        .unwrap();
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file(TRACE_MANIFEST_FILE, opts).unwrap();
            zip.write_all(&refusal_manifest).unwrap();
            zip.finish().unwrap();
        }
        let err = read_archive_timeline(&buf.into_inner(), ArchiveTimelineRead::default())
            .expect_err("newer-version refusal archive must fail");
        assert!(
            matches!(err, TraceArchiveError::UnsupportedVersion { .. }),
            "{refusal_file}: expected UnsupportedVersion, got {err:?}"
        );
        let call_err = err.to_call_error(&RunId::parse("refusal-1048").unwrap(), None);
        assert_eq!(call_err.code(), "format_version_unsupported");
        assert_eq!(
            call_err.details().and_then(|d| d.get("format")),
            Some(&json!("run-trace"))
        );
    }

    // 3. Real COLLIE executable: record masked trace, restart, verify direct == saved == streamed.
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let canary = canaries.plant(SecretKind::RunDataKey).value().to_owned();
    env.user_configuration("run_state.key_reference = \"env:GF_COLLIE_TRACE_KEY\"\n");
    let run_id = "trace-contract-1048";
    let deadline = Duration::from_secs(30);

    let mut engine = Attached::start_with(&env, COLLIE, deadline, |command| {
        command.env("GF_COLLIE_TRACE_KEY", &canary);
    });
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let started = engine.ask(
        1,
        "run.start",
        &json!({ "run_id": run_id, "settings": { "trace": { "keep": "always" } } }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let opened = engine.ask(
        2,
        "effect.open",
        &json!({ "run_id": run_id, "key": format!("order-{canary}") }),
    );
    assert_eq!(opened["result"]["answer"], json!("perform"), "{opened}");
    let entry = opened["result"]["entry"].as_str().unwrap().to_owned();
    let closed = engine.ask(
        3,
        "effect.close",
        &json!({ "run_id": run_id, "entry": entry, "outcome": { "ended": "returned", "output": 1 } }),
    );
    assert_eq!(closed["result"]["judged"], json!("done"), "{closed}");
    let finished = engine.ask(4, "run.finish", &json!({ "run_id": run_id }));
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    let _ = engine.finish();

    // Restart #1: direct `run.timeline`, `run.trace`, `trace.save_as`, and `trace.stream`.
    let saved_path = env.folder().join("copied/run-trace.zip");
    let saved_str = saved_path.display().to_string();
    let mut engine = Attached::start_with(&env, COLLIE, deadline, |command| {
        command.env("GF_COLLIE_TRACE_KEY", &canary);
    });
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let direct_tl_msg = engine.ask(
        1,
        "run.timeline",
        &json!({ "run_id": run_id, "limit": 100 }),
    );
    assert!(direct_tl_msg.get("result").is_some(), "{direct_tl_msg}");
    let direct_tl: RunTimelineResult =
        serde_json::from_value(direct_tl_msg["result"].clone()).unwrap();
    assert!(!direct_tl.steps.is_empty(), "{direct_tl:?}");
    assert!(
        direct_tl.steps.iter().any(|step| {
            step.message
                .as_deref()
                .is_some_and(|m| m.contains("%run_state.key_reference%") && !m.contains(&canary))
        }),
        "Timeline step must retain masked placeholder without leaking canary: {direct_tl:?}"
    );

    let trace_msg = engine.ask(2, "run.trace", &json!({ "run_id": run_id }));
    let location = trace_msg["result"]["trace"]["location"]
        .as_str()
        .expect("run.trace must return a location")
        .to_owned();
    let saved_msg = engine.ask(
        3,
        "trace.save_as",
        &json!({ "run_id": run_id, "location": location, "path": saved_str }),
    );
    assert_eq!(saved_msg["result"]["written"], json!(true), "{saved_msg}");

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "trace.stream",
        "params": { "run_id": run_id, "location": location },
    }));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/credit",
        "params": { "id": 4, "credits": 64 },
    }));
    let mut streamed_bytes = Vec::new();
    let mut stream_chunks = 0_usize;
    let stream_reply = loop {
        let msg = engine.next().expect("engine closed during trace.stream");
        if msg.get("method").and_then(Value::as_str) == Some("$/chunk") {
            let chunk = BASE64
                .decode(msg["params"]["data"].as_str().unwrap().as_bytes())
                .unwrap();
            streamed_bytes.extend_from_slice(&chunk);
            stream_chunks += 1;
            continue;
        }
        if msg["id"] == json!(4) {
            break msg;
        }
    };
    assert!(stream_reply.get("result").is_some(), "{stream_reply}");
    assert!(stream_chunks >= 1);
    let _ = engine.finish();

    let saved_bytes = std::fs::read(&saved_path).unwrap();
    assert_eq!(saved_bytes, streamed_bytes);
    assert!(
        !saved_bytes
            .windows(canary.len())
            .any(|w| w == canary.as_bytes()),
        "archive must never contain raw Secret canary"
    );
    let archive_tl = read_archive_timeline(&saved_bytes, ArchiveTimelineRead::default())
        .expect("saved archive must read as a Timeline");
    assert_eq!(archive_tl, direct_tl);

    // 4. Force a missing mask mapping after restart: fail closed before delivering
    //    bytes or replacing an existing destination file.
    let run_db = HomeLayout::of(env.home()).run_file(run_id);
    let deleted = Connection::open(&run_db)
        .unwrap()
        .execute("DELETE FROM trace_mask_map", [])
        .unwrap();
    assert!(deleted >= 1, "expected rows in trace_mask_map");

    let sentinel_dir = env.folder().join("sentinel-1048");
    std::fs::create_dir_all(&sentinel_dir).unwrap();
    let sentinel_path = sentinel_dir.join("existing.zip");
    let sentinel_bytes = b"existing-file-must-not-be-replaced";
    std::fs::write(&sentinel_path, sentinel_bytes).unwrap();
    let sentinel_str = sentinel_path.display().to_string();

    let mut engine = Attached::start_with(&env, COLLIE, deadline, |command| {
        command.env("GF_COLLIE_TRACE_KEY", &canary);
    });
    engine.send(&hello(Product::Collie));
    let _ = engine.next();

    let tl_fail = engine.ask(
        1,
        "run.timeline",
        &json!({ "run_id": run_id, "limit": 100 }),
    );
    assert_eq!(
        tl_fail["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "{tl_fail}"
    );
    let tr_fail = engine.ask(2, "run.trace", &json!({ "run_id": run_id }));
    assert_eq!(
        tr_fail["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "{tr_fail}"
    );
    let save_fail = engine.ask(
        3,
        "trace.save_as",
        &json!({ "run_id": run_id, "location": location, "path": sentinel_str }),
    );
    assert_eq!(
        save_fail["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "{save_fail}"
    );

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "trace.stream",
        "params": { "run_id": run_id, "location": location },
    }));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/credit",
        "params": { "id": 4, "credits": 64 },
    }));
    let mut fail_chunks = 0_usize;
    let stream_fail = loop {
        let msg = engine
            .next()
            .expect("engine closed during fail-closed trace.stream");
        if msg.get("method").and_then(Value::as_str) == Some("$/chunk") {
            fail_chunks += 1;
            continue;
        }
        if msg["id"] == json!(4) {
            break msg;
        }
    };
    let _ = engine.finish();

    assert_eq!(
        stream_fail["error"]["data"]["code"],
        json!("run_state_unavailable"),
        "{stream_fail}"
    );
    assert_eq!(
        fail_chunks, 0,
        "must deliver zero chunks on fail-closed error"
    );
    assert_eq!(
        std::fs::read(&sentinel_path).unwrap(),
        sentinel_bytes,
        "existing destination file must remain untouched"
    );
    let hidden: Vec<String> = std::fs::read_dir(&sentinel_dir)
        .unwrap()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with('.').then_some(name)
        })
        .collect();
    assert!(
        hidden.is_empty(),
        "must leave zero .partial files: {hidden:?}"
    );
}
