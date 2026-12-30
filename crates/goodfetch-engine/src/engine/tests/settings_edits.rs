//! A person's settings writes through the engine's public interface over
//! the in-memory network (spec #592's Seam 1, the Kennel as the Client;
//! ADR 0031): `config.policy_write` with the digest `config.policy_read`
//! gave writes the Operator policy atomically, every other byte kept, and
//! records the values before and after in the Audit log; with a digest the
//! file no longer has, as after a hand edit, it answers `policy_conflict`
//! and writes nothing. `config.user_write` writes a user-level value that
//! `config.explain` then shows, and is refused where an Operator policy
//! locks the key. `config.explain` marks the keys user configuration may
//! hold and those fixed for a Run's life. Every such write, the "Needs you"
//! answers' included, holds the lock beside the Operator policy from its
//! read to its rename, so a write in flight elsewhere keeps its change.
#![expect(
    clippy::disallowed_methods,
    reason = "the tests write and read the Goodfetch home's settings files themselves"
)]

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::home::{OPERATOR_POLICY_FILE, USER_CONFIGURATION_FILE};
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Value, json};

use super::consent_walls::{audit_entries, unrecordable};
use super::run::call;
use super::{
    Client, attached_on, attached_on_runtime, cancel, dependencies, engine_with, per_major,
};
use crate::audit::settings_journal::{
    SETTINGS_JOURNAL_FILE as JOURNAL_FILE, SETTINGS_LOCK_FILE as LOCK_FILE,
};
use crate::engine::Dependencies;
use crate::home::Home;
use crate::tasks::BlockingPolicy;

const POLICY: &str =
    "# Kept by the platform team.\nversion = \"0.1\"\n\n[cap.timeout]\nrun = 900000\n";

/// The per-major folder's `file`.
fn file(env: &TestEnv, file: &str) -> std::path::PathBuf {
    per_major(env).join(file)
}

/// Writes `text` as `name` of the test home's per-major folder.
fn write(env: &TestEnv, name: &str, text: &str) {
    std::fs::create_dir_all(per_major(env)).unwrap();
    std::fs::write(file(env, name), text).unwrap();
}

/// A flag `config.explain` leaves out when it is off.
fn flag(value: &Value) -> bool {
    value.as_bool().unwrap_or(false)
}

/// Says hello as `surface` on an engine of `product`.
async fn opened(client: &mut Client, surface: &str, product: &str) {
    client
        .send(&[json!({
            "jsonrpc": "2.0", "id": 0, "method": "hello",
            "params": { "protocol_version": "0.1", "surface": surface, "needs": product, "product_version": "1.4.0" },
        })])
        .await;
    client.next().await.unwrap();
}

/// The Audit log's entries of `kind`, each its details.
fn recorded(env: &TestEnv, kind: &str) -> Vec<Value> {
    audit_entries(env)
        .into_iter()
        .filter(|entry| entry["kind"] == kind)
        .map(|entry| entry["details"].clone())
        .collect()
}

/// Reads the policy, writes a lock and a cap against the digest read, and
/// reads it again; answers the three replies.
async fn read_write_read(mut client: Client, edit: impl FnOnce()) -> [Value; 3] {
    opened(&mut client, "kennel", "collie").await;
    let read = call(&mut client, 1, "config.policy_read", json!({})).await;
    edit();
    let written = call(
        &mut client,
        2,
        "config.policy_write",
        json!({
            "digest": read["result"]["digest"],
            "changes": [
                { "table": "lock", "key": "timeout.navigation", "value": 10_000 },
                { "table": "cap", "key": "timeout.run", "value": 600_000 },
            ],
        }),
    )
    .await;
    let again = call(&mut client, 3, "config.policy_read", json!({})).await;
    [read, written, again]
}

/// A write against the digest read is made in one write, every other byte
/// of the file kept, and the Audit log receives each key's values before
/// and after; the policy read again has the written digest and entries.
///
/// Covers: `story:12-96`, `operation:config.policy_read`, `operation:config.policy_write`
#[test]
fn a_policy_write_with_the_digest_read_writes_atomically_with_a_diff_in_the_audit_log() {
    let env = TestEnv::new();
    write(&env, OPERATOR_POLICY_FILE, POLICY);

    let [read, written, again] = attached_on(&engine_with(Product::Collie, None), &env, |client| {
        read_write_read(client, || {})
    });

    let digest = written["result"]["digest"].clone();
    let diff = json!([
        { "table": "lock", "key": "timeout.navigation", "before": null, "after": 10_000 },
        { "table": "cap", "key": "timeout.run", "before": 900_000, "after": 600_000 },
    ]);
    assert_eq!(
        (
            &read["result"]["entries"],
            &written["result"]["diff"],
            std::fs::read_to_string(file(&env, OPERATOR_POLICY_FILE)).unwrap(),
            recorded(&env, "operator_policy_written"),
            &again["result"]["digest"],
            &again["result"]["entries"],
        ),
        (
            &json!([{ "table": "cap", "key": "timeout.run", "value": 900_000 }]),
            &diff,
            "# Kept by the platform team.\nversion = \"0.1\"\n\n[cap.timeout]\nrun = 600000\n\n[lock.timeout]\nnavigation = 10000\n".to_owned(),
            vec![json!({
                "digest_before": read["result"]["digest"],
                "digest_after": digest,
                "diff": diff,
            })],
            &digest,
            &json!([
                { "table": "lock", "key": "timeout.navigation", "value": 10_000 },
                { "table": "cap", "key": "timeout.run", "value": 600_000 },
            ]),
        )
    );
}

/// A write against a digest the file no longer has, after a hand edit since
/// the read, answers `policy_conflict`, whose `fix` says to read the policy
/// again, and writes nothing: the hand edit stays, and the Audit log
/// records no write.
///
/// Covers: `story:12-96`, `operation:config.policy_write`, `error:policy_conflict`
#[test]
fn a_policy_write_with_a_stale_digest_is_a_policy_conflict_and_changes_nothing() {
    let env = TestEnv::new();
    write(&env, OPERATOR_POLICY_FILE, POLICY);
    let hand_edit = "version = \"0.1\"\n\n[cap.timeout]\nrun = 300000\n";

    let [read, written, _] = attached_on(&engine_with(Product::Collie, None), &env, |client| {
        read_write_read(client, || write(&env, OPERATOR_POLICY_FILE, hand_edit))
    });

    assert_eq!(
        (
            &written["error"]["data"]["code"],
            &written["error"]["data"]["digest"],
            written["error"]["data"]["fix"]
                .as_str()
                .unwrap()
                .contains("config.policy_read"),
            std::fs::read_to_string(file(&env, OPERATOR_POLICY_FILE)).unwrap(),
            recorded(&env, "operator_policy_written"),
        ),
        (
            &json!("policy_conflict"),
            &read["result"]["digest"],
            true,
            hand_edit.to_owned(),
            Vec::<Value>::new(),
        )
    );
}

/// The same write sent again against the digest first read, as a Client
/// resends an idempotent write after its Connection dropped before the
/// reply came, answers as written: its changes hold in the file, which it
/// leaves as it is, so the person is not told nothing was written, and the
/// Audit log records the one write that was made.
///
/// Covers: `story:12-96`, `operation:config.policy_write`
#[test]
fn a_policy_write_sent_again_after_it_was_made_answers_as_written() {
    let env = TestEnv::new();
    write(&env, OPERATOR_POLICY_FILE, POLICY);

    let [first, again] = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let read = call(&mut client, 1, "config.policy_read", json!({})).await;
            let params = json!({
                "digest": read["result"]["digest"],
                "changes": [{ "table": "cap", "key": "timeout.run", "value": 600_000 }],
            });
            let first = call(&mut client, 2, "config.policy_write", params.clone()).await;
            let again = call(&mut client, 3, "config.policy_write", params).await;
            [first, again]
        },
    );

    let written = std::fs::read_to_string(file(&env, OPERATOR_POLICY_FILE)).unwrap();
    assert_eq!(
        (
            &again["result"]["digest"],
            &again["result"]["diff"],
            &again["result"]["confirmation"],
            recorded(&env, "operator_policy_written").len(),
            written.contains("run = 600000"),
        ),
        (
            &first["result"]["digest"],
            &json!([]),
            &json!("confirmed"),
            1,
            true
        ),
        "{again}"
    );
}

/// Equal contents alone cannot prove authorship or establish confirmation:
/// an external hand edit with identical entries refuses a stale
/// `config.policy_write` with `policy_conflict` and records no Audit event
/// (#4942).
///
/// Covers: `operation:config.policy_write`, `error:policy_conflict`
#[test]
fn stale_policy_retry_refuses_equal_external_hand_edit() {
    let hand_env = TestEnv::new();
    write(&hand_env, OPERATOR_POLICY_FILE, POLICY);
    let hand_policy_path = file(&hand_env, OPERATOR_POLICY_FILE);
    let equal_hand_edit = POLICY.replace("run = 900000", "run = 600000");

    let (hand_read, hand_retry) = attached_on(
        &engine_with(Product::Collie, None),
        &hand_env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let read = call(&mut client, 1, "config.policy_read", json!({})).await;
            std::fs::write(&hand_policy_path, &equal_hand_edit).unwrap();
            let retry = call(
                &mut client,
                2,
                "config.policy_write",
                json!({
                    "digest": read["result"]["digest"],
                    "changes": [{ "table": "cap", "key": "timeout.run", "value": 600_000 }],
                }),
            )
            .await;
            (read, retry)
        },
    );

    assert_eq!(
        (
            &hand_retry["error"]["data"]["code"],
            &hand_retry["error"]["data"]["digest"],
            recorded(&hand_env, "operator_policy_written").len(),
        ),
        (&json!("policy_conflict"), &hand_read["result"]["digest"], 0),
        "{hand_retry}"
    );
}

/// An unconfirmed prior `config.policy_write` refuses confirmation while Audit
/// storage is down, refuses another surface's stale retry with
/// `policy_conflict`, and once storage recovers recovers the original
/// publication once with accurate attribution so the original surface's stale
/// retry succeeds with an unchanged diff (#4942).
///
/// Covers: `operation:config.policy_write`, `error:policy_conflict`, `error:settings_audit_unconfirmed`
#[test]
fn stale_policy_retry_refuses_unresolved_evidence_until_recovered() {
    let env = TestEnv::new();
    let home = env.home().to_path_buf();
    write(&env, OPERATOR_POLICY_FILE, POLICY);

    let (orig_digest, first_unconfirmed, same_actor_still_down, params) = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let read = call(&mut client, 1, "config.policy_read", json!({})).await;
            let orig_digest = read["result"]["digest"].clone();
            unrecordable(&home);
            let params = json!({
                "digest": orig_digest,
                "changes": [{ "table": "cap", "key": "timeout.run", "value": 600_000 }],
            });
            let first = call(&mut client, 2, "config.policy_write", params.clone()).await;
            let retry = call(&mut client, 3, "config.policy_write", params.clone()).await;
            (orig_digest, first, retry, params)
        },
    );

    let applied_digest = first_unconfirmed["error"]["data"]["digest"].clone();
    assert_eq!(
        (
            &first_unconfirmed["error"]["data"]["code"],
            &first_unconfirmed["error"]["data"]["applied"],
            &same_actor_still_down["error"]["data"]["code"],
            &same_actor_still_down["error"]["data"]["applied"],
            &same_actor_still_down["error"]["data"]["digest"],
        ),
        (
            &json!("settings_audit_unconfirmed"),
            &json!(true),
            &json!("settings_audit_unconfirmed"),
            &json!(true),
            &applied_digest,
        ),
        "first={first_unconfirmed} retry={same_actor_still_down}"
    );

    let retry_as = |surface: &'static str, body: Value| {
        attached_on(
            &engine_with(Product::Collie, None),
            &env,
            move |mut client| async move {
                opened(&mut client, surface, "collie").await;
                call(&mut client, 1, "config.policy_write", body).await
            },
        )
    };

    // Another surface retrying while Audit is down gets `policy_conflict`.
    let other_while_down = retry_as("cli", params.clone());
    assert_eq!(
        other_while_down["error"]["data"]["code"],
        json!("policy_conflict"),
        "{other_while_down}"
    );

    // Restore Audit storage: another surface recovers the original `kennel`
    // entry once but still receives `policy_conflict`.
    std::fs::remove_dir_all(Home::new(env.home().to_path_buf()).audit_log()).unwrap();
    let other_after_restore = retry_as("cli", params.clone());
    assert_eq!(
        other_after_restore["error"]["data"]["code"],
        json!("policy_conflict"),
        "{other_after_restore}"
    );

    // Original surface retrying on a fresh engine start gets Confirmed with
    // current digest and unchanged diff, without another write or Audit event.
    let same_after_restore = retry_as(
        "kennel",
        json!({
            "digest": orig_digest,
            "changes": [{ "table": "cap", "key": "timeout.run", "value": 600_000 }],
        }),
    );
    assert_eq!(
        (
            &same_after_restore["error"],
            &same_after_restore["result"]["digest"],
            &same_after_restore["result"]["diff"],
            &same_after_restore["result"]["confirmation"],
        ),
        (
            &Value::Null,
            &applied_digest,
            &json!([]),
            &json!("confirmed")
        ),
        "{same_after_restore}"
    );

    let entries = audit_entries(&env);
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0]["kind"], json!("operator_policy_written"));
    assert_eq!(entries[0]["surface"], json!("kennel"));
}

/// A differing stale `config.policy_write` returns `policy_conflict` and leaves
/// the winning file, Audit event count, and redacted protected diff intact
/// across a fresh start, while `config.user_write` keeps its own rules (#4942).
///
/// Covers: `operation:config.policy_write`, `operation:config.user_write`, `error:policy_conflict`
#[test]
fn differing_stale_policy_write_returns_policy_conflict_and_preserves_winning_protected_diff() {
    let env = TestEnv::new();
    write(&env, OPERATOR_POLICY_FILE, POLICY);
    let secret_cookie = "session=top-secret-policy-cookie-4942";

    let (read, winner, stale_conflict) = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let read = call(&mut client, 1, "config.policy_read", json!({})).await;
            let winner = call(
                &mut client,
                2,
                "config.policy_write",
                json!({
                    "digest": read["result"]["digest"],
                    "changes": [
                        { "table": "cap", "key": "timeout.run", "value": 600_000 },
                        {
                            "table": "settings",
                            "key": "session.source",
                            "value": {
                                "kind": "cookie_header",
                                "header": secret_cookie,
                                "domain": "example.com",
                            },
                        },
                    ],
                }),
            )
            .await;
            let stale_conflict = call(
                &mut client,
                3,
                "config.policy_write",
                json!({
                    "digest": read["result"]["digest"],
                    "changes": [{ "table": "cap", "key": "timeout.run", "value": 300_000 }],
                }),
            )
            .await;
            (read, winner, stale_conflict)
        },
    );

    assert_eq!(winner["error"], Value::Null, "{winner}");
    assert_eq!(
        (
            &stale_conflict["error"]["data"]["code"],
            &stale_conflict["error"]["data"]["digest"],
            &stale_conflict["error"]["data"]["current"],
        ),
        (
            &json!("policy_conflict"),
            &read["result"]["digest"],
            &winner["result"]["digest"],
        ),
        "{stale_conflict}"
    );

    // Fresh engine start: winning file, winning protected policy Audit event
    // plus its `session_source_domains_widened` Audit event, and unaffected
    // `config.user_write` rules.
    let (re_read, exported, user_written) = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let re_read = call(&mut client, 1, "config.policy_read", json!({})).await;
            let exported = call(&mut client, 2, "audit.export", json!({})).await;
            let user_written = call(
                &mut client,
                3,
                "config.user_write",
                json!({ "changes": [{ "key": "timeout.navigation", "value": 45_000 }] }),
            )
            .await;
            (re_read, exported, user_written)
        },
    );

    assert_eq!(re_read["result"]["digest"], winner["result"]["digest"]);
    assert_eq!(user_written["error"], Value::Null, "{user_written}");
    assert!(
        !exported.to_string().contains(secret_cookie),
        "Audit export must redact policy cookie_header: {exported}"
    );
    let entries = exported["result"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{exported}");
    assert_eq!(entries[0]["kind"], json!("operator_policy_written"));
    assert_eq!(entries[0]["details"]["diff"], winner["result"]["diff"]);
    assert_eq!(entries[1]["kind"], json!("session_source_domains_widened"));
    assert_eq!(entries[1]["details"]["layer"], json!("operator_policy"));
    assert_eq!(entries[1]["details"]["source"], json!("cookie_header"));
    assert_eq!(entries[1]["details"]["added"], json!(["example.com"]));
    let file_text = std::fs::read_to_string(file(&env, OPERATOR_POLICY_FILE)).unwrap();
    assert!(file_text.contains("run = 600000"), "{file_text}");
    assert!(!file_text.contains("run = 300000"), "{file_text}");
}

/// A user-level value written from the Kennel takes effect: `config.explain`
/// shows it set by user configuration, and the Audit log records it; a
/// value an Operator policy locks is refused with `setting_locked` and
/// writes nothing.
///
/// Covers: `story:12-95`, `operation:config.user_write`, `error:setting_locked`
#[test]
fn a_user_level_value_written_takes_effect_and_a_locked_one_is_refused() {
    let env = TestEnv::new();
    write(
        &env,
        OPERATOR_POLICY_FILE,
        "version = \"0.1\"\n\n[lock.timeout]\nrun = 600000\n",
    );

    let (written, locked, explained) = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let user_write =
                |key: &str, value: Value| json!({ "changes": [{ "key": key, "value": value }] });
            let written = call(
                &mut client,
                1,
                "config.user_write",
                user_write("timeout.navigation", json!(45_000)),
            )
            .await;
            let locked = call(
                &mut client,
                2,
                "config.user_write",
                user_write("timeout.run", json!(60_000)),
            )
            .await;
            let explained = call(
                &mut client,
                3,
                "config.explain",
                json!({ "keys": ["timeout.navigation", "timeout.run"] }),
            )
            .await;
            (written, locked, explained)
        },
    );

    let shown: Vec<Value> = explained["result"]["settings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|setting| {
            json!([
                setting["key"],
                setting["value"],
                setting["layer"],
                flag(&setting["user_settable"])
            ])
        })
        .collect();
    assert_eq!(
        (
            &written["result"]["diff"],
            &locked["error"]["data"]["code"],
            shown,
            std::fs::read_to_string(file(&env, USER_CONFIGURATION_FILE)).unwrap(),
            recorded(&env, "user_configuration_written").len(),
        ),
        (
            &json!([{ "key": "timeout.navigation", "before": null, "after": 45_000 }]),
            &json!("setting_locked"),
            vec![
                json!(["timeout.navigation", 45_000, "user_configuration", true]),
                json!(["timeout.run", 600_000, "operator_policy", false]),
            ],
            "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 45000\n".to_owned(),
            1,
        )
    );
}

/// `config.explain` marks a key only an Operator policy may set as no
/// user-level value, and a crawl's scope as fixed for a Run's life.
///
/// Covers: `story:12-95`, `operation:config.explain`
#[test]
fn config_explain_marks_the_keys_user_configuration_may_hold_and_those_fixed_for_a_run() {
    let env = TestEnv::new();

    let explained = attached_on(
        &engine_with(Product::Foxhound, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "foxhound").await;
            call(
            &mut client,
            1,
            "config.explain",
            json!({ "keys": ["crawl.scope.strategy", "egress.no_private_endpoints", "timeout.run"] }),
        )
        .await
        },
    );

    let marks: Vec<Value> = explained["result"]["settings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|setting| {
            json!([
                setting["key"],
                flag(&setting["user_settable"]),
                flag(&setting["fixed_for_run"])
            ])
        })
        .collect();
    assert_eq!(
        marks,
        vec![
            json!(["crawl.scope.strategy", true, true]),
            json!(["egress.no_private_endpoints", false, false]),
            json!(["timeout.run", true, false]),
        ]
    );
}

/// The person's entries are refused to an SDK, which acts for a program.
///
/// Covers: `operation:config.policy_write`, `error:person_required`
#[test]
fn a_policy_write_from_an_sdk_is_refused() {
    let env = TestEnv::new();

    let written = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "sdk_typescript", "collie").await;
            call(
                &mut client,
                1,
                "config.policy_write",
                json!({ "digest": "sha256:0000000000000000", "changes": [] }),
            )
            .await
        },
    );

    assert_eq!(
        (
            &written["error"]["data"]["code"],
            file(&env, OPERATOR_POLICY_FILE).exists()
        ),
        (&json!("person_required"), false)
    );
}

/// A write with no changes against a policy that is not there still writes
/// the file its answer's digest names, so the next write against that digest
/// is not stale.
///
/// Covers: `operation:config.policy_write`
#[test]
fn a_policy_write_with_no_changes_writes_the_file_its_digest_names() {
    let env = TestEnv::new();

    let [emptied, next] = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let read = call(&mut client, 1, "config.policy_read", json!({})).await;
            let emptied = call(
                &mut client,
                2,
                "config.policy_write",
                json!({ "digest": read["result"]["digest"], "changes": [] }),
            )
            .await;
            let next = call(
                &mut client,
                3,
                "config.policy_write",
                json!({
                    "digest": emptied["result"]["digest"],
                    "changes": [{ "table": "cap", "key": "timeout.run", "value": 600_000 }],
                }),
            )
            .await;
            [emptied, next]
        },
    );

    assert_eq!(
        (
            emptied["error"].clone(),
            next["error"].clone(),
            file(&env, OPERATOR_POLICY_FILE).exists()
        ),
        (Value::Null, Value::Null, true),
        "{emptied} {next}"
    );
}

/// A user-level value the Audit log cannot record is written all the same,
/// and the write answers typed `settings_audit_unconfirmed` (`applied: true`)
/// rather than claiming confirmation; once storage recovers, restarting twice
/// recovers exactly one original Audit entry without rewriting the file (#4941).
///
/// Covers: `operation:config.user_write`, `error:settings_audit_unconfirmed`
#[test]
fn a_write_the_audit_log_cannot_record_is_made_and_says_so() {
    let env = TestEnv::new();
    let home = env.home().to_path_buf();

    let written = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            unrecordable(&home);
            call(
                &mut client,
                1,
                "config.user_write",
                json!({ "changes": [{ "key": "timeout.navigation", "value": 45_000 }] }),
            )
            .await
        },
    );

    assert_eq!(
        (
            &written["error"]["data"]["code"],
            &written["error"]["data"]["applied"],
            &written["error"]["data"]["layer"],
            &written["error"]["data"]["diff"],
            std::fs::read_to_string(file(&env, USER_CONFIGURATION_FILE))
                .unwrap()
                .contains("navigation = 45000"),
        ),
        (
            &json!("settings_audit_unconfirmed"),
            &json!(true),
            &json!("user_configuration"),
            &json!([{ "key": "timeout.navigation", "before": null, "after": 45_000 }]),
            true,
        ),
        "{written}"
    );

    // Restore Audit storage, restart twice, and verify exactly one original
    // Audit entry is recovered without duplicating or touching the file.
    std::fs::remove_dir_all(Home::new(env.home().to_path_buf()).audit_log()).unwrap();
    let exported_first = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            call(&mut client, 1, "audit.export", json!({})).await
        },
    );
    let exported_second = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "cli", "collie").await;
            call(&mut client, 1, "audit.export", json!({})).await
        },
    );

    let first_entries = exported_first["result"]["entries"].as_array().unwrap();
    let second_entries = exported_second["result"]["entries"].as_array().unwrap();
    assert_eq!(first_entries.len(), 1, "{exported_first}");
    assert_eq!(second_entries.len(), 1, "{exported_second}");
    assert_eq!(
        first_entries[0]["kind"],
        json!("user_configuration_written")
    );
    assert_eq!(first_entries[0]["surface"], json!("kennel"));
    assert_eq!(
        first_entries[0]["details"],
        json!({ "diff": [{ "key": "timeout.navigation", "before": null, "after": 45_000 }] })
    );
    assert_eq!(first_entries[0]["hash"], second_entries[0]["hash"]);
}

/// If recoverable Audit attribution proof cannot be saved before replacement,
/// both `config.user_write` and `config.policy_write` refuse BEFORE touching
/// the settings file with `file_write_failed` (`replaced: false`) (#4941).
///
/// Covers: `operation:config.policy_write`, `operation:config.user_write`, `error:file_write_failed`
#[test]
fn settings_edit_refuses_before_replacement_when_recovery_proof_is_unavailable() {
    let env = TestEnv::new();
    write(&env, OPERATOR_POLICY_FILE, POLICY);
    // Obstruct the durable recovery journal path with a directory.
    std::fs::create_dir_all(file(&env, JOURNAL_FILE)).unwrap();

    let (policy_failed, user_failed) = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let read = call(&mut client, 1, "config.policy_read", json!({})).await;
            let policy_failed = call(
                &mut client,
                2,
                "config.policy_write",
                json!({
                    "digest": read["result"]["digest"],
                    "changes": [{ "table": "cap", "key": "timeout.run", "value": 600_000 }],
                }),
            )
            .await;
            let user_failed = call(
                &mut client,
                3,
                "config.user_write",
                json!({ "changes": [{ "key": "timeout.navigation", "value": 45_000 }] }),
            )
            .await;
            (policy_failed, user_failed)
        },
    );

    assert_eq!(
        policy_failed["error"]["data"]["code"],
        json!("file_write_failed"),
        "{policy_failed}"
    );
    assert_eq!(
        policy_failed["error"]["data"]["reason"],
        json!("is_a_directory"),
        "{policy_failed}"
    );
    #[cfg(unix)]
    assert_eq!(
        policy_failed["error"]["data"]["os_code"],
        json!("EISDIR"),
        "{policy_failed}"
    );
    assert!(
        !policy_failed["error"]["data"]["replaced"]
            .as_bool()
            .unwrap_or(false),
        "{policy_failed}"
    );
    assert_eq!(
        user_failed["error"]["data"]["code"],
        json!("file_write_failed"),
        "{user_failed}"
    );
    assert!(
        !user_failed["error"]["data"]["replaced"]
            .as_bool()
            .unwrap_or(false),
        "{user_failed}"
    );
    assert_eq!(
        std::fs::read_to_string(file(&env, OPERATOR_POLICY_FILE)).unwrap(),
        POLICY
    );
    assert!(!file(&env, USER_CONFIGURATION_FILE).exists());
    assert_eq!(audit_entries(&env), Vec::<Value>::new());
}

/// A settings edit cancelled before replacement answers `call_cancelled` and
/// leaves the settings file and Audit log untouched (#4941).
///
/// Covers: `operation:config.user_write`, `error:call_cancelled`
#[test]
fn a_cancelled_settings_edit_before_replacement_writes_nothing() {
    let env = TestEnv::new();

    let reply = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            client
                .send(&[
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "config.user_write",
                        "params": { "changes": [{ "key": "timeout.navigation", "value": 45_000 }] },
                    }),
                    cancel(1),
                ])
                .await;
            client.next().await.unwrap()
        },
    );

    assert_eq!(
        (
            &reply["error"]["data"]["code"],
            &reply["error"]["data"]["by"],
        ),
        (&json!("call_cancelled"), &json!("client")),
        "{reply}"
    );
    assert!(!file(&env, USER_CONFIGURATION_FILE).exists());
    assert_eq!(audit_entries(&env), Vec::<Value>::new());
}

/// Cancelling a settings edit *after* file replacement (while Audit recording
/// is blocked on SQLite under `BlockingPolicy::Threads`) settles cooperatively
/// as `settings_audit_unconfirmed` (`applied: true`) instead of `call_cancelled`,
/// preserves the effective file, and recovers exactly one original Audit entry
/// on restart (#4941).
///
/// Covers: `operation:config.user_write`, `error:settings_audit_unconfirmed`, `operation:audit.export`, `operation:audit.verify`
#[test]
fn a_cancelled_settings_edit_after_replacement_returns_audit_unconfirmed_and_recovers_once() {
    let env = TestEnv::new();
    let home = env.home().to_path_buf();
    let user_path = file(&env, USER_CONFIGURATION_FILE);
    let runtime = goodfetch_test_support::real_time_runtime();
    let threads_deps = |env: &TestEnv| Dependencies {
        blocking: BlockingPolicy::Threads,
        ..dependencies(env)
    };

    // Prime the Audit SQLite store so an external `BEGIN IMMEDIATE` holds the
    // write lock cleanly while the second write's `record_intent` waits on it.
    let primed = attached_on_runtime(
        &runtime,
        &engine_with(Product::Collie, None),
        || threads_deps(&env),
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            call(
                &mut client,
                1,
                "config.user_write",
                json!({ "changes": [{ "key": "timeout.run", "value": 120_000 }] }),
            )
            .await
        },
    );
    assert_eq!(primed["error"], Value::Null, "{primed}");

    let reply = attached_on_runtime(
        &runtime,
        &engine_with(Product::Collie, None),
        || threads_deps(&env),
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let audit_db = Home::new(home).audit_log();
            let blocker = rusqlite::Connection::open(&audit_db).unwrap();
            blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();

            client
                .send(&[json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "config.user_write",
                    "params": { "changes": [{ "key": "timeout.navigation", "value": 77_000 }] },
                })])
                .await;

            // Wait until the blocking thread finishes replacing the settings
            // file and releases the settings lock into `record_intent`.
            let mut replaced = false;
            for _ in 0..400 {
                if std::fs::read_to_string(&user_path)
                    .is_ok_and(|text| text.contains("navigation = 77000"))
                {
                    replaced = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(
                replaced,
                "expected settings file replacement to complete before cancellation"
            );

            client.send(&[cancel(2)]).await;
            let reply = tokio::time::timeout(Duration::from_secs(5), client.next())
                .await
                .expect("settled post-replacement cancel must answer promptly")
                .unwrap();
            blocker.execute_batch("ROLLBACK;").unwrap();
            drop(blocker);
            reply
        },
    );

    assert_eq!(
        (
            &reply["error"]["data"]["code"],
            &reply["error"]["data"]["applied"],
            &reply["error"]["data"]["layer"],
            &reply["error"]["data"]["diff"],
        ),
        (
            &json!("settings_audit_unconfirmed"),
            &json!(true),
            &json!("user_configuration"),
            &json!([{ "key": "timeout.navigation", "before": null, "after": 77_000 }]),
        ),
        "{reply}"
    );
    assert!(
        std::fs::read_to_string(file(&env, USER_CONFIGURATION_FILE))
            .unwrap()
            .contains("navigation = 77000")
    );

    // Restart twice under `BlockingPolicy::Threads` and verify single
    // idempotent Audit recovery and an intact chain.
    let (exported_one, verified_one) = attached_on_runtime(
        &runtime,
        &engine_with(Product::Collie, None),
        || threads_deps(&env),
        |mut client| async move {
            opened(&mut client, "cli", "collie").await;
            let exported = call(&mut client, 1, "audit.export", json!({})).await;
            let verified = call(&mut client, 2, "audit.verify", json!({})).await;
            (exported, verified)
        },
    );
    let exported_two = attached_on_runtime(
        &runtime,
        &engine_with(Product::Collie, None),
        || threads_deps(&env),
        |mut client| async move {
            opened(&mut client, "cli", "collie").await;
            call(&mut client, 1, "audit.export", json!({})).await
        },
    );

    let entries_one = exported_one["result"]["entries"].as_array().unwrap();
    let entries_two = exported_two["result"]["entries"].as_array().unwrap();
    assert_eq!(entries_one.len(), 2, "{exported_one}");
    assert_eq!(entries_two.len(), 2, "{exported_two}");
    assert_eq!(entries_one[1]["surface"], json!("kennel"));
    assert_eq!(
        entries_one[1]["details"]["diff"][0]["key"],
        json!("timeout.navigation")
    );
    assert_eq!(entries_one[1]["hash"], entries_two[1]["hash"]);
    assert_eq!(
        verified_one["result"],
        json!({ "intact": true, "entries": 2 })
    );
}

/// Historical `confirmed_policies` entries never authorize a stale retry once
/// a later engine publication superseded them: both a revert + external hand
/// edit, an unconfirmed `D2 -> D1` pending write, and a non-`policy_write`
/// Operator policy edit refuse stale retries with `policy_conflict` (#4942).
///
/// Covers: `operation:config.policy_write`, `error:policy_conflict`
#[test]
fn stale_policy_retry_refuses_superseded_history_and_unconfirmed_pending_writes() {
    // Scenario 1: kennel publishes D0 -> D1 (confirmed), cli reverts D1 -> D0
    // (confirmed), external hand edit rewrites D0 -> D1; kennel retries D0 -> D1.
    let revert_env = TestEnv::new();
    write(&revert_env, OPERATOR_POLICY_FILE, POLICY);
    let revert_policy_path = file(&revert_env, OPERATOR_POLICY_FILE);

    let (d0, d1_text) = attached_on(
        &engine_with(Product::Collie, None),
        &revert_env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let read = call(&mut client, 1, "config.policy_read", json!({})).await;
            let d0 = read["result"]["digest"].clone();
            let first = call(
                &mut client,
                2,
                "config.policy_write",
                json!({
                    "digest": d0,
                    "changes": [{ "table": "cap", "key": "timeout.run", "value": 600_000 }],
                }),
            )
            .await;
            assert_eq!(first["error"], Value::Null, "{first}");
            (d0, std::fs::read_to_string(&revert_policy_path).unwrap())
        },
    );
    let reverted = attached_on(
        &engine_with(Product::Collie, None),
        &revert_env,
        |mut client| async move {
            opened(&mut client, "cli", "collie").await;
            let read = call(&mut client, 1, "config.policy_read", json!({})).await;
            call(
                &mut client,
                2,
                "config.policy_write",
                json!({
                    "digest": read["result"]["digest"],
                    "changes": [{ "table": "cap", "key": "timeout.run", "value": 900_000 }],
                }),
            )
            .await
        },
    );
    assert_eq!(reverted["error"], Value::Null, "{reverted}");
    std::fs::write(file(&revert_env, OPERATOR_POLICY_FILE), &d1_text).unwrap();
    let revert_retry = attached_on(
        &engine_with(Product::Collie, None),
        &revert_env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            call(
                &mut client,
                1,
                "config.policy_write",
                json!({
                    "digest": d0,
                    "changes": [{ "table": "cap", "key": "timeout.run", "value": 600_000 }],
                }),
            )
            .await
        },
    );
    assert_eq!(
        revert_retry["error"]["data"]["code"],
        json!("policy_conflict"),
        "{revert_retry}"
    );
    assert_eq!(recorded(&revert_env, "operator_policy_written").len(), 2);

    // Scenario 2: kennel publishes D0 -> D1 (confirmed), cli publishes D1 -> D2
    // (confirmed), then cli publishes D2 -> D1 while Audit is down; kennel
    // retries stale D0 -> D1 while Audit is still down.
    let pending_env = TestEnv::new();
    let pending_home = pending_env.home().to_path_buf();
    write(&pending_env, OPERATOR_POLICY_FILE, POLICY);
    let d0 = attached_on(
        &engine_with(Product::Collie, None),
        &pending_env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let read = call(&mut client, 1, "config.policy_read", json!({})).await;
            let d0 = read["result"]["digest"].clone();
            let w1 = call(
                &mut client,
                2,
                "config.policy_write",
                json!({
                    "digest": d0,
                    "changes": [{ "table": "cap", "key": "timeout.run", "value": 600_000 }],
                }),
            )
            .await;
            assert_eq!(w1["error"], Value::Null, "{w1}");
            d0
        },
    );
    let d2 = attached_on(
        &engine_with(Product::Collie, None),
        &pending_env,
        |mut client| async move {
            opened(&mut client, "cli", "collie").await;
            let read = call(&mut client, 1, "config.policy_read", json!({})).await;
            let w2 = call(
                &mut client,
                2,
                "config.policy_write",
                json!({
                    "digest": read["result"]["digest"],
                    "changes": [{ "table": "cap", "key": "timeout.run", "value": 300_000 }],
                }),
            )
            .await;
            assert_eq!(w2["error"], Value::Null, "{w2}");
            w2["result"]["digest"].clone()
        },
    );
    std::fs::remove_file(Home::new(pending_home.clone()).audit_log()).unwrap();
    unrecordable(&pending_home);
    let unconfirmed = attached_on(
        &engine_with(Product::Collie, None),
        &pending_env,
        |mut client| async move {
            opened(&mut client, "cli", "collie").await;
            call(
                &mut client,
                1,
                "config.policy_write",
                json!({
                    "digest": d2,
                    "changes": [{ "table": "cap", "key": "timeout.run", "value": 600_000 }],
                }),
            )
            .await
        },
    );
    assert_eq!(
        unconfirmed["error"]["data"]["code"],
        json!("settings_audit_unconfirmed"),
        "{unconfirmed}"
    );
    let stale_while_other_pending = attached_on(
        &engine_with(Product::Collie, None),
        &pending_env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            call(
                &mut client,
                1,
                "config.policy_write",
                json!({
                    "digest": d0,
                    "changes": [{ "table": "cap", "key": "timeout.run", "value": 600_000 }],
                }),
            )
            .await
        },
    );
    assert_eq!(
        stale_while_other_pending["error"]["data"]["code"],
        json!("policy_conflict"),
        "{stale_while_other_pending}"
    );

    // Scenario 3: non-`config.policy_write` Operator policy edit (`needs_you`)
    // supersedes prior `confirmed_policy` so hand-reverting to D1 refuses retry.
    let other_op_env = TestEnv::new();
    write(&other_op_env, OPERATOR_POLICY_FILE, POLICY);
    let other_policy_path = file(&other_op_env, OPERATOR_POLICY_FILE);
    let (d0, d1_text) = attached_on(
        &engine_with(Product::Collie, None),
        &other_op_env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let read = call(&mut client, 1, "config.policy_read", json!({})).await;
            let d0 = read["result"]["digest"].clone();
            let w1 = call(
                &mut client,
                2,
                "config.policy_write",
                json!({
                    "digest": d0,
                    "changes": [{ "table": "cap", "key": "timeout.run", "value": 600_000 }],
                }),
            )
            .await;
            assert_eq!(w1["error"], Value::Null, "{w1}");
            let d1_text = std::fs::read_to_string(&other_policy_path).unwrap();
            let denied = call(
                &mut client,
                3,
                "needs_you.deny_wall_domain",
                json!({ "domain": "superseded.test", "reason": "operator policy update" }),
            )
            .await;
            assert_eq!(denied["error"], Value::Null, "{denied}");
            (d0, d1_text)
        },
    );
    std::fs::write(file(&other_op_env, OPERATOR_POLICY_FILE), &d1_text).unwrap();
    let after_non_policy_write = attached_on(
        &engine_with(Product::Collie, None),
        &other_op_env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            call(
                &mut client,
                1,
                "config.policy_write",
                json!({
                    "digest": d0,
                    "changes": [{ "table": "cap", "key": "timeout.run", "value": 600_000 }],
                }),
            )
            .await
        },
    );
    assert_eq!(
        after_non_policy_write["error"]["data"]["code"],
        json!("policy_conflict"),
        "{after_non_policy_write}"
    );
}

/// Deleting and recreating `settings-audit-journal.json` while `audit-log.sqlite`
/// persists under the same fixed clock never regenerates a colliding
/// `idempotency_key` that silently drops the new settings edit (#4941).
///
/// Covers: `operation:config.user_write`, `operation:audit.export`
#[test]
fn recreated_settings_journal_under_fixed_clock_does_not_collide_with_prior_idempotent_entries() {
    let env = TestEnv::new();
    let journal_path = file(&env, JOURNAL_FILE);

    let first = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            call(
                &mut client,
                1,
                "config.user_write",
                json!({ "changes": [{ "key": "timeout.navigation", "value": 45_000 }] }),
            )
            .await
        },
    );
    assert_eq!(first["error"], Value::Null, "{first}");
    assert_eq!(audit_entries(&env).len(), 1);

    // Delete the journal while preserving `audit-log.sqlite`, then run another
    // edit in the same process under the exact same fixed test clock.
    std::fs::remove_file(&journal_path).unwrap();

    let (second, exported) = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let second = call(
                &mut client,
                1,
                "config.user_write",
                json!({ "changes": [{ "key": "timeout.run", "value": 90_000 }] }),
            )
            .await;
            let exported = call(&mut client, 2, "audit.export", json!({})).await;
            (second, exported)
        },
    );
    assert_eq!(second["error"], Value::Null, "{second}");
    assert_eq!(exported["error"], Value::Null, "{exported}");

    let entries = exported["result"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert_eq!(
        entries[1]["details"]["diff"][0]["key"],
        json!("timeout.run")
    );
    assert_eq!(entries[1]["details"]["diff"][0]["after"], json!(90_000));
}

/// Failure after SQLite append before acknowledgement (head-file write failure)
/// reports `settings_audit_unconfirmed`, and once the head file is writable
/// again, restarting twice recovers/repairs the head file with exactly one
/// Audit entry and an intact chain (#4941).
///
/// Covers: `operation:config.user_write`, `error:settings_audit_unconfirmed`, `operation:audit.verify`
#[test]
fn failure_after_audit_append_before_ack_recovers_single_entry_without_duplication() {
    let env = TestEnv::new();
    let home = env.home().to_path_buf();
    // Allow audit-log.sqlite to commit, but obstruct audit-log-head.json so
    // confirmation fails after append before acknowledgement.
    std::fs::create_dir_all(Home::new(home.clone()).audit_log_head()).unwrap();

    let written = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            call(
                &mut client,
                1,
                "config.user_write",
                json!({ "changes": [{ "key": "timeout.navigation", "value": 33_000 }] }),
            )
            .await
        },
    );

    assert_eq!(
        written["error"]["data"]["code"],
        json!("settings_audit_unconfirmed"),
        "{written}"
    );
    assert_eq!(written["error"]["data"]["applied"], json!(true));
    assert_eq!(audit_entries(&env).len(), 1);

    // Clear the head-file obstruction and restart twice.
    std::fs::remove_dir_all(Home::new(home).audit_log_head()).unwrap();
    let (verified_one, exported_one) = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let verified = call(&mut client, 1, "audit.verify", json!({})).await;
            let exported = call(&mut client, 2, "audit.export", json!({})).await;
            (verified, exported)
        },
    );
    let verified_two = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            call(&mut client, 1, "audit.verify", json!({})).await
        },
    );

    assert_eq!(
        verified_one["result"],
        json!({ "intact": true, "entries": 1 })
    );
    assert_eq!(
        verified_two["result"],
        json!({ "intact": true, "entries": 1 })
    );
    assert_eq!(
        exported_one["result"]["entries"].as_array().unwrap().len(),
        1
    );
}

/// Recovering an unconfirmed edit after another writer interleaves preserves
/// the later writer's file change, attributes each entry to its original
/// surface and actor, and redacts sensitive `session.source` `cookie_header`
/// values in diffs, recovery journal, and Audit export (#4941).
///
/// Covers: `operation:config.user_write`, `error:settings_audit_unconfirmed`, `operation:audit.export`
#[test]
fn interleaved_writer_and_restart_preserve_original_attribution_and_redact_sensitive_diff() {
    let env = TestEnv::new();
    let home = env.home().to_path_buf();
    let secret_cookie = "session=super-secret-cookie-value-4941";

    // Writer A (surface: kennel) sets a sensitive cookie_header while Audit is down.
    let first = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            unrecordable(&home);
            call(
                &mut client,
                1,
                "config.user_write",
                json!({
                    "changes": [{
                        "key": "session.source",
                        "value": {
                            "kind": "cookie_header",
                            "header": secret_cookie,
                            "domain": "example.com",
                        },
                    }],
                }),
            )
            .await
        },
    );

    assert_eq!(
        first["error"]["data"]["code"],
        json!("settings_audit_unconfirmed"),
        "{first}"
    );
    assert!(
        !first.to_string().contains(secret_cookie),
        "unconfirmed error must redact raw cookie_header: {first}"
    );
    let journal_text = std::fs::read_to_string(file(&env, JOURNAL_FILE)).unwrap();
    assert!(
        !journal_text.contains(secret_cookie),
        "recovery journal must never persist raw cookie_header: {journal_text}"
    );

    // Restore Audit storage, then Writer B (surface: cli) edits another key.
    std::fs::remove_dir_all(Home::new(env.home().to_path_buf()).audit_log()).unwrap();
    let second = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "cli", "collie").await;
            call(
                &mut client,
                1,
                "config.user_write",
                json!({ "changes": [{ "key": "timeout.run", "value": 90_000 }] }),
            )
            .await
        },
    );

    assert_eq!(second["error"], Value::Null, "{second}");
    assert_eq!(second["result"]["confirmation"], json!("confirmed"));

    // Restart again and inspect the file + Audit export.
    let exported = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            call(&mut client, 1, "audit.export", json!({})).await
        },
    );

    let file_text = std::fs::read_to_string(file(&env, USER_CONFIGURATION_FILE)).unwrap();
    assert!(
        file_text.contains("run = 90000"),
        "later writer edit must not be overwritten: {file_text}"
    );
    assert!(
        file_text.contains("cookie_header"),
        "earlier writer edit must remain effective: {file_text}"
    );
    assert!(
        !exported.to_string().contains(secret_cookie),
        "Audit export must never disclose raw cookie_header: {exported}"
    );
    let entries = exported["result"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{exported}");
    assert_eq!(entries[0]["surface"], json!("kennel"));
    assert_eq!(
        entries[0]["details"]["diff"][0]["after"]["header"],
        json!("[REDACTED]")
    );
    assert_eq!(entries[1]["surface"], json!("cli"));
    assert_eq!(
        entries[1]["details"]["diff"][0]["key"],
        json!("timeout.run")
    );
}

/// Two user-level writes sent together, so the engine works them at once,
/// both land and are both recorded: the first does not hold the lock beside
/// the Operator policy while its entry waits for the Audit log's writer, so
/// the second, under the Simulation's inline blocking policy on its one
/// thread, does not wait on that lock for ever.
///
/// Covers: `operation:config.user_write`
#[test]
fn two_settings_writes_at_once_both_land_and_are_both_recorded() {
    let env = TestEnv::new();

    let replies = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let user_write = |id: i64, key: &str, value: Value| {
                json!({
                    "jsonrpc": "2.0", "id": id, "method": "config.user_write",
                    "params": { "changes": [{ "key": key, "value": value }] },
                })
            };
            client
                .send(&[
                    user_write(1, "timeout.navigation", json!(45_000)),
                    user_write(2, "timeout.run", json!(60_000)),
                ])
                .await;
            let mut replies = Vec::new();
            while replies.len() < 2 {
                let message = client.next().await.unwrap();
                if message.get("id").is_some() {
                    replies.push(message);
                }
            }
            replies
        },
    );

    let written = std::fs::read_to_string(file(&env, USER_CONFIGURATION_FILE)).unwrap();
    assert_eq!(
        (
            replies
                .iter()
                .map(|reply| reply["error"].clone())
                .collect::<Vec<_>>(),
            values_at(
                &written,
                &["settings.timeout.navigation", "settings.timeout.run"]
            ),
            recorded(&env, "user_configuration_written").len(),
        ),
        (
            vec![Value::Null, Value::Null],
            vec![json!(45_000), json!(60_000)],
            2,
        ),
        "{replies:?}"
    );
}

/// `config.user_write` of `audit.retention` is seen by the Audit log's next
/// daily pass: the engine's write refreshes its snapshot of the machine's
/// settings, so that pass prunes the entries recorded before it, the
/// write's own included (ADR 0140).
///
/// Covers: `operation:config.user_write`, `setting:audit.retention`
#[test]
fn a_retention_written_by_the_engine_is_seen_by_the_next_daily_prune() {
    let env = TestEnv::new();

    attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let user_write = async |client: &mut Client, id: i64, key: &str, value: Value| {
                let written = call(
                    client,
                    id,
                    "config.user_write",
                    json!({ "changes": [{ "key": key, "value": value }] }),
                )
                .await;
                assert!(written.get("result").is_some(), "{written}");
            };
            user_write(&mut client, 1, "timeout.navigation", json!(45_000)).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            user_write(&mut client, 2, "audit.retention", json!(1_000)).await;
            tokio::time::sleep(Duration::from_hours(24)).await;
        },
    );

    assert_eq!(
        audit_entries(&env)
            .iter()
            .map(|entry| entry["kind"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>(),
        ["audit_log_anchor", "audit_log_pruned"]
    );
}

/// How long the other writer holds the lock waiting for the answer under
/// test, at most.
const HELD: Duration = Duration::from_millis(300);

/// User configuration with one value of its own.
const CONFIGURATION: &str = "version = \"0.1\"\n\n[settings]\ntimeout.navigation = 20000\n";

/// Another writer of the machine's settings files, as another engine of the
/// major writes them: it holds the lock beside the Operator policy from its
/// read of a file to its write of it.
struct OtherWriter {
    answered: mpsc::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

impl OtherWriter {
    /// Takes the lock, reads the file at `path`, and answers once it holds
    /// both; it then waits for [`Self::answered`] or [`HELD`], writes what it
    /// read with `from` replaced by `to`, and lets the lock go.
    fn holding(path: PathBuf, from: &'static str, to: &'static str) -> Self {
        let (held, holds) = mpsc::channel();
        let (answered, waits) = mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let lock = std::fs::File::create(path.with_file_name(LOCK_FILE)).unwrap();
            lock.lock().unwrap();
            let read = std::fs::read_to_string(&path).unwrap();
            held.send(()).unwrap();
            let _ = waits.recv_timeout(HELD);
            std::fs::write(&path, read.replace(from, to)).unwrap();
            drop(lock);
        });
        holds.recv().unwrap();
        Self { answered, thread }
    }

    /// Tells it the answer under test replied, then waits for its write.
    fn answered(self) {
        let _ = self.answered.send(());
        self.thread.join().unwrap();
    }
}

/// The values at each of `paths`, dotted, of the settings file `text`, as
/// JSON.
fn values_at(text: &str, paths: &[&str]) -> Vec<Value> {
    fn json_of(value: &toml_edit::Value) -> Value {
        match value {
            toml_edit::Value::Integer(integer) => json!(integer.value()),
            toml_edit::Value::String(text) => json!(text.value()),
            toml_edit::Value::Array(array) => array.iter().map(json_of).collect(),
            other => panic!("no such value in these tests: {other}"),
        }
    }
    let document: toml_edit::DocumentMut = text.parse().unwrap();
    paths
        .iter()
        .map(|path| {
            path.split('.')
                .try_fold(document.as_item(), |item, key| item.get(key))
                .and_then(toml_edit::Item::as_value)
                .map_or(Value::Null, json_of)
        })
        .collect()
}

/// A person's settings write, made while another writer holds the lock
/// beside the Operator policy between its read and its write of the same
/// file, waits for that write and keeps it: both changes land.
#[rstest]
/// Covers: `operation:needs_you.deny_wall_domain`
#[case::a_wall_domain_denied(
    OPERATOR_POLICY_FILE,
    POLICY,
    ("run = 900000", "run = 600000"),
    "needs_you.deny_wall_domain",
    json!({ "domain": "walled.test", "reason": "The site's owner objected." }),
    ["cap.timeout.run", "settings.wall.denied_domains"],
    [json!(600_000), json!(["walled.test"])],
)]
/// Covers: `operation:needs_you.allow_consent_domain`
#[case::a_consent_domain_allowed(
    USER_CONFIGURATION_FILE,
    CONFIGURATION,
    ("= 20000", "= 30000"),
    "needs_you.allow_consent_domain",
    json!({ "domain": "example.com" }),
    ["settings.timeout.navigation", "settings.consent.domains"],
    [json!(30_000), json!(["example.com"])],
)]
/// Covers: `operation:config.user_write`
#[case::a_user_level_value_written(
    USER_CONFIGURATION_FILE,
    CONFIGURATION,
    ("= 20000", "= 30000"),
    "config.user_write",
    json!({ "changes": [{ "key": "timeout.run", "value": 60_000 }] }),
    ["settings.timeout.navigation", "settings.timeout.run"],
    [json!(30_000), json!(60_000)],
)]
fn a_settings_write_waits_for_a_write_in_flight_and_both_land(
    #[case] name: &str,
    #[case] text: &str,
    #[case] other_change: (&'static str, &'static str),
    #[case] method: &'static str,
    #[case] params: Value,
    #[case] paths: [&str; 2],
    #[case] expected: [Value; 2],
) {
    let env = TestEnv::new();
    write(&env, name, text);
    let path = file(&env, name);

    let answer = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            // Held from here, so a slow start cannot spend the hold before
            // the call: with the lock broken, the call's write then ends
            // first, and the other writer's overwrites it.
            let other = OtherWriter::holding(path, other_change.0, other_change.1);
            let answer = call(&mut client, 1, method, params).await;
            other.answered();
            answer
        },
    );

    let written = std::fs::read_to_string(file(&env, name)).unwrap();
    assert_eq!(
        (answer["error"].clone(), values_at(&written, &paths)),
        (Value::Null, expected.to_vec()),
        "{written}"
    );
}

/// Writing `plugins.<name>.settings` through `config.policy_write` or
/// `config.user_write` validates the values against an installed Plugin's
/// `settings_schema` and refuses invalid values with `setting_invalid` naming
/// the key without modifying the file (ADR 0033, issue 861).
///
/// Covers: `operation:config.policy_write`, `operation:config.user_write`, `error:setting_invalid`
#[test]
fn config_writes_validate_installed_plugin_settings_against_schema() {
    let env = TestEnv::new();
    let bundle = env.home().join("plugins").join("kettle").join("1.0.0");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(
        bundle.join("goodfetch-plugin.json"),
        json!({
            "manifest_version": "0.1",
            "name": "kettle",
            "version": "1.0.0",
            "kinds": ["extract"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "kettle",
            "network_level": "none",
            "settings_schema": {
                "type": "object",
                "properties": {
                    "retries": { "type": "integer", "minimum": 1, "maximum": 5 },
                    "api_key": { "type": "string", "secret": true },
                },
                "additionalProperties": false,
            },
        })
        .to_string(),
    )
    .unwrap();

    let (policy_refused, user_refused, user_valid) = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;
            let read = call(&mut client, 1, "config.policy_read", json!({})).await;
            let policy_refused = call(
                &mut client,
                2,
                "config.policy_write",
                json!({
                    "digest": read["result"]["digest"],
                    "changes": [{
                        "table": "settings",
                        "key": "plugins.kettle.settings",
                        "value": { "retries": 99 },
                    }],
                }),
            )
            .await;
            let user_refused = call(
                &mut client,
                3,
                "config.user_write",
                json!({
                    "changes": [{
                        "key": "plugins.kettle.settings",
                        "value": { "api_key": "plaintext-not-a-secret-ref" },
                    }],
                }),
            )
            .await;
            let user_valid = call(
                &mut client,
                4,
                "config.user_write",
                json!({
                    "changes": [{
                        "key": "plugins.kettle.settings",
                        "value": { "retries": 3, "api_key": "env:KETTLE_KEY" },
                    }],
                }),
            )
            .await;
            (policy_refused, user_refused, user_valid)
        },
    );

    assert_eq!(
        policy_refused["error"]["data"]["code"],
        json!("setting_invalid"),
        "{policy_refused}"
    );
    assert_eq!(
        policy_refused["error"]["data"]["key"],
        json!("plugins.kettle.settings.retries"),
        "{policy_refused}"
    );
    assert!(!file(&env, OPERATOR_POLICY_FILE).exists());

    assert_eq!(
        user_refused["error"]["data"]["code"],
        json!("setting_invalid"),
        "{user_refused}"
    );
    assert_eq!(
        user_refused["error"]["data"]["key"],
        json!("plugins.kettle.settings.api_key"),
        "{user_refused}"
    );
    assert_eq!(user_valid["error"], Value::Null, "{user_valid}");
}

/// `config.policy_read` + `config.policy_write` and `config.user_write` preserve
/// `clear = [...]` entries when given `value: null`, distinguish explicit `null`
/// (`before_cleared` / `after_cleared`) from absent/removed entries in
/// `SettingDiff` and Audit logs, and support explicit removal via `remove: true`.
#[test]
fn policy_and_user_writes_preserve_clear_and_distinguish_cleared_from_removed_in_diff() {
    let env = TestEnv::new();
    write(
        &env,
        OPERATOR_POLICY_FILE,
        "version = \"0.1\"\nclear = [\"saved_identity.max_unused_age\"]\n",
    );

    let (
        policy_read_1,
        policy_roundtrip,
        policy_removed,
        user_cleared,
        explained_cleared,
        user_removed,
        explained_default,
        invalid_remove,
    ) = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            opened(&mut client, "kennel", "collie").await;

            // 1. Reading a `clear`ed policy entry and writing `{ value: null }` back
            //    keeps `clear` intact (no-op diff, does not revert to 30-day default).
            let policy_read_1 = call(&mut client, 1, "config.policy_read", json!({})).await;
            let policy_roundtrip = call(
                &mut client,
                2,
                "config.policy_write",
                json!({
                    "digest": policy_read_1["result"]["digest"],
                    "changes": [{
                        "table": "settings",
                        "key": "saved_identity.max_unused_age",
                        "value": null,
                    }],
                }),
            )
            .await;

            // 2. Removing the cleared entry via `remove: true` emits `before_cleared: true`.
            let policy_removed = call(
                &mut client,
                3,
                "config.policy_write",
                json!({
                    "digest": policy_roundtrip["result"]["digest"],
                    "changes": [{
                        "table": "settings",
                        "key": "saved_identity.max_unused_age",
                        "remove": true,
                    }],
                }),
            )
            .await;

            // 3. `config.user_write` with `{ value: null }` sets `clear` and emits `after_cleared: true`.
            let user_cleared = call(
                &mut client,
                4,
                "config.user_write",
                json!({
                    "changes": [{
                        "key": "saved_identity.max_unused_age",
                        "value": null,
                    }],
                }),
            )
            .await;
            let explained_cleared = call(
                &mut client,
                5,
                "config.explain",
                json!({ "keys": ["saved_identity.max_unused_age"] }),
            )
            .await;

            // 4. `config.user_write` with `{ remove: true }` removes `clear`, emits
            //    `before_cleared: true`, and reverts effective value to the 30-day default.
            let user_removed = call(
                &mut client,
                6,
                "config.user_write",
                json!({
                    "changes": [{
                        "key": "saved_identity.max_unused_age",
                        "remove": true,
                    }],
                }),
            )
            .await;
            let explained_default = call(
                &mut client,
                7,
                "config.explain",
                json!({ "keys": ["saved_identity.max_unused_age"] }),
            )
            .await;

            // 5. `remove: true` paired with a non-null `value` is rejected as InvalidParams.
            let invalid_remove = call(
                &mut client,
                8,
                "config.user_write",
                json!({
                    "changes": [{
                        "key": "saved_identity.max_unused_age",
                        "value": 60_000,
                        "remove": true,
                    }],
                }),
            )
            .await;

            (
                policy_read_1,
                policy_roundtrip,
                policy_removed,
                user_cleared,
                explained_cleared,
                user_removed,
                explained_default,
                invalid_remove,
            )
        },
    );

    assert_eq!(
        policy_read_1["result"]["entries"],
        json!([{
            "table": "settings",
            "key": "saved_identity.max_unused_age",
            "value": null,
        }]),
        "{policy_read_1}"
    );
    assert_eq!(policy_roundtrip["error"], Value::Null, "{policy_roundtrip}");
    assert_eq!(
        policy_roundtrip["result"]["diff"],
        json!([]),
        "{policy_roundtrip}"
    );

    assert_eq!(policy_removed["error"], Value::Null, "{policy_removed}");
    assert_eq!(
        policy_removed["result"]["diff"],
        json!([{
            "table": "settings",
            "key": "saved_identity.max_unused_age",
            "before": null,
            "after": null,
            "before_cleared": true,
        }]),
        "{policy_removed}"
    );

    assert_eq!(user_cleared["error"], Value::Null, "{user_cleared}");
    assert_eq!(
        user_cleared["result"]["diff"],
        json!([{
            "key": "saved_identity.max_unused_age",
            "before": null,
            "after": null,
            "after_cleared": true,
        }]),
        "{user_cleared}"
    );
    assert_eq!(
        explained_cleared["result"]["settings"][0]["value"],
        Value::Null,
        "{explained_cleared}"
    );
    assert_eq!(
        explained_cleared["result"]["settings"][0]["layer"],
        json!("user_configuration"),
        "{explained_cleared}"
    );

    assert_eq!(user_removed["error"], Value::Null, "{user_removed}");
    assert_eq!(
        user_removed["result"]["diff"],
        json!([{
            "key": "saved_identity.max_unused_age",
            "before": null,
            "after": null,
            "before_cleared": true,
        }]),
        "{user_removed}"
    );
    assert_eq!(
        explained_default["result"]["settings"][0]["layer"],
        json!("default"),
        "{explained_default}"
    );
    assert_eq!(
        explained_default["result"]["settings"][0]["value"],
        json!(goodfetch_protocol::page::identity::DEFAULT_MAX_UNUSED_AGE_MS),
        "{explained_default}"
    );

    assert_eq!(
        invalid_remove["error"]["code"],
        json!(-32602),
        "{invalid_remove}"
    );
}
