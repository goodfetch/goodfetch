//! A crawl's Session pools per Label, and a blocked pool Session retired
//! and replaced (spec #579's `session_pools`; ADRs 0021, 0088 and 0093),
//! on Foxhound's executable against the Proving ground and Chrome for
//! Testing: on the browser tier each handler's page opens in the browser
//! context of the pool Session that serves it, so a Label that sets
//! `session.source` keeps its cookies apart from the Run's pool, which the
//! Labels that set none share; a Block cause retires its Session, whose
//! replacement is a new Session with a context of its own (the Session
//! ownership and proxy limit conformance cases, the Session pool's half).
//! A Challenge's move to the browser tier is `escalation`'s.

use std::time::Duration;

use goodfetch_protocol::home::RUN_TRACE_CDP_COMMANDS;
use goodfetch_test_client::Attached;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, ProvingGround, TestEnv, browser_cache, chrome_for_testing_debugged,
};
use serde_json::{Value, json};

use crate::frontier::{Inside, crawl_declaring};
use crate::{attached_with, cli_engine, send_progress_poll};

/// The Proving ground's seed.
const SEED: u64 = 773;

/// The host of the `access` family's corpus pages.
const HOST: &str = "access.test";

/// An engine whose pages launch Chrome for Testing from the test's cache.
fn engine(env: &TestEnv) -> Attached {
    let cache = browser_cache(env).expect("Playwright's Chrome for Testing is installed");
    attached_with(env, Some(Duration::from_secs(60)), |command| {
        command.env(BROWSERS_PATH_VARIABLE, &cache);
    })
}

/// The settings of a crawl that reaches every host of `proving_ground`,
/// on `tier`, with one Session in each pool at a time.
fn settings(proving_ground: &ProvingGround, tier: &str) -> Value {
    let resolve: serde_json::Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), json!([address])))
        .collect();
    json!({
        "network": { "resolve": resolve },
        // The egress relay judges a mapping's answers as any other.
        "egress": { "private_ranges": resolve.keys().collect::<Vec<_>>() },
        "fetch": { "tier": tier },
        "session": { "pool": { "max_size": 1 } },
    })
}

/// A seed of `label` at `path` of the corpus.
fn seed(proving_ground: &ProvingGround, path: &str, label: &str) -> Value {
    json!({ "url": proving_ground.url(HOST, path), "label": label })
}

/// One handler request as the handler saw it: its Label, the pool Session
/// that served it, its tier, and the cookies its page held after the
/// handler set its own.
#[derive(Debug, PartialEq)]
struct Served {
    label: String,
    session: String,
    tier: Value,
    cookies: Value,
}

/// The handler: on a browser page it sets the cookie `set` names for the
/// request's Label, if any, and reads the page's cookies; it answers no
/// Record.
fn handler<'a>(
    seen: &'a mut Vec<Served>,
    set: &'a dyn Fn(&str, usize) -> Option<String>,
) -> impl FnMut(&mut Inside<'_>, &Value) -> Value + 'a {
    move |inside, handle| {
        let label = handle["crawl_request"]["label"]
            .as_str()
            .unwrap()
            .to_owned();
        let cookies = if handle["tier"] == "browser" {
            let read = inside.call(
                "page.evaluate",
                &json!({
                    "page_id": handle["page_id"],
                    "function": "(set) => { if (set) document.cookie = set; return document.cookie; }",
                    "arg": set(&label, seen.len()),
                }),
            );
            read["result"]["value"].clone()
        } else {
            Value::Null
        };
        seen.push(Served {
            label,
            session: handle["session"]["id"].as_str().unwrap().to_owned(),
            tier: handle["tier"].clone(),
            cookies,
        });
        json!({ "result": {} })
    }
}

fn served(label: &str, session: &str, tier: &str, cookies: &str) -> Served {
    Served {
        label: label.to_owned(),
        session: session.to_owned(),
        tier: json!(tier),
        cookies: json!(cookies),
    }
}

/// A Label that sets `session.source` (here `null`, a fresh Session
/// whatever the Run's) draws from a pool of its own: the cookie its page
/// set is in its own Session only, while the two Labels that set none
/// share the Run's pool and its cookies.
///
/// Covers: `story:5-136`, `setting:session.source`
#[test]
fn a_label_with_a_session_source_keeps_its_cookies_in_its_own_pool_and_labels_without_one_share_the_runs()
 {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let set = |label: &str, served: usize| (served < 2).then(|| format!("who={label}"));

    let mut seen = Vec::new();
    let finished = crawl_declaring(
        &mut engine,
        "label-pools",
        &[
            seed(&proving_ground, "/corpus/article?n=1", "account"),
            seed(&proving_ground, "/corpus/article?n=2", "public"),
            seed(&proving_ground, "/corpus/article?n=3", "account"),
            seed(&proving_ground, "/corpus/article?n=4", "other"),
        ],
        &json!({
            "account": { "settings": { "session": { "source": null } } },
            "public": {},
            "other": {},
        }),
        &settings(&proving_ground, "browser"),
        &mut handler(&mut seen, &set),
    );
    assert!(engine.finished());

    assert_eq!(
        (seen, &finished["result"]["lifecycle"]),
        (
            vec![
                served("account", "account.session-1", "browser", "who=account"),
                served("public", "session-1", "browser", "who=public"),
                served("account", "account.session-1", "browser", "who=account"),
                served("other", "session-1", "browser", "who=public"),
            ],
            &json!("finished")
        )
    );
}

/// A 403 the engine meets on a pool Session's page retires that Session:
/// without a proxy ladder configured, its replacement is a fresh Session at
/// `none`, whose browser context holds none of the cookies the blocked one
/// held.
///
/// Covers: `story:5-138`
#[test]
fn a_blocked_pool_session_is_retired_and_its_replacement_is_a_new_session_without_its_cookies() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let set = |_: &str, served: usize| (served == 0).then(|| "kept=1".to_owned());
    let mut settings = settings(&proving_ground, "browser");
    settings["browser"]["cdp_command_log"] = json!(true);

    let mut seen = Vec::new();
    let mut sessions = Vec::new();
    let finished = crawl_declaring(
        &mut engine,
        "retired",
        &[
            seed(&proving_ground, "/corpus/article", "page"),
            seed(&proving_ground, "/corpus/ip-block", "page"),
            seed(&proving_ground, "/corpus/vendor-script", "page"),
        ],
        &json!({ "page": {} }),
        &settings,
        &mut |inside, handle| {
            sessions.push(handle["session"].clone());
            handler(&mut seen, &set)(inside, handle)
        },
    );
    assert!(engine.finished());

    assert_eq!(
        (
            seen,
            sessions[1].clone(),
            contexts(&env, "retired")
                .into_iter()
                .take(3)
                .collect::<Vec<_>>(),
            &finished["result"]["lifecycle"]
        ),
        (
            vec![
                served("page", "session-1", "browser", "kept=1"),
                served("page", "session-2", "browser", ""),
            ],
            // Without a paid proxy ladder configured (ADR 0128 / story:8-221),
            // a 403 retires the Session and opens a fresh one at `none`.
            json!({ "id": "session-2", "proxy_tier": "none", "revalidate": false }),
            vec!["created", "disposed", "created"],
            &json!("finished")
        )
    );
}

/// A pool Session sends from one client for its life: in a crawl that
/// mixes a Label forced onto `http`, which sends from a Session's own
/// transport, and one left to the engine whose HTTP leaves from the browser
/// (`fetch.http_from: browser`), which sends from its browser,
/// each Session ID the handlers are given goes with the requests of one
/// Label only, though the pool holds one Session at a time.
///
/// Covers: `story:6-250`
#[test]
fn each_pool_session_serves_one_client_when_a_forced_http_label_and_an_engine_label_mix() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let set = |_: &str, _: usize| None;

    let mut seen = Vec::new();
    let finished = crawl_declaring(
        &mut engine,
        "mixed-clients",
        &[
            seed(&proving_ground, "/corpus/article?n=1", "forced"),
            seed(&proving_ground, "/corpus/article?n=2", "engine"),
            seed(&proving_ground, "/corpus/article?n=3", "forced"),
            seed(&proving_ground, "/corpus/article?n=4", "engine"),
        ],
        &json!({
            "forced": { "settings": { "fetch": { "tier": "http" } } },
            "engine": { "settings": { "fetch": { "http_from": "browser" } } },
        }),
        &settings(&proving_ground, "auto"),
        &mut handler(&mut seen, &set),
    );
    assert!(engine.finished());

    let mut labels_by_session: std::collections::BTreeMap<
        String,
        std::collections::BTreeSet<String>,
    > = std::collections::BTreeMap::new();
    for served in &seen {
        labels_by_session
            .entry(served.session.clone())
            .or_default()
            .insert(served.label.clone());
    }
    let mixed: Vec<&String> = labels_by_session
        .iter()
        .filter(|(_, labels)| labels.len() > 1)
        .map(|(session, _)| session)
        .collect();
    let labels: std::collections::BTreeSet<&str> =
        seen.iter().map(|served| served.label.as_str()).collect();
    assert_eq!(
        (mixed, labels, &finished["result"]["lifecycle"]),
        (
            Vec::<&String>::new(),
            ["engine", "forced"].into(),
            &json!("finished")
        )
    );
}

/// Each browser context the Run `run_id` created or disposed, in order, by
/// its CDP trace.
#[expect(
    clippy::disallowed_methods,
    reason = "the test reads the Run's CDP trace from outside the engine, on no async worker"
)]
fn contexts(env: &TestEnv, run_id: &str) -> Vec<&'static str> {
    let file = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_CDP_COMMANDS);
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(
            |line| match serde_json::from_str::<Value>(line).unwrap()["method"].as_str() {
                Some("Target.createBrowserContext") => Some("created"),
                Some("Target.disposeBrowserContext") => Some("disposed"),
                _ => None,
            },
        )
        .collect()
}

/// Imports a Saved identity named `name` carrying `cookie` on [`HOST`]
/// through `identity.import` on `engine`.
fn import_saved_identity(engine: &mut Attached, id: &str, name: &str, cookie: &str) {
    let imported = engine.ask(
        id,
        "identity.import",
        &json!({
            "name": name,
            "source": {
                "kind": "cookie_header",
                "header": cookie,
                "domain": HOST,
            },
        }),
    );
    assert!(imported.get("error").is_none(), "{imported}");
    assert_eq!(imported["result"]["name"], json!(name), "{imported}");
}

/// Account rotation over two Saved identities (`session.pool.sources`,
/// ADRs 0006 and 0056; #1081): with `growth: eager` and room for two
/// browser Sessions beside the Run pool's site-file transport Session
/// (`#2422`), each newly opened browser Session draws from the next Saved
/// identity in turn, spreading requests across both accounts.
///
/// Covers: `story:6-252`, `setting:session.pool.sources`
#[test]
fn account_rotation_over_two_saved_identities_spreads_requests_across_both() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    import_saved_identity(&mut engine, "import-alice", "alice", "who=alice");
    import_saved_identity(&mut engine, "import-bob", "bob", "who=bob");

    let mut run_settings = settings(&proving_ground, "browser");
    run_settings["session"]["pool"] = json!({
        "max_size": 3,
        "growth": "eager",
        "sources": [
            { "kind": "saved_identity", "name": "alice" },
            { "kind": "saved_identity", "name": "bob" },
        ],
    });
    let set = |_: &str, _: usize| None;
    let mut seen = Vec::new();
    let finished = crawl_declaring(
        &mut engine,
        "account-rotation",
        &[
            seed(&proving_ground, "/corpus/article?n=1", "account"),
            seed(&proving_ground, "/corpus/article?n=2", "account"),
            seed(&proving_ground, "/corpus/article?n=3", "account"),
            seed(&proving_ground, "/corpus/article?n=4", "account"),
        ],
        &json!({ "account": {} }),
        &run_settings,
        &mut handler(&mut seen, &set),
    );
    assert!(engine.finished());

    let observed_cookies: std::collections::BTreeSet<&str> = seen
        .iter()
        .filter_map(|served| served.cookies.as_str())
        .collect();
    let observed_sessions: std::collections::BTreeSet<&str> =
        seen.iter().map(|served| served.session.as_str()).collect();
    assert_eq!(
        (
            seen.len(),
            observed_cookies,
            observed_sessions.len(),
            &finished["result"]["lifecycle"],
        ),
        (4, ["who=alice", "who=bob"].into(), 2, &json!("finished"),),
        "{seen:?}"
    );
}

/// A crawl mixing a logged-in Label (with its own Saved identity via
/// `session.pool.sources`) and an anonymous Label keeps them in separate
/// pools so anonymous pages never receive the logged-in cookies (#1081).
///
/// Covers: `story:6-253`, `setting:session.pool.sources`
#[test]
fn an_anonymous_label_and_a_logged_in_label_do_not_share_sessions() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    import_saved_identity(&mut engine, "import-alice", "alice", "who=alice");

    let mut run_settings = settings(&proving_ground, "browser");
    run_settings["session"]["pool"]["max_size"] = json!(2);
    let set = |_: &str, _: usize| None;
    let mut seen = Vec::new();
    let finished = crawl_declaring(
        &mut engine,
        "mixed-anon-login",
        &[
            seed(&proving_ground, "/corpus/article?n=1", "logged_in"),
            seed(&proving_ground, "/corpus/article?n=2", "anonymous"),
            seed(&proving_ground, "/corpus/article?n=3", "logged_in"),
            seed(&proving_ground, "/corpus/article?n=4", "anonymous"),
        ],
        &json!({
            "logged_in": {
                "settings": {
                    "session": {
                        "pool": {
                            "sources": [{ "kind": "saved_identity", "name": "alice" }]
                        }
                    }
                }
            },
            "anonymous": {},
        }),
        &run_settings,
        &mut handler(&mut seen, &set),
    );
    assert!(engine.finished());

    assert_eq!(
        (seen, &finished["result"]["lifecycle"]),
        (
            vec![
                served("logged_in", "logged_in.session-1", "browser", "who=alice"),
                served("anonymous", "session-2", "browser", ""),
                served("logged_in", "logged_in.session-1", "browser", "who=alice"),
                served("anonymous", "session-2", "browser", ""),
            ],
            &json!("finished")
        )
    );
}

/// Answers any newly seen Human pause in a `run.progress` `result` and chains
/// the next `run.progress` poll.
fn answer_progress_pauses(
    engine: &mut Attached,
    run_id: &str,
    result: &Value,
    answered_pages: &mut std::collections::BTreeSet<String>,
    pauses_seen: &mut Vec<Value>,
    pause_calls: &mut u64,
    progress_seq: &mut u64,
) {
    if let Some(pauses) = result.get("pauses").and_then(Value::as_array) {
        for pause in pauses {
            if let Some(page_id) = pause.get("page").and_then(Value::as_str)
                && answered_pages.insert(page_id.to_owned())
            {
                pauses_seen.push(pause.clone());
                *pause_calls += 1;
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": format!("answer-{pause_calls}"),
                    "method": "page.pause_answer",
                    "params": { "page_id": page_id, "answer": "done" },
                }));
            }
        }
    }
    if let Some(position) = result.get("position").and_then(Value::as_u64) {
        send_progress_poll(engine, run_id, progress_seq, Some(position));
    }
}

/// Runs a crawl with concurrency 1 while watching `run.progress` and answering
/// any engine-raised Human pause with `done`, returning `(finished, pauses, seen)`.
fn crawl_answering_pauses(
    engine: &mut Attached,
    run_id: &str,
    seeds: &[Value],
    labels: &Value,
    settings: &Value,
    set_cookie: &dyn Fn(&str, usize) -> Option<String>,
) -> (Value, Vec<Value>, Vec<Served>) {
    let mut run_settings = settings.clone();
    run_settings["crawl"]["handler"] = json!({ "concurrency": 1 });
    // Answering Done on `/corpus/ip-block` without navigating away leaves the
    // page on its 403 document; list 403 in `crawl.handle_statuses` so ADR 0118
    // status filtering delivers the resolved page to the handler (block
    // classification still runs first for non-exempt Labels).
    run_settings["crawl"]["handle_statuses"] = json!([403]);
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": {
            "run_id": run_id,
            "seeds": seeds,
            "labels": labels,
            "settings": run_settings,
        },
    }));

    let mut seen = Vec::new();
    let mut pauses_seen = Vec::new();
    let mut answered_pages = std::collections::BTreeSet::new();
    let mut eval_calls = 0_u64;
    let mut progress_seq = 0_u64;
    let mut pause_calls = 0_u64;
    let mut pending_eval: Option<(String, Value, String, String, Value)> = None;

    loop {
        let message = engine
            .next()
            .expect("the engine closed before the Run ended");
        if message["id"] == "start" {
            assert_eq!(message["result"]["run_id"], json!(run_id), "{message}");
            engine.send(&json!({
                "jsonrpc": "2.0",
                "id": "finish",
                "method": "run.finish",
                "params": { "run_id": run_id },
            }));
            send_progress_poll(engine, run_id, &mut progress_seq, None);
        } else if message["id"] == "finish" {
            return (message, pauses_seen, seen);
        } else if message["method"] == "crawl_request.handle" {
            let handle = &message["params"];
            let label = handle["crawl_request"]["label"]
                .as_str()
                .unwrap()
                .to_owned();
            let session = handle["session"]["id"].as_str().unwrap().to_owned();
            let tier = handle["tier"].clone();
            if tier == "browser" {
                eval_calls += 1;
                let eval_id = format!("eval-{eval_calls}");
                let cookie = set_cookie(&label, seen.len());
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": eval_id,
                    "method": "page.evaluate",
                    "params": {
                        "page_id": handle["page_id"],
                        "function": "(set) => { if (set) document.cookie = set; return document.cookie; }",
                        "arg": cookie,
                    },
                }));
                pending_eval = Some((eval_id, message["id"].clone(), label, session, tier));
            } else {
                seen.push(Served {
                    label,
                    session,
                    tier,
                    cookies: Value::Null,
                });
                engine.send(&json!({ "jsonrpc": "2.0", "id": message["id"], "result": {} }));
            }
        } else if let Some((eval_id, _, _, _, _)) = &pending_eval
            && message["id"] == *eval_id
        {
            let (_, req_id, label, session, tier) = pending_eval.take().unwrap();
            seen.push(Served {
                label,
                session,
                tier,
                cookies: message["result"]["value"].clone(),
            });
            engine.send(&json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }));
        } else if message["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("answer-"))
        {
            assert_eq!(
                message["result"]["accepted"],
                json!(true),
                "page.pause_answer failed: {message}"
            );
        } else if message["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("progress-"))
            && let Some(result) = message.get("result")
        {
            answer_progress_pauses(
                engine,
                run_id,
                result,
                &mut answered_pages,
                &mut pauses_seen,
                &mut pause_calls,
                &mut progress_seq,
            );
        }
    }
}

/// Creates and unlocks an isolated per-test macOS keychain in `env`'s `HOME`
/// so Chrome launched with `ProfileMode::InPlace` (ADR 0056, no
/// `--use-mock-keychain`) never blocks on a modal keychain dialog, while
/// provisioning `secretfile:run-state-key` for the engine's own run-state key.
#[cfg(target_os = "macos")]
#[expect(
    clippy::disallowed_methods,
    reason = "test prepares an isolated macOS keychain in its temp HOME before starting the engine"
)]
fn prepare_macos_profile_keychain(env: &TestEnv) {
    let home = std::path::Path::new(&env.env()["HOME"]);
    let keychains = home.join("Library/Keychains");
    std::fs::create_dir_all(&keychains).unwrap();
    std::fs::create_dir_all(home.join("Library/Preferences")).unwrap();
    let keychain = keychains.join("goodfetch-profile-test.keychain-db");
    let keychain_str = keychain.to_str().unwrap();
    let password = format!("gf-profile-{:016x}", env.seed());
    for args in [
        &["create-keychain", "-p", password.as_str(), keychain_str][..],
        &["unlock-keychain", "-p", password.as_str(), keychain_str][..],
        &["set-keychain-settings", keychain_str][..],
        &["list-keychains", "-d", "user", "-s", keychain_str][..],
        &["default-keychain", "-d", "user", "-s", keychain_str][..],
    ] {
        let out = env
            .process_command("/usr/bin/security")
            .args(args)
            .output()
            .expect("macOS has /usr/bin/security");
        assert!(
            out.status.success(),
            "`security {}` failed: {}",
            args[0],
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let default = env
        .process_command("/usr/bin/security")
        .args(["default-keychain", "-d", "user"])
        .output()
        .expect("macOS has /usr/bin/security");
    assert!(
        default.status.success()
            && String::from_utf8_lossy(&default.stdout)
                .contains("goodfetch-profile-test.keychain-db"),
        "test keychain is not default for HOME: {}",
        String::from_utf8_lossy(&default.stdout)
    );
    let key = secrecy::SecretString::from(data_encoding::BASE64.encode(&[0x42_u8; 32]));
    goodfetch_engine::secrets::write_secret_file(
        &env.home().join(goodfetch_protocol::home::SECRET_FILES),
        "run-state-key",
        &key,
    )
    .unwrap();
    env.append_user_configuration(&format!(
        "run_state.key_reference = \"{}\"\n",
        goodfetch_protocol::secrets::KEY_REFERENCE_IN_FILE,
    ));
}

#[cfg(not(target_os = "macos"))]
fn prepare_macos_profile_keychain(_env: &TestEnv) {}

/// A crawl Session on a Profile directory used in place (ADR 0056) is never
/// rotated or retired — even past `max_uses` and on a 403 `ip_block` that
/// raises a Human pause — while a non-exempt Label in the same crawl still
/// rotates and retires on block.
///
/// Covers: `story:6-254`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test prepares a temporary Profile directory from outside any async worker"
)]
fn profile_directory_session_is_never_rotated_and_raises_human_pause_while_other_label_rotates() {
    let env = TestEnv::new();
    prepare_macos_profile_keychain(&env);
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = cli_engine(&env);

    let profile = tempfile::tempdir().unwrap();
    let marker = profile.path().join("Default").join("Preferences");
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, r#"{"intl":{"accept_languages":"en-US"}}"#).unwrap();
    std::fs::write(profile.path().join("Last Version"), "135.0.0.0").unwrap();

    let mut run_settings = settings(&proving_ground, "browser");
    run_settings["session"]["pool"]["max_uses"] = json!(1);

    let set_cookie = |label: &str, served_count: usize| match (label, served_count) {
        ("mine", 0) => Some("who=mine".to_owned()),
        ("public", 3) => Some("who=public".to_owned()),
        _ => None,
    };

    let (finished, pauses, seen) = crawl_answering_pauses(
        &mut engine,
        "exempt-profile",
        &[
            seed(&proving_ground, "/corpus/article?n=1", "mine"),
            seed(&proving_ground, "/corpus/ip-block", "mine"),
            seed(&proving_ground, "/corpus/article?n=2", "mine"),
            seed(&proving_ground, "/corpus/article?n=3", "public"),
            seed(&proving_ground, "/corpus/ip-block", "public"),
            seed(&proving_ground, "/corpus/vendor-script", "public"),
        ],
        &json!({
            "mine": {
                "settings": {
                    "session": {
                        "source": {
                            "kind": "profile_directory",
                            "path": profile.path(),
                            "browser": "chromium",
                            "domains": [HOST],
                        }
                    }
                }
            },
            "public": {},
        }),
        &run_settings,
        &set_cookie,
    );
    assert!(engine.finished());

    assert_eq!(
        pauses.len(),
        1,
        "expected exactly 1 Human pause: {pauses:?}"
    );
    assert_eq!(
        pauses[0]["raised_by"],
        json!({ "by": "engine", "step": "challenge_ladder" })
    );
    let mine_sessions: std::collections::BTreeSet<&str> = seen
        .iter()
        .filter(|entry| entry.label == "mine")
        .map(|entry| entry.session.as_str())
        .collect();
    let public_entries: Vec<&Served> = seen
        .iter()
        .filter(|entry| entry.label == "public")
        .collect();
    let mine_last_cookie = seen
        .iter()
        .rfind(|entry| entry.label == "mine")
        .map(|entry| entry.cookies.clone());
    assert_eq!(public_entries.len(), 2, "seen: {seen:?}");
    assert_ne!(
        public_entries[0].session, public_entries[1].session,
        "non-exempt Label must rotate to a new Session: {seen:?}"
    );
    assert_eq!(
        (
            mine_sessions,
            mine_last_cookie,
            public_entries[0].cookies.clone(),
            public_entries[1].cookies.clone(),
            &finished["result"]["lifecycle"],
        ),
        (
            ["mine.session-1"].into(),
            Some(json!("who=mine")),
            json!("who=public"),
            json!(""),
            &json!("finished"),
        ),
        "seen: {seen:?}"
    );
}

/// A crawl Session on a Borrowed browser (`cdp_url`, ADR 0056) is never
/// rotated or retired — even past `max_uses` and on a 403 `ip_block` that
/// raises a Human pause — while a non-exempt Label in the same crawl still
/// rotates and retires on block.
///
/// Covers: `story:6-254`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test prepares a temporary debugged browser profile directory from outside any async worker"
)]
fn borrowed_browser_session_is_never_rotated_and_raises_human_pause_while_other_label_rotates() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let debugged_profile = env.home().join("debugged-borrowed-profile");
    std::fs::create_dir_all(&debugged_profile).expect("debugged profile directory");
    let host_ip = &proving_ground.description().resolve[HOST];
    let host_rule = format!("--host-resolver-rules=MAP {HOST} {host_ip}");
    let debugged =
        chrome_for_testing_debugged(&env, &cache, &debugged_profile, &[host_rule.as_str()])
            .expect("debugged Chrome for Testing starts");
    let mut engine = cli_engine(&env);

    let mut run_settings = settings(&proving_ground, "browser");
    run_settings["session"]["pool"]["max_uses"] = json!(1);

    let set_cookie = |label: &str, served_count: usize| match (label, served_count) {
        ("borrowed", 0) => Some("who=borrowed".to_owned()),
        ("public", 3) => Some("who=public".to_owned()),
        _ => None,
    };

    let (finished, pauses, seen) = crawl_answering_pauses(
        &mut engine,
        "exempt-borrowed",
        &[
            seed(&proving_ground, "/corpus/article?n=1", "borrowed"),
            seed(&proving_ground, "/corpus/ip-block", "borrowed"),
            seed(&proving_ground, "/corpus/article?n=2", "borrowed"),
            seed(&proving_ground, "/corpus/article?n=3", "public"),
            seed(&proving_ground, "/corpus/ip-block", "public"),
            seed(&proving_ground, "/corpus/vendor-script", "public"),
        ],
        &json!({
            "borrowed": {
                "settings": {
                    "session": {
                        "source": {
                            "kind": "cdp_url",
                            "url": debugged.url,
                            "domains": [HOST],
                        }
                    }
                }
            },
            "public": {},
        }),
        &run_settings,
        &set_cookie,
    );
    assert!(engine.finished());

    assert_eq!(
        pauses.len(),
        1,
        "expected exactly 1 Human pause: {pauses:?}"
    );
    assert_eq!(
        pauses[0]["raised_by"],
        json!({ "by": "engine", "step": "challenge_ladder" })
    );
    let borrowed_sessions: std::collections::BTreeSet<&str> = seen
        .iter()
        .filter(|entry| entry.label == "borrowed")
        .map(|entry| entry.session.as_str())
        .collect();
    let public_entries: Vec<&Served> = seen
        .iter()
        .filter(|entry| entry.label == "public")
        .collect();
    let borrowed_last_cookie = seen
        .iter()
        .rfind(|entry| entry.label == "borrowed")
        .map(|entry| entry.cookies.clone());
    assert_eq!(public_entries.len(), 2, "seen: {seen:?}");
    assert_ne!(
        public_entries[0].session, public_entries[1].session,
        "non-exempt Label must rotate to a new Session: {seen:?}"
    );
    assert_eq!(
        (
            borrowed_sessions,
            borrowed_last_cookie,
            public_entries[0].cookies.clone(),
            public_entries[1].cookies.clone(),
            &finished["result"]["lifecycle"],
        ),
        (
            ["borrowed.session-1"].into(),
            Some(json!("who=borrowed")),
            json!("who=public"),
            json!(""),
            &json!("finished"),
        ),
        "seen: {seen:?}"
    );
    let _ = debugged.process.stop();
}

/// An exempt `profile_directory` Label running on a non-browser tier
/// (`fetch.tier: "browser_fetch"`) escalates a retiring 403 `ip_block` to the
/// browser and raises a `challenge_ladder` Human pause with zero rotation or
/// retirement (ADR 0056).
///
/// Covers: `story:6-254`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test prepares a temporary Profile directory from outside any async worker"
)]
fn exempt_profile_directory_on_browser_fetch_escalates_retiring_block_to_human_pause() {
    let env = TestEnv::new();
    prepare_macos_profile_keychain(&env);
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = cli_engine(&env);

    let profile = tempfile::tempdir().unwrap();
    let marker = profile.path().join("Default").join("Preferences");
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, r#"{"intl":{"accept_languages":"en-US"}}"#).unwrap();
    std::fs::write(profile.path().join("Last Version"), "135.0.0.0").unwrap();

    let mut run_settings = settings(&proving_ground, "browser_fetch");
    run_settings["session"]["pool"]["max_uses"] = json!(1);

    let no_cookie = |_: &str, _: usize| None;
    let (finished, pauses, seen) = crawl_answering_pauses(
        &mut engine,
        "exempt-browser-fetch",
        &[
            seed(&proving_ground, "/corpus/article?n=1", "mine"),
            seed(&proving_ground, "/corpus/ip-block", "mine"),
            seed(&proving_ground, "/corpus/article?n=2", "mine"),
        ],
        &json!({
            "mine": {
                "settings": {
                    "session": {
                        "source": {
                            "kind": "profile_directory",
                            "path": profile.path(),
                            "browser": "chromium",
                            "domains": [HOST],
                        }
                    }
                }
            },
        }),
        &run_settings,
        &no_cookie,
    );
    assert!(engine.finished());

    assert_eq!(
        pauses.len(),
        1,
        "expected exactly 1 Human pause on browser_fetch ip_block: {pauses:?}"
    );
    assert_eq!(
        pauses[0]["raised_by"],
        json!({ "by": "engine", "step": "challenge_ladder" })
    );
    let mine_sessions: std::collections::BTreeSet<&str> = seen
        .iter()
        .filter(|entry| entry.label == "mine")
        .map(|entry| entry.session.as_str())
        .collect();
    assert_eq!(
        mine_sessions,
        ["mine.session-1"].into(),
        "exempt Session must never rotate or retire: {seen:?}"
    );
    assert!(
        seen.iter()
            .any(|entry| entry.tier == json!("browser_fetch")),
        "expected non-blocked pages to serve on browser_fetch: {seen:?}"
    );
    assert!(
        seen.iter().any(|entry| entry.tier == json!("browser")),
        "expected blocked page to escalate to browser for Human pause: {seen:?}"
    );
    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
}
