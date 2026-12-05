//! A power cut of Collie's executable on Linux (ADR 0060): its Goodfetch
//! home, which holds the per-major folder and the run folder in it, is
//! mounted through LazyFS; the engine is killed once `run.start` answered,
//! LazyFS drops every write that was never synced, and the home is mounted
//! again, as after a reboot. The run file then passes `integrity_check` and
//! holds what the start acknowledged, and a new engine takes the same Run ID
//! back as an existing Run (ADR 0002). Only the Release suite runs it, on
//! Linux x64 (`just lazyfs-test`); nextest's profiles leave it out elsewhere.

#![expect(
    clippy::disallowed_methods,
    reason = "a test's own statements, on no Shared path (ADR 0140)"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{LazyFs, TestEnv};
use rusqlite::Connection;
use serde_json::{Value, json};

use goodfetch_test_client::{Attached, Hello, hello};

use crate::COLLIE;

/// Covers: story:3-26
#[test]
fn a_run_acknowledged_before_a_power_cut_is_intact_and_taken_back_after_it() {
    let env = TestEnv::for_lazyfs();
    let home = LazyFs::mount(&env, env.home()).unwrap();
    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let start = json!({ "run_id": "cut", "tags": ["acknowledged"] });
    let started = engine.ask(1, "run.start", &start);

    engine.kill();
    home.clear_cache().unwrap();
    drop(home);
    let _home = LazyFs::mount(&env, env.home()).unwrap();

    let file = HomeLayout::of(env.home()).run_file("cut");
    let (integrity, run, tags) = {
        let connection = Connection::open(&file).unwrap();
        let integrity: String = connection
            .pragma_query_value(None, "integrity_check", |row| row.get(0))
            .unwrap();
        let run: (String, String) = connection
            .query_row("SELECT run_id, lifecycle FROM run", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        let tags: Vec<String> = connection
            .prepare("SELECT tag FROM tags ORDER BY position")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        (integrity, run, tags)
    };
    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let again = engine.ask(2, "run.start", &start);
    let _ = engine.finish();

    assert_eq!(
        (
            &started["result"]["started_as"],
            integrity.as_str(),
            (run.0.as_str(), run.1.as_str()),
            tags,
            &again["result"]["started_as"],
        ),
        (
            &json!("new"),
            "ok",
            ("cut", "running"),
            vec!["acknowledged".to_owned()],
            &json!("resumed"),
        ),
        "{again}"
    );
}

/// In `fast` durability a power cut may take the Run's acknowledged
/// commits, possibly all of them, but never damages its run file, which
/// passes `integrity_check` (ADR 0002).
///
/// Covers: story:3-27, setting:run_state.durability
#[test]
fn a_power_cut_in_fast_durability_leaves_a_run_file_that_passes_its_integrity_check() {
    let env = TestEnv::for_lazyfs();
    env.user_configuration("run_state.durability = \"fast\"\n");
    let home = LazyFs::mount(&env, env.home()).unwrap();
    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let started = engine.ask(
        1,
        "run.start",
        &json!({ "run_id": "fast", "tags": ["maybe"] }),
    );

    engine.kill();
    home.clear_cache().unwrap();
    drop(home);
    let _home = LazyFs::mount(&env, env.home()).unwrap();

    let file = HomeLayout::of(env.home()).run_file("fast");
    let integrity: String = Connection::open(&file)
        .unwrap()
        .pragma_query_value(None, "integrity_check", |row| row.get(0))
        .unwrap();
    assert_eq!(
        (&started["result"]["started_as"], integrity.as_str()),
        (&json!("new"), "ok")
    );
}

/// A person's answer to a consent wall, acknowledged before a power cut, is
/// still in the user configuration after it: the next engine reads the file
/// as written and finds the domain listed already (ADR 0002).
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test reads the user configuration back as a reboot would, outside any async worker"
)]
fn a_consent_domain_allowed_before_a_power_cut_is_still_allowed_after_it() {
    let env = TestEnv::for_lazyfs();
    let file = HomeLayout::of(env.home()).user_configuration();
    let home = LazyFs::mount(&env, env.home()).unwrap();
    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&from_the_cli());
    let _ = engine.next();
    let allowed = engine.ask(
        1,
        "needs_you.allow_consent_domain",
        &json!({ "domain": "walled.test" }),
    );
    let written = std::fs::read_to_string(&file).unwrap();

    engine.kill();
    home.clear_cache().unwrap();
    drop(home);
    let _home = LazyFs::mount(&env, env.home()).unwrap();

    let kept = std::fs::read_to_string(&file).unwrap();
    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&from_the_cli());
    let _ = engine.next();
    let again = engine.ask(
        2,
        "needs_you.allow_consent_domain",
        &json!({ "domain": "walled.test" }),
    );
    let _ = engine.finish();
    assert_eq!(
        (&allowed["result"]["added"], kept, &again["result"]["added"]),
        (&json!(true), written, &json!(false)),
        "{allowed} {again}"
    );
}

/// A Checkpoint acknowledged before a power cut is intact on disk and resumable
/// after it: its temporary SQLite backup was synced, renamed into place, and
/// its folder synced before `run.checkpoint` answered (ADR 0002, #4221).
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test verifies Checkpoint metadata and removes the live run folder on its own thread, outside any async worker"
)]
fn a_checkpoint_acknowledged_before_a_power_cut_is_intact_and_resumable_after_it() {
    let env = TestEnv::for_lazyfs();
    let checkpoint = env.home().join("checkpoints").join("cut.sqlite");
    let location = checkpoint.display().to_string();
    let home = LazyFs::mount(&env, env.home()).unwrap();
    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let started = engine.ask(
        1,
        "run.start",
        &json!({ "run_id": "checkpoint-cut", "tags": ["checkpointed"] }),
    );
    let checkpointed = engine.ask(
        2,
        "run.checkpoint",
        &json!({ "run_id": "checkpoint-cut", "location": location }),
    );
    let expected_size = checkpointed["result"]["size"]
        .as_u64()
        .unwrap_or_else(|| panic!("run.checkpoint failed: {checkpointed}"));

    engine.kill();
    home.clear_cache().unwrap();
    drop(home);
    let _home = LazyFs::mount(&env, env.home()).unwrap();

    let kept_size = std::fs::metadata(&checkpoint).unwrap().len();
    let (integrity, run_id, tags) = {
        let connection = Connection::open(&checkpoint).unwrap();
        let integrity: String = connection
            .pragma_query_value(None, "integrity_check", |row| row.get(0))
            .unwrap();
        let run_id: String = connection
            .query_row("SELECT run_id FROM run", [], |row| row.get(0))
            .unwrap();
        let tags: Vec<String> = connection
            .prepare("SELECT tag FROM tags ORDER BY position")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        (integrity, run_id, tags)
    };

    // Remove the live run folder so `run.resume` restores strictly from the
    // Checkpoint file that survived the power cut.
    let run_folder = HomeLayout::of(env.home()).run_folder("checkpoint-cut");
    if run_folder.exists() {
        std::fs::remove_dir_all(&run_folder).unwrap();
    }

    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let resumed = engine.ask(
        3,
        "run.resume",
        &json!({ "run_id": "checkpoint-cut", "checkpoint": location }),
    );
    let _ = engine.finish();

    assert_eq!(
        (
            &started["result"]["started_as"],
            kept_size,
            integrity.as_str(),
            run_id.as_str(),
            tags,
            &resumed["result"]["started_as"],
        ),
        (
            &json!("new"),
            expected_size,
            "ok",
            "checkpoint-cut",
            vec!["checkpointed".to_owned()],
            &json!("resumed"),
        ),
        "{checkpointed} {resumed}"
    );
}

/// An Audit log entry and its head file acknowledged before a power cut survive
/// `kill()` + `clear_cache()` on the real Collie binary: the head file bytes on
/// disk match what was acknowledged, and a restarted engine's `audit.verify`
/// reports the chain intact (ADR 0002, ADR 0016, #4221).
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test reads the Audit head file back across a remount, outside any async worker"
)]
fn an_audit_log_and_head_acknowledged_before_a_power_cut_verify_intact_after_it() {
    let env = TestEnv::for_lazyfs();
    let head_path = env.home().join(goodfetch_protocol::home::AUDIT_LOG_HEAD);
    let home = LazyFs::mount(&env, env.home()).unwrap();
    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let started = engine.ask(
        1,
        "run.start",
        &json!({
            "run_id": "audit-cut",
            "settings": { "egress": { "private_ranges": ["127.0.0.1/32"] } },
        }),
    );
    let written_head = std::fs::read_to_string(&head_path).unwrap_or_else(|error| {
        panic!("audit head missing after audited run.start ({started}): {error}")
    });

    engine.kill();
    home.clear_cache().unwrap();
    drop(home);
    let _home = LazyFs::mount(&env, env.home()).unwrap();

    let kept_head = std::fs::read_to_string(&head_path).unwrap();
    let mut engine = Attached::start(&env, COLLIE);
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let verified = engine.ask(2, "audit.verify", &json!({}));
    let _ = engine.finish();

    assert_eq!(
        (
            &started["result"]["started_as"],
            kept_head,
            &verified["result"]["intact"],
            &verified["result"]["entries"],
            &verified["result"]["first_broken"],
        ),
        (
            &json!("new"),
            written_head,
            &json!(true),
            &json!(1),
            &json!(null),
        ),
        "{started} {verified}"
    );
}

/// A `hello` from the CLI, a person's surface, which may answer a consent
/// wall.
fn from_the_cli() -> Value {
    Hello::needing(Product::Collie)
        .surface(Surface::Cli)
        .message()
}
