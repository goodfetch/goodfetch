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
    BROWSERS_PATH_VARIABLE, ProvingGround, TestEnv, browser_cache, chrome_for_testing,
    chrome_for_testing_debugged,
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
    assert_eq!(
        pool_session_rows_for(&env, "exempt-borrowed", "borrowed"),
        vec![(1, None)],
        "cdp_url Borrowed Label pool must never Retire its Session"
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

/// The environment variable carrying the Proving ground forward proxies'
/// password for the `list` proxy provider.
#[cfg(unix)]
const PASSWORD_VARIABLE: &str = "PROVING_GROUND_PROXY_PASSWORD";

/// An Attached Foxhound engine connected as the CLI surface with `prepare`
/// adjusting its environment (such as proxy credentials alongside the browser
/// cache).
#[cfg(unix)]
fn cli_engine_with(env: &TestEnv, prepare: impl FnOnce(&mut std::process::Command)) -> Attached {
    let cache = browser_cache(env).expect("Playwright's Chrome for Testing is installed");
    crate::opened_by(
        Attached::start_with(env, crate::FOXHOUND, Duration::from_secs(60), |command| {
            command.env(BROWSERS_PATH_VARIABLE, &cache);
            prepare(command);
        }),
        goodfetch_test_client::Hello::needing(goodfetch_protocol::catalog::Product::Foxhound)
            .surface(goodfetch_protocol::connection::Surface::Cli),
    )
}

/// The proxies the Proving ground's relays carried requests for targets
/// holding `marker` through.
#[cfg(unix)]
fn proxies_to(proving_ground: &ProvingGround, marker: &str) -> std::collections::BTreeSet<String> {
    proving_ground.observations().unwrap()["relays"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|relay| {
            relay["outcome"] == json!("relayed")
                && relay["target"]
                    .as_str()
                    .is_some_and(|target| target.contains(marker))
        })
        .map(|relay| relay["proxy"].as_str().unwrap().to_owned())
        .collect()
}

/// A `profile_directory` Label running under `fetch.tier: "auto"` with a
/// `list` proxy ladder (`["datacenter", "isp"]`):
/// - First-request sample hitting `/corpus/rate-limit` (429) falls through to
///   the browser and raises a `challenge_ladder` Human pause with
///   `requests.in_human_pause == 1` (`fetching == 0`, `handling == 0`), and
///   answering `done` clears both `pauses` and `requests.in_human_pause` to `0`.
/// - A subsequent 403 `/corpus/ip-block` raises another `challenge_ladder`
///   Human pause with `in_human_pause == 1`; answering `decline` clears
///   `pauses` and `in_human_pause == 0` and fails the request with
///   `human_pause_declined` without retiring or escalating `"mine.session-1"`.
/// - A later `/corpus/article?n=2` for `"mine"` stays on `"mine.session-1"`
///   at `proxy_tier` `"datacenter"` (never escalating to `"isp"`), while
///   non-exempt Label `"public"` retires its `datacenter` Session on
///   `/corpus/ip-block?n=2` and escalates over the wire to `"isp"` for
///   `/corpus/article?n=3` (ADRs 0056, 0092, 0102; #2395).
///
/// Covers: `story:6-254`
#[cfg(unix)]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test prepares a temporary Profile directory from outside any async worker"
)]
fn profile_directory_on_proxy_ladder_pauses_on_auto_429_and_decline_without_escalating_while_other_label_escalates()
 {
    let env = TestEnv::new();
    prepare_macos_profile_keychain(&env);
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let fixtures = proving_ground.description().fixtures;
    let server = |name: &str, kind: &str| {
        format!(
            "{{ server = \"http://{}\", kind = \"{kind}\" }}",
            fixtures.proxies[name]
        )
    };
    env.user_configuration(&format!(
        "[settings.proxy.providers.list]\nusername = \"{}\"\npassword = \"env:{PASSWORD_VARIABLE}\"\nservers = [{}, {}]\n",
        fixtures.proxy_credentials.username,
        server("datacenter", "datacenter"),
        server("isp", "isp"),
    ));
    let password = fixtures.proxy_credentials.password.clone();
    let mut engine = cli_engine_with(&env, |command| {
        command.env(PASSWORD_VARIABLE, &password);
    });

    let profile = tempfile::tempdir().unwrap();
    let marker = profile.path().join("Default").join("Preferences");
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, r#"{"intl":{"accept_languages":"en-US"}}"#).unwrap();
    std::fs::write(profile.path().join("Last Version"), "135.0.0.0").unwrap();

    let mut run_settings = settings(&proving_ground, "auto");
    run_settings["proxy"] = json!({ "provider": "list" });
    run_settings["escalation"] = json!({ "proxy_kinds": ["datacenter", "isp"] });
    run_settings["politeness"] = json!({
        "domain": { "concurrency": 1, "delay": 0 },
        "backoff": { "enabled": false },
    });
    run_settings["crawl"] = json!({
        "handler": { "concurrency": 1 },
        "retry": { "max": 0 },
        "handle_statuses": [403, 429],
    });

    let run_id = "exempt-profile-ladder-auto-429";
    let seeds = [
        seed(&proving_ground, "/corpus/rate-limit", "mine"),
        seed(&proving_ground, "/corpus/ip-block", "mine"),
        seed(&proving_ground, "/corpus/article?n=2", "mine"),
        seed(&proving_ground, "/corpus/ip-block?n=2", "public"),
        seed(&proving_ground, "/corpus/article?n=3", "public"),
    ];
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": {
            "run_id": run_id,
            "seeds": seeds,
            "labels": {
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
            },
            "settings": run_settings,
        },
    }));

    let mut handled: Vec<(String, String, String, Value)> = Vec::new();
    let mut pauses_seen: Vec<(Value, Value)> = Vec::new();
    let mut cleared_after_answer: Vec<(String, Value)> = Vec::new();
    let mut answered_pages = std::collections::BTreeSet::new();
    let mut awaiting_clear: Option<String> = None;
    let mut pending_handles: Vec<Value> = Vec::new();
    let mut progress_seq = 0_u64;
    let mut pause_calls = 0_u64;

    let finished = loop {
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
            send_progress_poll(&mut engine, run_id, &mut progress_seq, None);
        } else if message["id"] == "finish" {
            break message;
        } else if message["method"] == "crawl_request.handle" {
            let handle = &message["params"];
            let label = handle["crawl_request"]["label"]
                .as_str()
                .unwrap()
                .to_owned();
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            let session = handle["session"]["id"].as_str().unwrap().to_owned();
            handled.push((label, url, session, handle["session"].clone()));
            if awaiting_clear.is_some() {
                pending_handles.push(message["id"].clone());
            } else {
                engine.send(&json!({ "jsonrpc": "2.0", "id": message["id"], "result": {} }));
            }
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
            let pauses = result
                .get("pauses")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            if pauses.is_empty()
                && let Some(answer_kind) = awaiting_clear.take()
            {
                cleared_after_answer.push((answer_kind, message["result"]["requests"].clone()));
                for req_id in pending_handles.drain(..) {
                    engine.send(&json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }));
                }
            }
            for pause in pauses {
                if let Some(page_id) = pause.get("page").and_then(Value::as_str)
                    && answered_pages.insert(page_id.to_owned())
                {
                    pauses_seen.push((pause.clone(), message["result"]["requests"].clone()));
                    let answer = if pauses_seen.len() == 1 {
                        "done"
                    } else {
                        "decline"
                    };
                    awaiting_clear = Some(answer.to_owned());
                    pause_calls += 1;
                    engine.send(&json!({
                        "jsonrpc": "2.0",
                        "id": format!("answer-{pause_calls}"),
                        "method": "page.pause_answer",
                        "params": { "page_id": page_id, "answer": answer },
                    }));
                }
            }
            if result.get("last") != Some(&json!(true))
                && let Some(position) = result.get("position").and_then(Value::as_u64)
            {
                send_progress_poll(&mut engine, run_id, &mut progress_seq, Some(position));
            }
        }
    };

    let outcomes = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(
        pauses_seen.len(),
        2,
        "expected exactly 2 challenge_ladder pauses (429 Done + 403 Decline): {pauses_seen:?}"
    );
    assert_eq!(
        pauses_seen[0].0["raised_by"],
        json!({ "by": "engine", "step": "challenge_ladder" }),
        "pause 1: {:?}",
        pauses_seen[0]
    );
    assert_eq!(
        pauses_seen[0].0["session"],
        json!(format!("{run_id}.session-1")),
        "pause 1: {:?}",
        pauses_seen[0]
    );
    assert_eq!(
        (
            &pauses_seen[0].1["in_human_pause"],
            &pauses_seen[0].1["fetching"],
            &pauses_seen[0].1["handling"],
        ),
        (&json!(1), &json!(0), &json!(0)),
        "pause 1 progress: {:?}",
        pauses_seen[0].1
    );
    assert_eq!(
        pauses_seen[1].0["raised_by"],
        json!({ "by": "engine", "step": "challenge_ladder" }),
        "pause 2: {:?}",
        pauses_seen[1]
    );
    assert_eq!(
        pauses_seen[1].0["session"], pauses_seen[0].0["session"],
        "pause 2 must stay on the same exempt browser Session: {:?}",
        pauses_seen[1]
    );
    assert_eq!(
        (
            &pauses_seen[1].1["in_human_pause"],
            &pauses_seen[1].1["fetching"],
            &pauses_seen[1].1["handling"],
        ),
        (&json!(1), &json!(0), &json!(0)),
        "pause 2 progress: {:?}",
        pauses_seen[1].1
    );

    assert_eq!(
        cleared_after_answer.len(),
        2,
        "expected cleared progress after both Done and Decline: {cleared_after_answer:?}"
    );
    assert_eq!(cleared_after_answer[0].0, "done");
    assert_eq!(
        cleared_after_answer[0].1["in_human_pause"],
        json!(0),
        "after Done clear: {:?}",
        cleared_after_answer[0].1
    );
    assert_eq!(cleared_after_answer[1].0, "decline");
    assert_eq!(
        cleared_after_answer[1].1["in_human_pause"],
        json!(0),
        "after Decline clear: {:?}",
        cleared_after_answer[1].1
    );

    let mine_handled: Vec<&(String, String, String, Value)> = handled
        .iter()
        .filter(|(label, _, _, _)| label == "mine")
        .collect();
    let mine_sessions: std::collections::BTreeSet<&str> = mine_handled
        .iter()
        .map(|(_, _, session, _)| session.as_str())
        .collect();
    assert_eq!(
        mine_sessions,
        ["mine.session-1"].into(),
        "exempt Label must stay on mine.session-1: {handled:?}"
    );
    let mine_proxy_tiers: std::collections::BTreeSet<&str> = mine_handled
        .iter()
        .map(|(_, _, _, session)| session["proxy_tier"].as_str().unwrap())
        .collect();
    assert_eq!(
        mine_proxy_tiers,
        ["datacenter"].into(),
        "exempt Label must keep its initial datacenter proxy_tier and never escalate: {handled:?}"
    );
    assert!(
        mine_handled
            .iter()
            .any(|(_, url, _, _)| url.contains("/corpus/rate-limit")),
        "expected /corpus/rate-limit to be handled after Done: {handled:?}"
    );
    assert!(
        mine_handled
            .iter()
            .any(|(_, url, _, _)| url.contains("/corpus/article?n=2")),
        "expected /corpus/article?n=2 to be handled on mine.session-1: {handled:?}"
    );
    assert!(
        !mine_handled
            .iter()
            .any(|(_, url, _, _)| url.contains("/corpus/ip-block")),
        "declined /corpus/ip-block must not reach handler: {handled:?}"
    );

    let public_article = handled
        .iter()
        .find(|(label, url, _, _)| label == "public" && url.contains("/corpus/article?n=3"))
        .unwrap_or_else(|| panic!("expected public /corpus/article?n=3 handled: {handled:?}"));
    assert_eq!(
        public_article.3["proxy_tier"],
        json!("isp"),
        "non-exempt Label must escalate to isp: {public_article:?}"
    );

    let outcome_list = outcomes["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("missing outcomes: {outcomes}"));
    let declined_mine = outcome_list
        .iter()
        .find(|outcome| {
            outcome["request"]["label"] == json!("mine")
                && outcome["request"]["url"]
                    .as_str()
                    .is_some_and(|url| url.contains("/corpus/ip-block"))
        })
        .unwrap_or_else(|| panic!("missing declined mine /corpus/ip-block outcome: {outcomes}"));
    assert_eq!(
        (&declined_mine["kind"], &declined_mine["error"]["code"]),
        (&json!("failed"), &json!("human_pause_declined")),
        "{declined_mine}"
    );

    let isp = std::collections::BTreeSet::from(["isp".to_owned()]);
    assert!(
        !proxies_to(&proving_ground, "/corpus/rate-limit").contains("isp"),
        "exempt /corpus/rate-limit must never relay through isp"
    );
    assert!(
        !proxies_to(&proving_ground, "/corpus/article?n=2").contains("isp"),
        "exempt /corpus/article?n=2 must never relay through isp"
    );
    assert_eq!(
        proxies_to(&proving_ground, "/corpus/ip-block?n=2"),
        std::collections::BTreeSet::from(["datacenter".to_owned(), "isp".to_owned()]),
        "non-exempt /corpus/ip-block?n=2 must relay through datacenter then escalate to isp"
    );
    assert_eq!(
        proxies_to(&proving_ground, "/corpus/article?n=3"),
        isp,
        "non-exempt /corpus/article?n=3 must relay through isp after 403 escalation"
    );
}

/// A Borrowed browser (`cdp_url`) Label updates `requests.in_human_pause`
/// `1 -> 0` on both an engine-raised `challenge_ladder` pause and a
/// program-raised `page.pause` inside a handler, and a `page.pause` that
/// outlasts a short `timeout.handler` completes cleanly without
/// `deadline_exceeded` or `lease_lost` on `borrowed.session-1` with its cookie
/// preserved (ADRs 0056, 0092, 0102; #2395).
///
/// Covers: `story:6-254`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test prepares a temporary profile and sleeps past timeout.handler outside any async worker"
)]
fn borrowed_browser_human_pause_updates_progress_and_outlasts_short_handler_timeout() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let debugged_profile = env.home().join("debugged-borrowed-pause-timeout");
    std::fs::create_dir_all(&debugged_profile).expect("debugged profile directory");
    let host_ip = &proving_ground.description().resolve[HOST];
    let host_rule = format!("--host-resolver-rules=MAP {HOST} {host_ip}");
    let debugged =
        chrome_for_testing_debugged(&env, &cache, &debugged_profile, &[host_rule.as_str()])
            .expect("debugged Chrome for Testing starts");
    let mut engine = cli_engine(&env);

    let handler_timeout_ms = 1_500_u64;
    let pause_hold = Duration::from_millis(2_500);

    let mut run_settings = settings(&proving_ground, "browser");
    run_settings["crawl"] = json!({
        "handler": { "concurrency": 1 },
        "retry": { "max": 0 },
        "handle_statuses": [403],
    });
    run_settings["timeout"] = json!({ "handler": handler_timeout_ms });

    let run_id = "borrowed-pause-outlasts-handler-timeout";
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": {
            "run_id": run_id,
            "seeds": [
                seed(&proving_ground, "/corpus/article?n=1", "borrowed"),
                seed(&proving_ground, "/corpus/ip-block", "borrowed"),
                seed(&proving_ground, "/corpus/article?n=2", "borrowed"),
            ],
            "labels": {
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
                }
            },
            "settings": run_settings,
        },
    }));

    let mut seen: Vec<Served> = Vec::new();
    let mut pauses_seen: Vec<(Value, Value)> = Vec::new();
    let mut cleared_requests: Vec<Value> = Vec::new();
    let mut post_timeout_progress: Option<Value> = None;
    let mut program_pause_reply: Option<Value> = None;
    let mut answered_pages = std::collections::BTreeSet::new();
    let mut awaiting_clear = false;
    let mut progress_seq = 0_u64;
    let mut eval_calls = 0_u64;
    let mut pause_calls = 0_u64;
    let mut pending_eval: Option<(String, Value, String, String, Value)> = None;
    let mut pending_program_pause: Option<(Value, String, String, Value, Value)> = None;
    let mut pending_finish_handle: Option<Value> = None;
    let mut program_pause_page: Option<String> = None;

    let finished = loop {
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
            send_progress_poll(&mut engine, run_id, &mut progress_seq, None);
        } else if message["id"] == "finish" {
            break message;
        } else if message["method"] == "crawl_request.handle" {
            let handle = &message["params"];
            let label = handle["crawl_request"]["label"]
                .as_str()
                .unwrap()
                .to_owned();
            let url = handle["crawl_request"]["url"].as_str().unwrap();
            let session = handle["session"]["id"].as_str().unwrap().to_owned();
            let tier = handle["tier"].clone();
            let page_id = handle["page_id"].clone();
            if url.contains("/corpus/article?n=2") {
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "handler-pause",
                    "method": "page.pause",
                    "params": {
                        "page_id": page_id,
                        "reason": "Pause outlasting timeout.handler",
                        "timeout": null,
                    },
                }));
                pending_program_pause =
                    Some((message["id"].clone(), label, session, tier, page_id));
            } else {
                let cookie = url
                    .contains("/corpus/article?n=1")
                    .then(|| "who=borrowed".to_owned());
                eval_calls += 1;
                let eval_id = format!("eval-{eval_calls}");
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": eval_id,
                    "method": "page.evaluate",
                    "params": {
                        "page_id": page_id,
                        "function": "(set) => { if (set) document.cookie = set; return document.cookie; }",
                        "arg": cookie,
                    },
                }));
                pending_eval = Some((eval_id, message["id"].clone(), label, session, tier));
            }
        } else if message["id"] == "handler-pause" {
            assert!(
                message.get("error").is_none(),
                "page.pause failed inside handler: {message}"
            );
            program_pause_reply = Some(message["result"].clone());
            let (req_id, label, session, tier, page_id) = pending_program_pause
                .take()
                .expect("handler-pause has pending crawl_request.handle");
            eval_calls += 1;
            let eval_id = format!("eval-{eval_calls}");
            engine.send(&json!({
                "jsonrpc": "2.0",
                "id": eval_id,
                "method": "page.evaluate",
                "params": {
                    "page_id": page_id,
                    "function": "() => document.cookie",
                },
            }));
            pending_eval = Some((eval_id, req_id, label, session, tier));
        } else if let Some((eval_id, _, _, _, _)) = &pending_eval
            && message["id"] == *eval_id
        {
            assert!(
                message.get("error").is_none(),
                "page.evaluate failed: {message}"
            );
            let (_, req_id, label, session, tier) = pending_eval.take().unwrap();
            seen.push(Served {
                label,
                session,
                tier,
                cookies: message["result"]["value"].clone(),
            });
            if awaiting_clear {
                pending_finish_handle = Some(req_id);
            } else {
                engine.send(&json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }));
            }
        } else if message["id"] == "progress-after-timeout" {
            let result = message
                .get("result")
                .unwrap_or_else(|| panic!("progress-after-timeout error: {message}"));
            post_timeout_progress = Some(result.clone());
            let page_id = program_pause_page
                .take()
                .expect("program pause page recorded");
            awaiting_clear = true;
            pause_calls += 1;
            engine.send(&json!({
                "jsonrpc": "2.0",
                "id": format!("answer-{pause_calls}"),
                "method": "page.pause_answer",
                "params": { "page_id": page_id, "answer": "done" },
            }));
            if let Some(position) = result.get("position").and_then(Value::as_u64) {
                send_progress_poll(&mut engine, run_id, &mut progress_seq, Some(position));
            }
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
            let pauses = result
                .get("pauses")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            if pauses.is_empty() && awaiting_clear {
                awaiting_clear = false;
                cleared_requests.push(message["result"]["requests"].clone());
                if let Some(req_id) = pending_finish_handle.take() {
                    engine.send(&json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }));
                }
            }
            let mut hold_for_timeout_check = false;
            for pause in pauses {
                if let Some(page_id) = pause.get("page").and_then(Value::as_str)
                    && answered_pages.insert(page_id.to_owned())
                {
                    pauses_seen.push((pause.clone(), message["result"]["requests"].clone()));
                    if pause["raised_by"] == json!({ "by": "program" }) {
                        // Hold the pause longer than `timeout.handler` before
                        // re-checking progress and answering Done.
                        std::thread::sleep(pause_hold);
                        program_pause_page = Some(page_id.to_owned());
                        engine.send(&json!({
                            "jsonrpc": "2.0",
                            "id": "progress-after-timeout",
                            "method": "run.progress",
                            "params": { "run_id": run_id },
                        }));
                        hold_for_timeout_check = true;
                    } else {
                        awaiting_clear = true;
                        pause_calls += 1;
                        engine.send(&json!({
                            "jsonrpc": "2.0",
                            "id": format!("answer-{pause_calls}"),
                            "method": "page.pause_answer",
                            "params": { "page_id": page_id, "answer": "done" },
                        }));
                    }
                }
            }
            if !hold_for_timeout_check
                && result.get("last") != Some(&json!(true))
                && let Some(position) = result.get("position").and_then(Value::as_u64)
            {
                send_progress_poll(&mut engine, run_id, &mut progress_seq, Some(position));
            }
        }
    };

    let outcomes = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert!(engine.finished());
    let _ = debugged.process.stop();

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(
        pauses_seen.len(),
        2,
        "expected 1 challenge_ladder pause and 1 program page.pause: {pauses_seen:?}"
    );
    assert_eq!(
        pauses_seen[0].0["raised_by"],
        json!({ "by": "engine", "step": "challenge_ladder" })
    );
    assert_eq!(
        (
            &pauses_seen[0].1["in_human_pause"],
            &pauses_seen[0].1["fetching"],
            &pauses_seen[0].1["handling"],
        ),
        (&json!(1), &json!(0), &json!(0)),
        "challenge_ladder pause progress: {:?}",
        pauses_seen[0].1
    );
    assert_eq!(pauses_seen[1].0["raised_by"], json!({ "by": "program" }));
    assert_eq!(
        (
            &pauses_seen[1].1["in_human_pause"],
            &pauses_seen[1].1["fetching"],
            &pauses_seen[1].1["handling"],
        ),
        (&json!(1), &json!(0), &json!(0)),
        "program page.pause progress: {:?}",
        pauses_seen[1].1
    );

    let after_timeout = post_timeout_progress.expect("checked progress after > timeout.handler");
    assert_eq!(
        after_timeout["pauses"].as_array().map(Vec::len),
        Some(1),
        "pause must remain active after exceeding timeout.handler: {after_timeout}"
    );
    assert_eq!(
        after_timeout["requests"]["in_human_pause"],
        json!(1),
        "in_human_pause must remain 1 after exceeding timeout.handler: {after_timeout}"
    );

    let pause_result = program_pause_reply.expect("page.pause returned a result");
    assert_eq!(pause_result["resolved_by"], json!("person"));
    assert!(
        pause_result["waited"]
            .as_u64()
            .is_some_and(|waited| waited >= handler_timeout_ms),
        "expected page.pause to wait longer than timeout.handler ({handler_timeout_ms} ms): {pause_result}"
    );

    assert_eq!(
        cleared_requests.len(),
        2,
        "expected in_human_pause to clear to 0 after both pauses: {cleared_requests:?}"
    );
    assert_eq!(cleared_requests[0]["in_human_pause"], json!(0));
    assert_eq!(cleared_requests[1]["in_human_pause"], json!(0));

    let outcome_kinds: Vec<&str> = outcomes["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("missing outcomes: {outcomes}"))
        .iter()
        .map(|outcome| outcome["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        outcome_kinds,
        vec!["succeeded", "succeeded", "succeeded"],
        "every request must succeed with no deadline_exceeded/lease_lost: {outcomes}"
    );

    assert_eq!(
        seen,
        vec![
            served("borrowed", "borrowed.session-1", "browser", "who=borrowed"),
            served("borrowed", "borrowed.session-1", "browser", "who=borrowed"),
            served("borrowed", "borrowed.session-1", "browser", "who=borrowed"),
        ]
    );
}

/// Resumed crawl pool Sessions reopen their browser contexts with their
/// persisted cookies — both for a fresh Label pool (`session.source: null`)
/// whose handler set `document.cookie` and for a `state_file` Label pool
/// whose file on disk is deleted before `run.resume` — while keeping all
/// cookies sealed on disk (ADRs 0002, 0056, 0093; #1615).
///
/// Covers: `story:6-255`, `story:5-136`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test writes and removes a temporary state_file outside any async worker"
)]
fn label_pool_sessions_keep_cookies_across_crawl_resume() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut canaries = goodfetch_test_support::Canaries::new(env.seed());
    let acct_canary = canaries
        .plant(goodfetch_test_support::SecretKind::TypedPassword)
        .value()
        .to_owned();
    let file_canary = canaries
        .plant(goodfetch_test_support::SecretKind::TypedPassword)
        .value()
        .to_owned();
    let extra_canary = canaries
        .plant(goodfetch_test_support::SecretKind::TypedPassword)
        .value()
        .to_owned();

    let state_dir = tempfile::tempdir().unwrap();
    let state_path = state_dir.path().join("state.json");
    std::fs::write(
        &state_path,
        serde_json::to_vec(&json!({
            "cookies": [{
                "name": "from_file",
                "value": file_canary,
                "domain": HOST,
                "path": "/",
            }],
            "origins": [],
        }))
        .unwrap(),
    )
    .unwrap();

    let mut run_settings = settings(&proving_ground, "browser");
    run_settings["run_state"] = json!({ "durability": "full" });
    run_settings["crawl"] = json!({ "handler": { "concurrency": 1 } });

    let labels = json!({
        "account": { "settings": { "session": { "source": null } } },
        "imported": {
            "settings": {
                "session": {
                    "source": {
                        "kind": "state_file",
                        "path": state_path,
                        "domains": [HOST],
                    }
                }
            }
        },
    });
    let seeds = [
        seed(&proving_ground, "/corpus/article?n=1", "account"),
        seed(&proving_ground, "/corpus/article?n=2", "imported"),
        seed(&proving_ground, "/corpus/article?n=3", "account"),
        seed(&proving_ground, "/corpus/article?n=4", "imported"),
    ];
    let run_id = "label-pool-resume-cookies";

    // Phase 1: run the first two requests (setting cookies in each Label pool)
    // and kill the engine as soon as the 3rd request arrives.
    let mut killed = engine(&env);
    killed.send(&json!({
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
    let mut before_count = 0_usize;
    while before_count < 3 {
        let message = killed.next().expect("engine open before kill");
        if message["method"] == "crawl_request.handle" {
            before_count += 1;
            if before_count < 3 {
                let handle = &message["params"];
                let label = handle["crawl_request"]["label"].as_str().unwrap();
                let cookie = if label == "account" {
                    format!("acct_tok={acct_canary}")
                } else {
                    format!("extra_tok={extra_canary}")
                };
                let eval_id = format!("eval-before-{before_count}");
                killed.send(&json!({
                    "jsonrpc": "2.0",
                    "id": eval_id,
                    "method": "page.evaluate",
                    "params": {
                        "page_id": handle["page_id"],
                        "function": "(c) => { document.cookie = c; return document.cookie; }",
                        "arg": cookie,
                    },
                }));
                loop {
                    let reply = killed.next().expect("eval reply");
                    if reply["id"] == eval_id {
                        assert!(reply.get("error").is_none(), "{reply}");
                        break;
                    }
                }
                killed.send(&json!({
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {},
                }));
            }
        }
    }
    killed.kill();

    // Remove state_file before resume to prove run-only import cookies live
    // sealed in run state rather than requiring the file on disk.
    std::fs::remove_file(&state_path).unwrap();

    // Phase 2: resume and read document.cookie on both remaining requests.
    let mut resumed = engine(&env);
    resumed.send(&json!({
        "jsonrpc": "2.0",
        "id": "resume",
        "method": "run.resume",
        "params": { "run_id": run_id, "settings": run_settings },
    }));
    let mut seen_after = Vec::new();
    let mut eval_calls = 0_u64;
    let mut finish_sent = false;
    let finished = loop {
        let message = resumed.next().expect("resumed engine open");
        if message["id"] == "resume" {
            assert!(
                message.get("error").is_none(),
                "run.resume failed: {message}"
            );
            if !finish_sent {
                finish_sent = true;
                resumed.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "finish",
                    "method": "run.finish",
                    "params": { "run_id": run_id },
                }));
            }
        } else if message["id"] == "finish" {
            assert!(
                message.get("error").is_none(),
                "run.finish failed: {message}"
            );
            break message;
        } else if message["method"] == "crawl_request.handle" {
            let handle = &message["params"];
            let label = handle["crawl_request"]["label"]
                .as_str()
                .unwrap()
                .to_owned();
            let session = handle["session"]["id"].as_str().unwrap().to_owned();
            let tier = handle["tier"].clone();
            eval_calls += 1;
            let eval_id = format!("eval-after-{eval_calls}");
            resumed.send(&json!({
                "jsonrpc": "2.0",
                "id": eval_id,
                "method": "page.evaluate",
                "params": {
                    "page_id": handle["page_id"],
                    "function": "() => document.cookie",
                },
            }));
            let cookies = loop {
                let reply = resumed.next().expect("eval reply");
                if reply["id"] == eval_id {
                    assert!(reply.get("error").is_none(), "{reply}");
                    break reply["result"]["value"].clone();
                }
            };
            seen_after.push(Served {
                label,
                session,
                tier,
                cookies,
            });
            resumed.send(&json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": {},
            }));
        }
    };
    assert!(resumed.finished());
    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(seen_after.len(), 2, "resumed requests: {seen_after:?}");

    let account = seen_after
        .iter()
        .find(|s| s.label == "account")
        .unwrap_or_else(|| panic!("missing account resumed request: {seen_after:?}"));
    assert_eq!(account.session, "account.session-1");
    assert!(
        account
            .cookies
            .as_str()
            .unwrap_or_default()
            .contains(&format!("acct_tok={acct_canary}")),
        "account pool lost its cookie across resume: {account:?}"
    );

    let imported = seen_after
        .iter()
        .find(|s| s.label == "imported")
        .unwrap_or_else(|| panic!("missing imported resumed request: {seen_after:?}"));
    assert_eq!(imported.session, "imported.session-1");
    let imp_cookies = imported.cookies.as_str().unwrap_or_default();
    assert!(
        imp_cookies.contains(&format!("from_file={file_canary}"))
            && imp_cookies.contains(&format!("extra_tok={extra_canary}")),
        "imported pool lost state_file or updated cookies across resume: {imported:?}"
    );

    let leaks = canaries
        .leaks(&[goodfetch_test_support::Output::Path(env.home())])
        .unwrap();
    assert!(
        leaks.is_empty(),
        "resumed pool Session cookies leaked plaintext onto disk: {leaks:?}"
    );
}

/// Reads `(position, retired_because)` rows for `pool` from `pool_sessions`
/// in `run_id`'s run file.
fn pool_session_rows_for(env: &TestEnv, run_id: &str, pool: &str) -> Vec<(i64, Option<String>)> {
    let conn = crate::run_file(env, run_id);
    let mut stmt = conn
        .prepare_cached(
            "SELECT position, retired_because FROM pool_sessions WHERE pool = ?1 ORDER BY position",
        )
        .unwrap();
    stmt.query_map([pool], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Reads `(username, password)` of the `login/3` task (`3.login.test`) from
/// `proving_ground`'s `/tasks` endpoint.
fn login3_credentials(proving_ground: &ProvingGround) -> (String, String) {
    let url = format!("http://{}/tasks", proving_ground.address());
    let body = ureq::get(&url)
        .call()
        .expect("GET /tasks succeeds")
        .into_body()
        .read_to_string()
        .expect("GET /tasks body reads");
    let parsed: Value = serde_json::from_str(&body).unwrap();
    let account = &parsed["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "login/3")
        .expect("login/3 task listed")["account"];
    (
        account["username"].as_str().unwrap().to_owned(),
        account["password"].as_str().unwrap().to_owned(),
    )
}

/// A `browser_fetch` Label pool Session that acquires a `Set-Cookie` login
/// during a redirect hop (`POST /login` -> `302 /account`) persists that
/// cookie in `pool_session_state` and reopens with it on `run.resume`,
/// serving subsequent protected order pages on `browser_fetch` without
/// needing a Human pause (ADRs 0002, 0056, 0093; #1615).
///
/// Covers: `story:6-255`
#[test]
fn browser_fetch_pool_session_keeps_set_cookie_across_crawl_resume() {
    const LOGIN_HOST: &str = "3.login.test";
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let (username, password) = login3_credentials(&proving_ground);
    let form_body =
        data_encoding::BASE64.encode(format!("username={username}&password={password}").as_bytes());

    let mut run_settings = settings(&proving_ground, "browser_fetch");
    run_settings["run_state"] = json!({ "durability": "full" });
    run_settings["crawl"] = json!({ "handler": { "concurrency": 1 } });
    run_settings["session"]["recovery"] = json!({ "human_pause": false });

    let labels = json!({
        "account": { "settings": { "session": { "source": null } } },
    });
    let seeds = [
        json!({
            "url": proving_ground.url(LOGIN_HOST, "/login"),
            "label": "account",
            "method": "POST",
            "headers": { "Content-Type": "application/x-www-form-urlencoded" },
            "body": form_body,
        }),
        json!({
            "url": proving_ground.url(LOGIN_HOST, "/account/orders/O-01"),
            "label": "account",
        }),
        json!({
            "url": proving_ground.url(LOGIN_HOST, "/account/orders/O-02"),
            "label": "account",
        }),
    ];
    let run_id = "bfetch-pool-resume-set-cookie";

    // Phase 1: complete Request 1 (POST /login setting `Set-Cookie`), then kill
    // as soon as Request 2 arrives (before answering Request 2).
    let mut killed = engine(&env);
    killed.send(&json!({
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
    let mut seen_before = 0_usize;
    while seen_before < 2 {
        let message = killed.next().expect("engine open before kill");
        if message["method"] == "crawl_request.handle" {
            seen_before += 1;
            if seen_before == 1 {
                killed.send(&json!({
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {},
                }));
            }
        }
    }
    killed.kill();

    // Phase 2: resume; both protected order pages must load on browser_fetch
    // without redirecting to `/login`.
    let mut resumed = engine(&env);
    resumed.send(&json!({
        "jsonrpc": "2.0",
        "id": "resume",
        "method": "run.resume",
        "params": { "run_id": run_id, "settings": run_settings },
    }));
    let mut handled_after = Vec::new();
    let mut finish_sent = false;
    let finished = loop {
        let message = resumed.next().expect("resumed engine open");
        if message["id"] == "resume" {
            assert!(
                message.get("error").is_none(),
                "run.resume failed: {message}"
            );
            if !finish_sent {
                finish_sent = true;
                resumed.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "finish",
                    "method": "run.finish",
                    "params": { "run_id": run_id },
                }));
            }
        } else if message["id"] == "finish" {
            assert!(
                message.get("error").is_none(),
                "run.finish failed: {message}"
            );
            break message;
        } else if message["method"] == "crawl_request.handle" {
            let params = &message["params"];
            let url = params["response"]["url"]
                .as_str()
                .or_else(|| params["crawl_request"]["url"].as_str())
                .unwrap_or_default()
                .to_owned();
            handled_after.push((
                params["session"]["id"].as_str().unwrap().to_owned(),
                params["tier"].clone(),
                url,
            ));
            resumed.send(&json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": {},
            }));
        }
    };
    assert!(resumed.finished());
    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(
        handled_after.len(),
        2,
        "resumed browser_fetch pages: {handled_after:?}"
    );
    assert_eq!(handled_after[0].0, "account.session-1");
    assert_eq!(handled_after[0].1, json!("browser_fetch"));
    assert!(
        handled_after[0].2.ends_with("/account/orders/O-01"),
        "expected O-01 with restored Set-Cookie, got: {:?}",
        handled_after[0]
    );
    assert_eq!(handled_after[1].0, "account.session-1");
    assert_eq!(handled_after[1].1, json!("browser_fetch"));
    assert!(
        handled_after[1].2.ends_with("/account/orders/O-02"),
        "expected O-02 with restored Set-Cookie, got: {:?}",
        handled_after[1]
    );
}

/// Labels declaring `saved_identity`, `state_file`, and `cookie_header` as
/// their `session.source` each open their own pool's Sessions from that source,
/// keeping every Label's cookies isolated from the other Labels and from the
/// Run's anonymous pool (ADRs 0056 and 0093; #1615).
///
/// Covers: `story:5-136`, `setting:session.source`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test writes a temporary state_file outside any async worker"
)]
fn label_session_source_opens_from_saved_identity_state_file_and_cookie_header() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut canaries = goodfetch_test_support::Canaries::new(env.seed());
    let header_canary = canaries
        .plant(goodfetch_test_support::SecretKind::TypedPassword)
        .value()
        .to_owned();
    let mut engine = engine(&env);
    import_saved_identity(&mut engine, "import-alice", "alice", "who=saved_alice");

    let state_dir = tempfile::tempdir().unwrap();
    let state_path = state_dir.path().join("state.json");
    std::fs::write(
        &state_path,
        serde_json::to_vec(&json!({
            "cookies": [{
                "name": "who",
                "value": "state_file_bob",
                "domain": HOST,
                "path": "/",
            }],
            "origins": [],
        }))
        .unwrap(),
    )
    .unwrap();

    let mut run_settings = settings(&proving_ground, "browser");
    run_settings["crawl"] = json!({ "handler": { "concurrency": 1 } });

    let set = |_: &str, _: usize| None;
    let mut seen = Vec::new();
    let finished = crawl_declaring(
        &mut engine,
        "label-sources-three-kinds",
        &[
            seed(&proving_ground, "/corpus/article?n=1", "saved"),
            seed(&proving_ground, "/corpus/article?n=2", "file"),
            seed(&proving_ground, "/corpus/article?n=3", "header"),
            seed(&proving_ground, "/corpus/article?n=4", "public"),
        ],
        &json!({
            "saved": {
                "settings": {
                    "session": {
                        "source": { "kind": "saved_identity", "name": "alice" }
                    }
                }
            },
            "file": {
                "settings": {
                    "session": {
                        "source": {
                            "kind": "state_file",
                            "path": state_path,
                            "domains": [HOST],
                        }
                    }
                }
            },
            "header": {
                "settings": {
                    "session": {
                        "source": {
                            "kind": "cookie_header",
                            "header": format!("who={header_canary}"),
                            "domain": HOST,
                        }
                    }
                }
            },
            "public": {},
        }),
        &run_settings,
        &mut handler(&mut seen, &set),
    );
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(seen.len(), 4, "{seen:?}");
    assert_eq!(
        &seen[0..3],
        &[
            served("saved", "saved.session-1", "browser", "who=saved_alice"),
            served("file", "file.session-1", "browser", "who=state_file_bob"),
            served(
                "header",
                "header.session-1",
                "browser",
                &format!("who={header_canary}")
            ),
        ]
    );
    assert_eq!(seen[3].label, "public");
    assert!(
        seen[3].session.starts_with("session-"),
        "public Label must use the Run pool, got: {:?}",
        seen[3]
    );
    assert_eq!(seen[3].tier, json!("browser"));
    assert_eq!(seen[3].cookies, json!(""));

    let leaks = canaries
        .leaks(&[goodfetch_test_support::Output::Path(env.home())])
        .unwrap();
    assert!(
        leaks.is_empty(),
        "Label cookie_header secret leaked plaintext onto disk: {leaks:?}"
    );
}

/// A Label declaring `installed_browser` as its `session.source` imports
/// cookies from that closed non-default Chromium profile over CDP and opens
/// its pool's Sessions with those cookies while keeping the Run's pool clean
/// (ADRs 0056 and 0093; #1615).
///
/// Covers: `story:5-136`, `setting:session.source`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test prepares a temporary Chromium profile directory outside any async worker"
)]
fn label_session_source_opens_from_installed_browser() {
    let env = TestEnv::new();
    prepare_macos_profile_keychain(&env);
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let executable = chrome_for_testing(&cache);

    let source_profile = tempfile::tempdir().unwrap();
    let prefs = source_profile.path().join("Default").join("Preferences");
    std::fs::create_dir_all(prefs.parent().unwrap()).unwrap();
    std::fs::write(&prefs, r#"{"intl":{"accept_languages":"en-US"}}"#).unwrap();
    std::fs::write(source_profile.path().join("Last Version"), "135.0.0.0").unwrap();

    // Seed a persistent cookie into `source_profile` using real Chrome for
    // Testing, then finish that Run cleanly so the profile lock is released.
    {
        let mut seeder = engine(&env);
        let resolve: serde_json::Map<String, Value> = proving_ground
            .description()
            .resolve
            .iter()
            .map(|(host, address)| (host.clone(), json!([address])))
            .collect();
        let collie_settings = json!({
            "network": { "resolve": resolve },
            "egress": { "private_ranges": resolve.keys().collect::<Vec<_>>() },
        });
        let started = seeder.ask(
            "seed-start",
            "run.start",
            &json!({ "run_id": "seed-installed-profile", "settings": collie_settings }),
        );
        assert!(started.get("error").is_none(), "{started}");
        let opened = seeder.ask(
            "seed-session",
            "run.new_session",
            &json!({
                "run_id": "seed-installed-profile",
                "source": {
                    "kind": "profile_directory",
                    "path": source_profile.path(),
                    "browser": "chromium",
                    "domains": [HOST],
                }
            }),
        );
        assert!(opened.get("error").is_none(), "{opened}");
        let sid = opened["result"]["session_id"].as_str().unwrap();
        let added = seeder.ask(
            "seed-cookies",
            "session.add_cookies",
            &json!({
                "session_id": sid,
                "cookies": [{
                    "name": "who",
                    "value": "installed_dave",
                    "domain": HOST,
                    "path": "/",
                    "expires": "2030-01-01T00:00:00Z",
                }]
            }),
        );
        assert!(added.get("error").is_none(), "{added}");
        let finished = seeder.ask(
            "seed-finish",
            "run.finish",
            &json!({ "run_id": "seed-installed-profile" }),
        );
        assert!(finished.get("error").is_none(), "{finished}");
        assert!(seeder.finished());
    }

    let mut crawl_engine = engine(&env);
    let mut run_settings = settings(&proving_ground, "browser");
    run_settings["crawl"] = json!({ "handler": { "concurrency": 1 } });

    let set = |_: &str, _: usize| None;
    let mut seen = Vec::new();
    let finished = crawl_declaring(
        &mut crawl_engine,
        "label-source-installed-browser",
        &[
            seed(&proving_ground, "/corpus/article?n=1", "installed"),
            seed(&proving_ground, "/corpus/article?n=2", "public"),
        ],
        &json!({
            "installed": {
                "settings": {
                    "session": {
                        "source": {
                            "kind": "installed_browser",
                            "browser": "chromium",
                            "path": source_profile.path(),
                            "executable": executable,
                            "domains": [HOST],
                        }
                    }
                }
            },
            "public": {},
        }),
        &run_settings,
        &mut handler(&mut seen, &set),
    );
    assert!(crawl_engine.finished());

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(
        seen[0],
        served(
            "installed",
            "installed.session-1",
            "browser",
            "who=installed_dave"
        )
    );
    assert_eq!(seen[1].label, "public");
    assert!(
        seen[1].session.starts_with("session-"),
        "public Label must use the Run pool, got: {:?}",
        seen[1]
    );
    assert_eq!(seen[1].tier, json!("browser"));
    assert_eq!(seen[1].cookies, json!(""));
}

/// A Label declaring `running_browser` as its `session.source` discovers the
/// browser's `DevToolsActivePort`, opens its pool's Session on that Borrowed
/// browser, raises a Human pause rather than `Retire` on a 403 `ip_block`,
/// and stays isolated from a non-exempt Label in the same crawl (ADRs 0056,
/// 0088, 0093; #1615).
///
/// Covers: `story:5-136`, `story:6-254`, `setting:session.source`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test prepares a debugged browser user-data directory outside any async worker"
)]
fn label_session_source_opens_from_running_browser_and_raises_human_pause_without_retire() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let debugged_profile = env.home().join("running-browser-label-profile");
    std::fs::create_dir_all(&debugged_profile).expect("running browser profile directory");
    let host_ip = &proving_ground.description().resolve[HOST];
    let host_rule = format!("--host-resolver-rules=MAP {HOST} {host_ip}");
    let debugged =
        chrome_for_testing_debugged(&env, &cache, &debugged_profile, &[host_rule.as_str()])
            .expect("debugged Chrome for Testing starts and writes DevToolsActivePort");
    let mut engine = cli_engine(&env);

    let mut run_settings = settings(&proving_ground, "browser");
    run_settings["session"]["pool"]["max_uses"] = json!(1);

    let set_cookie = |label: &str, served_count: usize| match (label, served_count) {
        ("running", 0) => Some("who=running_eve".to_owned()),
        ("public", 3) => Some("who=public".to_owned()),
        _ => None,
    };

    let (finished, pauses, seen) = crawl_answering_pauses(
        &mut engine,
        "label-source-running-browser",
        &[
            seed(&proving_ground, "/corpus/article?n=1", "running"),
            seed(&proving_ground, "/corpus/ip-block", "running"),
            seed(&proving_ground, "/corpus/article?n=2", "running"),
            seed(&proving_ground, "/corpus/article?n=3", "public"),
            seed(&proving_ground, "/corpus/ip-block", "public"),
            seed(&proving_ground, "/corpus/vendor-script", "public"),
        ],
        &json!({
            "running": {
                "settings": {
                    "session": {
                        "source": {
                            "kind": "running_browser",
                            "browser": "chromium",
                            "path": debugged_profile,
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
    let _ = debugged.process.stop();

    assert_eq!(pauses.len(), 1, "expected 1 Human pause: {pauses:?}");
    assert_eq!(
        pauses[0]["raised_by"],
        json!({ "by": "engine", "step": "challenge_ladder" })
    );
    let running_sessions: std::collections::BTreeSet<&str> = seen
        .iter()
        .filter(|entry| entry.label == "running")
        .map(|entry| entry.session.as_str())
        .collect();
    let running_last_cookie = seen
        .iter()
        .rfind(|entry| entry.label == "running")
        .map(|entry| entry.cookies.clone());
    let public_entries: Vec<&Served> = seen
        .iter()
        .filter(|entry| entry.label == "public")
        .collect();
    assert_eq!(public_entries.len(), 2, "seen: {seen:?}");
    assert_ne!(public_entries[0].session, public_entries[1].session);
    assert_eq!(
        (
            running_sessions,
            running_last_cookie,
            public_entries[0].cookies.clone(),
            public_entries[1].cookies.clone(),
            &finished["result"]["lifecycle"],
        ),
        (
            ["running.session-1"].into(),
            Some(json!("who=running_eve")),
            json!("who=public"),
            json!(""),
            &json!("finished"),
        ),
        "seen: {seen:?}"
    );
    assert_eq!(
        pool_session_rows_for(&env, "label-source-running-browser", "running"),
        vec![(1, None)],
        "running_browser Borrowed Label pool must never Retire its Session"
    );
}

/// A `cdp_url` (Borrowed) Label pool running on `browser_fetch` escalates a
/// retiring 403 `ip_block` to the browser and raises a `challenge_ladder`
/// Human pause rather than `Retire`, keeping one unretired Session row in
/// `pool_sessions` (ADRs 0056 and 0088; #1615).
///
/// Covers: `story:6-254`, `setting:session.source`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test prepares a debugged browser user-data directory outside any async worker"
)]
fn borrowed_cdp_url_on_browser_fetch_raises_human_pause_rather_than_retire() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let debugged_profile = env.home().join("debugged-borrowed-bfetch-profile");
    std::fs::create_dir_all(&debugged_profile).expect("debugged profile directory");
    let host_ip = &proving_ground.description().resolve[HOST];
    let host_rule = format!("--host-resolver-rules=MAP {HOST} {host_ip}");
    let debugged =
        chrome_for_testing_debugged(&env, &cache, &debugged_profile, &[host_rule.as_str()])
            .expect("debugged Chrome for Testing starts");
    let mut engine = cli_engine(&env);

    let mut run_settings = settings(&proving_ground, "browser_fetch");
    run_settings["session"]["pool"]["max_uses"] = json!(1);

    let no_cookie = |_: &str, _: usize| None;
    let (finished, pauses, seen) = crawl_answering_pauses(
        &mut engine,
        "exempt-borrowed-bfetch",
        &[
            seed(&proving_ground, "/corpus/article?n=1", "borrowed"),
            seed(&proving_ground, "/corpus/ip-block", "borrowed"),
            seed(&proving_ground, "/corpus/article?n=2", "borrowed"),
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
        }),
        &run_settings,
        &no_cookie,
    );
    assert!(engine.finished());
    let _ = debugged.process.stop();

    assert_eq!(
        pauses.len(),
        1,
        "expected 1 challenge_ladder Human pause on browser_fetch ip_block: {pauses:?}"
    );
    assert_eq!(
        pauses[0]["raised_by"],
        json!({ "by": "engine", "step": "challenge_ladder" })
    );
    let borrowed_sessions: std::collections::BTreeSet<&str> =
        seen.iter().map(|entry| entry.session.as_str()).collect();
    assert_eq!(
        borrowed_sessions,
        ["borrowed.session-1"].into(),
        "cdp_url Borrowed Session must never rotate or retire: {seen:?}"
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
    assert_eq!(
        pool_session_rows_for(&env, "exempt-borrowed-bfetch", "borrowed"),
        vec![(1, None)],
        "cdp_url Borrowed Label pool must never Retire its Session on browser_fetch"
    );
}

/// A Label declaring `cookie_header` seals its secret under `RunKeys` in
/// `labels.sealed_declaration` while storing only `[REDACTED]` in plaintext
/// `labels.declaration`: across `run.resume` (without redeclaring labels) and
/// pool Session retirement (`max_uses: 1`), replacement Sessions still receive
/// the real `cookie_header` secret while zero plaintext leaks onto disk
/// (ADRs 0015, 0056, 0093; #1615).
///
/// Covers: `story:5-136`, `story:6-255`, `setting:session.source`
#[test]
fn label_cookie_header_survives_resume_replacement_sessions_and_never_leaks_on_disk() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut canaries = goodfetch_test_support::Canaries::new(env.seed());
    let header_canary = canaries
        .plant(goodfetch_test_support::SecretKind::TypedPassword)
        .value()
        .to_owned();

    let mut run_settings = settings(&proving_ground, "browser");
    run_settings["run_state"] = json!({ "durability": "full" });
    run_settings["crawl"] = json!({ "handler": { "concurrency": 1 } });
    run_settings["session"]["pool"]["max_uses"] = json!(1);

    let labels = json!({
        "header": {
            "settings": {
                "session": {
                    "source": {
                        "kind": "cookie_header",
                        "header": format!("who={header_canary}"),
                        "domain": HOST,
                    }
                }
            }
        }
    });
    let seeds = [
        seed(&proving_ground, "/corpus/article?n=1", "header"),
        seed(&proving_ground, "/corpus/article?n=2", "header"),
        seed(&proving_ground, "/corpus/article?n=3", "header"),
    ];
    let run_id = "label-cookie-header-sealed-resume";

    // Phase 1: complete request 1 (`header.session-1`, which retires at
    // `max_uses: 1`), then kill as soon as request 2 arrives.
    let mut killed = engine(&env);
    killed.send(&json!({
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
    let mut seen_before = 0_usize;
    while seen_before < 2 {
        let message = killed.next().expect("engine open before kill");
        if message["method"] == "crawl_request.handle" {
            seen_before += 1;
            if seen_before == 1 {
                killed.send(&json!({
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {},
                }));
            }
        }
    }
    killed.kill();

    // Verify `labels.declaration` is redacted and `labels.sealed_declaration`
    // is populated in SQLite before resuming.
    {
        let conn = crate::run_file(&env, run_id);
        let (decl, sealed): (String, Option<Vec<u8>>) = conn
            .prepare_cached(
                "SELECT declaration, sealed_declaration FROM labels WHERE name = 'header'",
            )
            .unwrap()
            .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap();
        assert!(
            !decl.contains(&header_canary) && decl.contains("[REDACTED]"),
            "labels.declaration must redact cookie_header: {decl}"
        );
        assert!(
            sealed.is_some(),
            "labels.sealed_declaration must hold sealed cookie_header"
        );
    }

    // Phase 2: resume without redeclaring Labels; replacement Sessions
    // (`header.session-2`, `header.session-3`) must open with the real
    // unsealed `cookie_header`.
    let mut resumed = engine(&env);
    resumed.send(&json!({
        "jsonrpc": "2.0",
        "id": "resume",
        "method": "run.resume",
        "params": { "run_id": run_id, "settings": run_settings },
    }));
    let mut seen_after = Vec::new();
    let mut eval_calls = 0_u64;
    let mut finish_sent = false;
    let finished = loop {
        let message = resumed.next().expect("resumed engine open");
        if message["id"] == "resume" {
            assert!(
                message.get("error").is_none(),
                "run.resume failed: {message}"
            );
            if !finish_sent {
                finish_sent = true;
                resumed.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "finish",
                    "method": "run.finish",
                    "params": { "run_id": run_id },
                }));
            }
        } else if message["id"] == "finish" {
            assert!(
                message.get("error").is_none(),
                "run.finish failed: {message}"
            );
            break message;
        } else if message["method"] == "crawl_request.handle" {
            let handle = &message["params"];
            let session = handle["session"]["id"].as_str().unwrap().to_owned();
            eval_calls += 1;
            let eval_id = format!("eval-{eval_calls}");
            resumed.send(&json!({
                "jsonrpc": "2.0",
                "id": eval_id,
                "method": "page.evaluate",
                "params": {
                    "page_id": handle["page_id"],
                    "function": "() => document.cookie",
                },
            }));
            let cookies = loop {
                let reply = resumed.next().expect("eval reply");
                if reply["id"] == eval_id {
                    assert!(reply.get("error").is_none(), "{reply}");
                    break reply["result"]["value"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                }
            };
            seen_after.push((session, cookies));
            resumed.send(&json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": {},
            }));
        }
    };
    assert!(resumed.finished());
    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(seen_after.len(), 2, "resumed requests: {seen_after:?}");
    let expected_cookie = format!("who={header_canary}");
    for (session, cookies) in &seen_after {
        assert!(
            cookies.contains(&expected_cookie),
            "replacement Session `{session}` lost unsealed cookie_header across resume: {cookies:?}"
        );
    }
    assert_ne!(
        seen_after[0].0, seen_after[1].0,
        "max_uses=1 must open a fresh replacement Session after resume: {seen_after:?}"
    );

    let leaks = canaries
        .leaks(&[goodfetch_test_support::Output::Path(env.home())])
        .unwrap();
    assert!(
        leaks.is_empty(),
        "cookie_header leaked plaintext onto disk across crawl + resume: {leaks:?}"
    );
}

/// An `installed_browser` Label pool persists its imported `locale`
/// (`intl.accept_languages`) and `machine_binding` alongside its cookies in
/// `pool_session_state`: across `run.resume` on the same machine (even after
/// deleting the source profile directory) the reopened browser keeps `fr-FR`,
/// and resuming on a different machine over direct egress refuses the
/// machine-bound Session with `session_bound_to_machine` (ADRs 0056, 0093;
/// #1615).
///
/// Covers: `story:5-136`, `story:6-255`, `setting:session.source`, `error:session_bound_to_machine`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test prepares/removes a Chromium profile and mutates machine-id outside async workers"
)]
fn installed_browser_label_preserves_locale_and_machine_binding_across_resume() {
    let env = TestEnv::new();
    prepare_macos_profile_keychain(&env);
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let executable = chrome_for_testing(&cache);

    let source_profile = tempfile::tempdir().unwrap();
    let prefs = source_profile.path().join("Default").join("Preferences");
    std::fs::create_dir_all(prefs.parent().unwrap()).unwrap();
    std::fs::write(&prefs, r#"{"intl":{"accept_languages":"fr-FR,fr;q=0.9"}}"#).unwrap();
    std::fs::write(source_profile.path().join("Last Version"), "135.0.0.0").unwrap();

    // Seed a persistent cookie into `source_profile`, then finish cleanly.
    {
        let mut seeder = engine(&env);
        let resolve: serde_json::Map<String, Value> = proving_ground
            .description()
            .resolve
            .iter()
            .map(|(host, address)| (host.clone(), json!([address])))
            .collect();
        let collie_settings = json!({
            "network": { "resolve": resolve },
            "egress": { "private_ranges": resolve.keys().collect::<Vec<_>>() },
        });
        let started = seeder.ask(
            "seed-start",
            "run.start",
            &json!({ "run_id": "seed-installed-fr", "settings": collie_settings }),
        );
        assert!(started.get("error").is_none(), "{started}");
        let opened = seeder.ask(
            "seed-session",
            "run.new_session",
            &json!({
                "run_id": "seed-installed-fr",
                "source": {
                    "kind": "profile_directory",
                    "path": source_profile.path(),
                    "browser": "chromium",
                    "domains": [HOST],
                }
            }),
        );
        assert!(opened.get("error").is_none(), "{opened}");
        let sid = opened["result"]["session_id"].as_str().unwrap();
        let added = seeder.ask(
            "seed-cookies",
            "session.add_cookies",
            &json!({
                "session_id": sid,
                "cookies": [{
                    "name": "who",
                    "value": "installed_fr_resume",
                    "domain": HOST,
                    "path": "/",
                    "expires": "2030-01-01T00:00:00Z",
                }]
            }),
        );
        assert!(added.get("error").is_none(), "{added}");
        let finished = seeder.ask(
            "seed-finish",
            "run.finish",
            &json!({ "run_id": "seed-installed-fr" }),
        );
        assert!(finished.get("error").is_none(), "{finished}");
        assert!(seeder.finished());
    }

    let mut run_settings = settings(&proving_ground, "browser");
    run_settings["run_state"] = json!({ "durability": "full" });
    run_settings["crawl"] = json!({ "handler": { "concurrency": 1 } });

    let labels = json!({
        "installed": {
            "settings": {
                "session": {
                    "source": {
                        "kind": "installed_browser",
                        "browser": "chromium",
                        "path": source_profile.path(),
                        "executable": executable,
                        "domains": [HOST],
                    }
                }
            }
        }
    });
    let seeds = [
        seed(&proving_ground, "/corpus/article?n=1", "installed"),
        seed(&proving_ground, "/corpus/article?n=2", "installed"),
        seed(&proving_ground, "/corpus/article?n=3", "installed"),
    ];
    let run_id = "installed-browser-locale-binding-resume";

    // Phase 1: run request 1 and verify `fr-FR` + cookie, then kill when
    // request 2 arrives.
    let mut killed1 = engine(&env);
    killed1.send(&json!({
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
    let mut seen1 = 0_usize;
    let mut phase1_info = None;
    while seen1 < 2 {
        let message = killed1.next().expect("engine open in phase 1");
        if message["method"] == "crawl_request.handle" {
            seen1 += 1;
            if seen1 == 1 {
                let page_id = &message["params"]["page_id"];
                killed1.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "eval-p1",
                    "method": "page.evaluate",
                    "params": {
                        "page_id": page_id,
                        "function": "() => ({ cookie: document.cookie, lang: navigator.language })",
                    },
                }));
                let info = loop {
                    let reply = killed1.next().expect("eval-p1 reply");
                    if reply["id"] == "eval-p1" {
                        assert!(reply.get("error").is_none(), "{reply}");
                        break reply["result"]["value"].clone();
                    }
                };
                phase1_info = Some(info);
                killed1.send(&json!({
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {},
                }));
            }
        }
    }
    killed1.kill();
    let phase1_info = phase1_info.expect("phase 1 evaluated");
    assert_eq!(phase1_info["lang"], json!("fr-FR"), "{phase1_info}");
    assert!(
        phase1_info["cookie"]
            .as_str()
            .unwrap_or_default()
            .contains("who=installed_fr_resume"),
        "{phase1_info}"
    );

    // Delete the source Chromium profile on disk so resume MUST restore from
    // sealed `pool_session_state`.
    drop(source_profile);

    // Phase 2 (same machine): resume, handle request 2, confirm `fr-FR` and
    // cookie survived, then kill when request 3 arrives.
    let mut killed2 = engine(&env);
    killed2.send(&json!({
        "jsonrpc": "2.0",
        "id": "resume-p2",
        "method": "run.resume",
        "params": { "run_id": run_id, "settings": run_settings },
    }));
    let mut seen2 = 0_usize;
    let mut phase2_info = None;
    while seen2 < 2 {
        let message = killed2.next().expect("engine open in phase 2");
        if message["id"] == "resume-p2" {
            assert!(
                message.get("error").is_none(),
                "phase 2 run.resume failed: {message}"
            );
        } else if message["method"] == "crawl_request.handle" {
            seen2 += 1;
            if seen2 == 1 {
                let page_id = &message["params"]["page_id"];
                killed2.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "eval-p2",
                    "method": "page.evaluate",
                    "params": {
                        "page_id": page_id,
                        "function": "() => ({ cookie: document.cookie, lang: navigator.language })",
                    },
                }));
                let info = loop {
                    let reply = killed2.next().expect("eval-p2 reply");
                    if reply["id"] == "eval-p2" {
                        assert!(reply.get("error").is_none(), "{reply}");
                        break reply["result"]["value"].clone();
                    }
                };
                phase2_info = Some(info);
                killed2.send(&json!({
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {},
                }));
            }
        }
    }
    killed2.kill();
    let phase2_info = phase2_info.expect("phase 2 evaluated");
    assert_eq!(
        phase2_info["lang"],
        json!("fr-FR"),
        "resumed installed_browser pool Session lost its fr-FR locale: {phase2_info}"
    );
    assert!(
        phase2_info["cookie"]
            .as_str()
            .unwrap_or_default()
            .contains("who=installed_fr_resume"),
        "resumed installed_browser pool Session lost its cookie: {phase2_info}"
    );

    // Phase 3 (different machine over direct egress): overwrite `machine-id`
    // and resume; request 3 must fail with `session_bound_to_machine`.
    std::fs::write(env.home().join("machine-id"), "other-machine-id\n").unwrap();
    let mut mismatched = engine(&env);
    let resumed3 = mismatched.ask(
        "resume-p3",
        "run.resume",
        &json!({ "run_id": run_id, "settings": run_settings }),
    );
    assert!(resumed3.get("error").is_none(), "{resumed3}");
    let finished3 = mismatched.ask("finish-p3", "run.finish", &json!({ "run_id": run_id }));
    assert!(finished3.get("error").is_none(), "{finished3}");
    assert!(mismatched.finished());

    let mut reader = engine(&env);
    let outcomes = reader.ask(
        "outcomes-p3",
        "run.outcomes",
        &json!({ "run_id": run_id, "kinds": ["failed"] }),
    );
    assert!(reader.finished());
    let failed_codes: Vec<&str> = outcomes["result"]["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["kind"] == "failed")
        .flat_map(|o| o["errors"].as_array().into_iter().flatten())
        .filter_map(|e| e["code"].as_str())
        .collect();
    assert!(
        failed_codes.contains(&"session_bound_to_machine"),
        "mismatched machine must refuse direct-egress installed_browser pool Session with session_bound_to_machine: {outcomes}"
    );
}

/// Minimal loopback HTTP/1.1 fixture server for R3 real-Chromium persistence
/// tests: serves deterministic HTML/script/form/302 responses without external
/// dependencies (#1615).
#[expect(
    clippy::disallowed_types,
    reason = "loopback fixture server listens on raw TcpListener/AtomicBool outside the engine (ADR 0060)"
)]
struct R3FixtureServer {
    port: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    unsol_gate: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pause_nav_gate: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pause_sd_gate: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl R3FixtureServer {
    #[expect(
        clippy::disallowed_methods,
        clippy::disallowed_types,
        reason = "loopback fixture server listens on raw TcpListener/AtomicBool outside the engine (ADR 0060)"
    )]
    fn start() -> Self {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking on loopback listener");
        let port = listener.local_addr().expect("local_addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let unsol_gate = Arc::new(AtomicBool::new(false));
        let pause_nav_gate = Arc::new(AtomicBool::new(false));
        let pause_sd_gate = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let unsol_gate_t = Arc::clone(&unsol_gate);
        let pause_nav_gate_t = Arc::clone(&pause_nav_gate);
        let pause_sd_gate_t = Arc::clone(&pause_sd_gate);

        let handle = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let stop_conn = Arc::clone(&stop_thread);
                        let unsol_conn = Arc::clone(&unsol_gate_t);
                        let pnav_conn = Arc::clone(&pause_nav_gate_t);
                        let psd_conn = Arc::clone(&pause_sd_gate_t);
                        std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let mut buf = [0_u8; 8192];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            if n == 0 {
                                return;
                            }
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let first_line = req.lines().next().unwrap_or_default();
                            let path = first_line
                                .split_whitespace()
                                .nth(1)
                                .unwrap_or("/")
                                .split('?')
                                .next()
                                .unwrap_or("/");
                            let cookie_header = req
                                .lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    k.eq_ignore_ascii_case("cookie")
                                        .then(|| v.trim().to_owned())
                                })
                                .unwrap_or_default();
                            let wait_gate = |gate: &AtomicBool| {
                                while !gate.load(Ordering::Acquire)
                                    && !stop_conn.load(Ordering::Relaxed)
                                {
                                    std::thread::sleep(Duration::from_millis(10));
                                }
                            };

                            let response = match path {
                                "/inline-both" => {
                                    let body = r#"<!doctype html><html><body><script>document.cookie="inline_c=from_script; Path=/";localStorage.setItem("inline_ls","from_script");</script>inline-both</body></html>"#;
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        body.len(),
                                        body
                                    )
                                }
                                "/inline-ls-only" => {
                                    let body = r#"<!doctype html><html><body><script>localStorage.setItem("ls_only","from_ls_script");</script>inline-ls-only</body></html>"#;
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        body.len(),
                                        body
                                    )
                                }
                                "/gesture-page" => {
                                    let body = concat!(
                                        "<!doctype html><html><body>",
                                        r#"<button id="same-doc" type="button" onclick="document.cookie='click_c=same_doc; Path=/';localStorage.setItem('click_ls','same_doc');">Same</button>"#,
                                        r#"<input id="text-field" type="text" oninput="localStorage.setItem('fill_ls', this.value);" />"#,
                                        r#"<form method="POST" action="/form-login"><button id="submit-btn" type="submit">Submit</button></form>"#,
                                        "</body></html>",
                                    );
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        body.len(),
                                        body
                                    )
                                }
                                "/iframe-host" => {
                                    let body = r#"<!doctype html><html><body><iframe id="child" src="/iframe-child" style="width:400px;height:300px;border:0"></iframe></body></html>"#;
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        body.len(),
                                        body
                                    )
                                }
                                "/iframe-child" => {
                                    let body = concat!(
                                        "<!doctype html><html><body>",
                                        r#"<input id="if-fill" type="text" oninput="document.cookie='if_fill_c='+this.value+'; Path=/';localStorage.setItem('if_fill_ls',this.value);" />"#,
                                        r#"<input id="if-clear" type="text" value="preset" oninput="if(this.value===''){document.cookie='if_clear_c=cleared; Path=/';localStorage.setItem('if_clear_ls','cleared');}" />"#,
                                        r#"<input id="if-press" type="text" oninput="document.cookie='if_press_c='+this.value+'; Path=/';localStorage.setItem('if_press_ls',this.value);" />"#,
                                        r#"<input id="if-file" type="file" onchange="document.cookie='if_file_c='+this.files[0].name+'; Path=/';localStorage.setItem('if_file_ls',this.files[0].name);" />"#,
                                        "</body></html>",
                                    );
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        body.len(),
                                        body
                                    )
                                }
                                "/unsol-redirect" => {
                                    let body = r#"<!doctype html><html><body><script>window.addEventListener("load",()=>{fetch("/unsol-gate").then(()=>{window.location.href="/unsol-dest";});});</script>redirecting</body></html>"#;
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        body.len(),
                                        body
                                    )
                                }
                                "/unsol-gate" => {
                                    wait_gate(&unsol_conn);
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\ngo"
                                        .to_owned()
                                }
                                "/unsol-dest" => {
                                    let body = r#"<!doctype html><html><body><script>document.cookie="unsol_c=alive; Path=/";localStorage.setItem("unsol_ls","alive");</script>unsol-dest</body></html>"#;
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        body.len(),
                                        body
                                    )
                                }
                                "/pause-nav-start" => {
                                    let body = r#"<!doctype html><html><body><script>window.addEventListener("load",()=>{fetch("/pause-nav-gate").then(()=>{window.location.href="/pause-nav-dest";});});</script>waiting</body></html>"#;
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        body.len(),
                                        body
                                    )
                                }
                                "/pause-nav-gate" => {
                                    wait_gate(&pnav_conn);
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\ngo"
                                        .to_owned()
                                }
                                "/pause-nav-dest" => {
                                    let body = r#"<!doctype html><html><body><script>document.cookie="pnav_c=alive; Path=/";localStorage.setItem("pnav_ls","alive");</script><div id="pause-ready">ready</div></body></html>"#;
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        body.len(),
                                        body
                                    )
                                }
                                "/pause-same-doc" => {
                                    let body = r#"<!doctype html><html><body><div id="mutated" style="display:none">mutated</div><script>window.addEventListener("load",()=>{fetch("/pause-sd-gate").then(()=>{document.cookie="psd_c=alive; Path=/";localStorage.setItem("psd_ls","alive");document.getElementById("mutated").style.display="block";});});</script></body></html>"#;
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        body.len(),
                                        body
                                    )
                                }
                                "/pause-sd-gate" => {
                                    wait_gate(&psd_conn);
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\ngo"
                                        .to_owned()
                                }
                                "/form-login" => {
                                    "HTTP/1.1 302 Found\r\nSet-Cookie: form_c=from_form; Path=/; HttpOnly\r\nLocation: /after-form\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                        .to_owned()
                                }
                                "/after-form" => {
                                    let body = "<!doctype html><html><body>after-form</body></html>";
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        body.len(),
                                        body
                                    )
                                }
                                "/redirect-cookie" => {
                                    "HTTP/1.1 302 Found\r\nSet-Cookie: redir_tok=from_302; Path=/; HttpOnly\r\nLocation: /redirect-dest\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                        .to_owned()
                                }
                                "/redirect-dest" => {
                                    let body = "redirect-landed";
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        body.len(),
                                        body
                                    )
                                }
                                "/check-http-cookie" => {
                                    let body = format!("seen:{cookie_header}");
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nX-Seen-Cookie: {cookie_header}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        body.len(),
                                        body
                                    )
                                }
                                _ => {
                                    let body = "<!doctype html><html><body>ready</body></html>";
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        body.len(),
                                        body
                                    )
                                }
                            };
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.flush();
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            stop,
            unsol_gate,
            pause_nav_gate,
            pause_sd_gate,
            handle: Some(handle),
        }
    }

    fn url(&self, host: &str, path: &str) -> String {
        format!("http://{host}:{}{path}", self.port)
    }

    fn release_unsol(&self) {
        self.unsol_gate
            .store(true, std::sync::atomic::Ordering::Release);
    }

    fn release_pause_nav(&self) {
        self.pause_nav_gate
            .store(true, std::sync::atomic::Ordering::Release);
    }

    fn release_pause_sd(&self) {
        self.pause_sd_gate
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

impl Drop for R3FixtureServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Real-Chromium end-to-end persistence across `kill` + `run.resume` for every
/// R3 mutation path without needing a follow-up `World::Main` `page.evaluate`:
/// - Inline `<script>` on page load writing `document.cookie` + `localStorage`
///   and `localStorage`-only (no HTTP `Set-Cookie`).
/// - `World::Isolated` `page.evaluate` writing `document.cookie` + `localStorage`.
/// - Handler gestures: `locator.click` mutating same-document state, text
///   `locator.fill` triggering `oninput`, and `locator.click` submitting a form
///   with a 302 `HttpOnly` `Set-Cookie` redirect.
/// - `page.request` hitting `302 Set-Cookie` -> `200` (no `Set-Cookie` on 200).
///
/// Covers: `story:6-255`, `story:5-136`
#[test]
fn label_pool_persists_inline_script_isolated_eval_gestures_and_302_request_across_resume() {
    const LOCAL_HOST: &str = "r3.local.test";
    let env = TestEnv::new();
    let server = R3FixtureServer::start();

    let run_settings = json!({
        "network": { "resolve": { LOCAL_HOST: ["127.0.0.1"] } },
        "egress": { "private_ranges": [LOCAL_HOST, "127.0.0.1/32"] },
        "fetch": { "tier": "browser" },
        "session": { "pool": { "max_size": 1 } },
        "run_state": { "durability": "full" },
        "crawl": { "handler": { "concurrency": 1 } },
    });

    let labels = json!({
        "inline_both": { "settings": { "session": { "source": null } } },
        "inline_ls": { "settings": { "session": { "source": null } } },
        "iso_eval": { "settings": { "session": { "source": null } } },
        "gestures": { "settings": { "session": { "source": null } } },
        "req302": { "settings": { "session": { "source": null } } },
    });
    let seeds = [
        // Phase 1 (5 requests mutated before kill):
        json!({ "url": server.url(LOCAL_HOST, "/inline-both"), "label": "inline_both" }),
        json!({ "url": server.url(LOCAL_HOST, "/inline-ls-only"), "label": "inline_ls" }),
        json!({ "url": server.url(LOCAL_HOST, "/read?phase=1-iso"), "label": "iso_eval" }),
        json!({ "url": server.url(LOCAL_HOST, "/gesture-page"), "label": "gestures" }),
        json!({ "url": server.url(LOCAL_HOST, "/read?phase=1-req"), "label": "req302" }),
        // Phase 2 (5 verification requests after `kill` + `run.resume`):
        json!({ "url": server.url(LOCAL_HOST, "/read?phase=2-both"), "label": "inline_both" }),
        json!({ "url": server.url(LOCAL_HOST, "/read?phase=2-ls"), "label": "inline_ls" }),
        json!({ "url": server.url(LOCAL_HOST, "/read?phase=2-iso"), "label": "iso_eval" }),
        json!({ "url": server.url(LOCAL_HOST, "/read?phase=2-gest"), "label": "gestures" }),
        json!({ "url": server.url(LOCAL_HOST, "/read?phase=2-req"), "label": "req302" }),
    ];
    let run_id = "r3-all-mutation-paths-resume";

    let call_sync = |eng: &mut Attached, id: &str, method: &str, params: &Value| -> Value {
        eng.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        loop {
            let reply = eng.next().expect("engine reply");
            if reply["id"] == id {
                assert!(reply.get("error").is_none(), "`{method}` failed: {reply}");
                return reply["result"].clone();
            }
        }
    };

    // Phase 1: complete the 5 mutation requests and kill as soon as request 6 arrives.
    let mut killed = engine(&env);
    killed.send(&json!({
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
    let mut seen_before = 0_usize;
    let mut rpc_seq = 0_u64;
    while seen_before < 6 {
        let message = killed.next().expect("engine open before kill");
        if message["method"] == "crawl_request.handle" {
            seen_before += 1;
            if seen_before == 6 {
                break;
            }
            let handle = &message["params"];
            let label = handle["crawl_request"]["label"].as_str().unwrap();
            let page_id = handle["page_id"].clone();
            match label {
                // Inline script mutations: handler does ZERO page calls!
                "inline_both" | "inline_ls" => {}
                "iso_eval" => {
                    rpc_seq += 1;
                    call_sync(
                        &mut killed,
                        &format!("p1-{rpc_seq}"),
                        "page.evaluate",
                        &json!({
                            "page_id": page_id,
                            "world": "isolated",
                            "function": "() => { document.cookie = 'iso_c=from_iso; Path=/'; localStorage.setItem('iso_ls', 'from_iso'); return 'ok'; }",
                        }),
                    );
                }
                "gestures" => {
                    rpc_seq += 1;
                    call_sync(
                        &mut killed,
                        &format!("p1-{rpc_seq}"),
                        "locator.click",
                        &json!({ "locator": { "page_id": page_id, "selector": "#same-doc" } }),
                    );
                    rpc_seq += 1;
                    call_sync(
                        &mut killed,
                        &format!("p1-{rpc_seq}"),
                        "locator.fill",
                        &json!({
                            "locator": { "page_id": page_id, "selector": "#text-field" },
                            "value": "typed_val",
                        }),
                    );
                    rpc_seq += 1;
                    call_sync(
                        &mut killed,
                        &format!("p1-{rpc_seq}"),
                        "locator.click",
                        &json!({ "locator": { "page_id": page_id, "selector": "#submit-btn" } }),
                    );
                }
                "req302" => {
                    rpc_seq += 1;
                    let resp = call_sync(
                        &mut killed,
                        &format!("p1-{rpc_seq}"),
                        "page.request",
                        &json!({
                            "page_id": page_id,
                            "url": server.url(LOCAL_HOST, "/redirect-cookie"),
                        }),
                    );
                    assert_eq!(
                        resp["status"],
                        json!(200),
                        "redirect-cookie final status: {resp}"
                    );
                }
                other => panic!("unexpected phase 1 label: {other}"),
            }
            killed.send(&json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": {},
            }));
        }
    }
    killed.kill();

    // Phase 2: resume and verify every pool Session's cookies and localStorage.
    let mut resumed = engine(&env);
    resumed.send(&json!({
        "jsonrpc": "2.0",
        "id": "resume",
        "method": "run.resume",
        "params": { "run_id": run_id, "settings": run_settings },
    }));
    let mut finish_sent = false;
    let mut results: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::new();
    let finished = loop {
        let message = resumed.next().expect("resumed engine open");
        if message["id"] == "resume" {
            assert!(
                message.get("error").is_none(),
                "run.resume failed: {message}"
            );
            if !finish_sent {
                finish_sent = true;
                resumed.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "finish",
                    "method": "run.finish",
                    "params": { "run_id": run_id },
                }));
            }
        } else if message["id"] == "finish" {
            assert!(
                message.get("error").is_none(),
                "run.finish failed: {message}"
            );
            break message;
        } else if message["method"] == "crawl_request.handle" {
            let handle = &message["params"];
            let label = handle["crawl_request"]["label"]
                .as_str()
                .unwrap()
                .to_owned();
            let page_id = handle["page_id"].clone();
            rpc_seq += 1;
            let state = call_sync(
                &mut resumed,
                &format!("p2-eval-{rpc_seq}"),
                "page.evaluate",
                &json!({
                    "page_id": page_id,
                    "function": "() => ({ cookie: document.cookie, inline_ls: localStorage.getItem('inline_ls'), ls_only: localStorage.getItem('ls_only'), iso_ls: localStorage.getItem('iso_ls'), click_ls: localStorage.getItem('click_ls'), fill_ls: localStorage.getItem('fill_ls') })",
                }),
            );
            let mut record = state["value"].clone();
            if label == "gestures" || label == "req302" {
                rpc_seq += 1;
                let check = call_sync(
                    &mut resumed,
                    &format!("p2-req-{rpc_seq}"),
                    "page.request",
                    &json!({
                        "page_id": page_id,
                        "url": server.url(LOCAL_HOST, "/check-http-cookie"),
                    }),
                );
                let seen_cookie = check["headers"]
                    .as_object()
                    .and_then(|hdrs| {
                        hdrs.iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case("x-seen-cookie"))
                            .and_then(|(_, v)| v.as_str())
                    })
                    .unwrap_or_default()
                    .to_owned();
                record["http_cookie"] = json!(seen_cookie);
            }
            results.insert(label, record);
            resumed.send(&json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": {},
            }));
        }
    };
    assert!(resumed.finished());
    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(results.len(), 5, "all 5 pools resumed: {results:?}");

    // 1a: inline `<script>` cookie + localStorage (no HTTP Set-Cookie)
    let both = &results["inline_both"];
    assert!(
        both["cookie"]
            .as_str()
            .unwrap_or_default()
            .contains("inline_c=from_script"),
        "inline_both lost document.cookie: {both}"
    );
    assert_eq!(both["inline_ls"], json!("from_script"), "{both}");

    // 1a: inline `<script>` localStorage-only (no cookie, no Set-Cookie)
    let ls_only = &results["inline_ls"];
    assert_eq!(ls_only["ls_only"], json!("from_ls_script"), "{ls_only}");

    // 1b: World::Isolated page.evaluate
    let iso = &results["iso_eval"];
    assert!(
        iso["cookie"]
            .as_str()
            .unwrap_or_default()
            .contains("iso_c=from_iso"),
        "iso_eval lost document.cookie: {iso}"
    );
    assert_eq!(iso["iso_ls"], json!("from_iso"), "{iso}");

    // 1c: Gestures (same-doc click + text fill oninput + form-submit 302 cookie)
    let gest = &results["gestures"];
    assert!(
        gest["cookie"]
            .as_str()
            .unwrap_or_default()
            .contains("click_c=same_doc"),
        "gestures lost same-doc click cookie: {gest}"
    );
    assert_eq!(gest["click_ls"], json!("same_doc"), "{gest}");
    assert_eq!(gest["fill_ls"], json!("typed_val"), "{gest}");
    assert!(
        gest["http_cookie"]
            .as_str()
            .unwrap_or_default()
            .contains("form_c=from_form"),
        "gestures lost form-submit 302 HttpOnly cookie: {gest}"
    );

    // 1d: page.request 302 Set-Cookie -> 200 (no Set-Cookie on 200)
    let req = &results["req302"];
    assert!(
        req["http_cookie"]
            .as_str()
            .unwrap_or_default()
            .contains("redir_tok=from_302"),
        "req302 lost 302 Set-Cookie across resume: {req}"
    );
}

/// Atomic 1-transaction initial sealing + fail-closed `run.resume` + clean
/// missing-KEK failure (ADR 0015; #1615):
/// - A non-sensitive crawl writes 0 `run_key` rows.
/// - A sensitive `cookie_header` crawl with a missing KEK fails `crawl.start`
///   without leaving a persisted `run.sqlite` on disk.
/// - A sensitive `cookie_header` crawl commits `run_key` and
///   `labels.sealed_declaration` atomically on start; nulling
///   `labels.sealed_declaration` makes `run.resume` fail closed instead of
///   resuming with `[REDACTED]`.
///
/// Covers: `story:5-136`, `story:6-255`, `setting:session.source`
#[test]
fn atomic_label_sealing_fail_closed_resume_and_missing_kek_start() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();

    // 1. Non-sensitive crawl creates zero `run_key` rows.
    {
        let mut eng = engine(&env);
        let run_settings = settings(&proving_ground, "http");
        let finished = crawl_declaring(
            &mut eng,
            "non-sensitive-no-run-key",
            &[seed(&proving_ground, "/corpus/article?n=1", "public")],
            &json!({ "public": {} }),
            &run_settings,
            &mut |_, _| json!({ "result": {} }),
        );
        assert!(eng.finished());
        assert_eq!(finished["result"]["lifecycle"], json!("finished"));
        let conn = crate::run_file(&env, "non-sensitive-no-run-key");
        let key_rows: i64 = conn
            .prepare_cached("SELECT COUNT(*) FROM run_key")
            .unwrap()
            .query_row([], |row| row.get(0))
            .unwrap();
        assert_eq!(
            key_rows, 0,
            "non-sensitive crawl must not create a run_key row"
        );
    }

    // 2. Sensitive crawl with missing KEK fails `crawl.start` cleanly without
    // leaving a persisted `run.sqlite` file on disk.
    {
        let mut eng = engine(&env);
        let mut missing_kek_settings = settings(&proving_ground, "http");
        missing_kek_settings["run_state"] = json!({
            "key_reference": "env:GOODFETCH_MISSING_R3_KEK_TEST",
        });
        let reply = eng.ask(
            "start-missing-kek",
            "crawl.start",
            &json!({
                "run_id": "missing-kek-atomic-run",
                "seeds": [seed(&proving_ground, "/corpus/article?n=1", "header")],
                "labels": {
                    "header": {
                        "settings": {
                            "session": {
                                "source": {
                                    "kind": "cookie_header",
                                    "header": "who=must-not-persist",
                                    "domain": HOST,
                                }
                            }
                        }
                    }
                },
                "settings": missing_kek_settings,
            }),
        );
        assert!(
            reply.get("error").is_some(),
            "crawl.start with missing KEK must fail: {reply}"
        );
        assert!(eng.finished());
        let run_db = HomeLayout::of(env.home()).run_file("missing-kek-atomic-run");
        assert!(
            !run_db.exists(),
            "failed start with missing KEK must not leave a run.sqlite on disk: {}",
            run_db.display()
        );
    }

    // 3. Sensitive crawl commits `run_key` + `labels.sealed_declaration`
    // atomically on start; nulling `sealed_declaration` makes `run.resume`
    // fail closed rather than resuming with `[REDACTED]`.
    {
        let run_id = "tampered-unsealed-label-resume";
        let mut run_settings = settings(&proving_ground, "http");
        run_settings["run_state"] = json!({ "durability": "full" });
        run_settings["crawl"] = json!({ "handler": { "concurrency": 1 } });

        let mut killed = engine(&env);
        killed.send(&json!({
            "jsonrpc": "2.0",
            "id": "start-sealed",
            "method": "crawl.start",
            "params": {
                "run_id": run_id,
                "seeds": [
                    seed(&proving_ground, "/corpus/article?n=1", "header"),
                    seed(&proving_ground, "/corpus/article?n=2", "header"),
                ],
                "labels": {
                    "header": {
                        "settings": {
                            "session": {
                                "source": {
                                    "kind": "cookie_header",
                                    "header": "who=atomic-sealed-secret",
                                    "domain": HOST,
                                }
                            }
                        }
                    }
                },
                "settings": run_settings,
            },
        }));
        loop {
            let msg = killed.next().expect("engine open before kill");
            if msg["method"] == "crawl_request.handle" {
                break;
            }
        }
        killed.kill();

        {
            let conn = crate::run_file(&env, run_id);
            let key_rows: i64 = conn
                .prepare_cached("SELECT COUNT(*) FROM run_key")
                .unwrap()
                .query_row([], |row| row.get(0))
                .unwrap();
            assert_eq!(
                key_rows, 1,
                "sensitive crawl must commit run_key atomically on start"
            );
            let (decl, sealed): (String, Option<Vec<u8>>) = conn
                .prepare_cached(
                    "SELECT declaration, sealed_declaration FROM labels WHERE name = 'header'",
                )
                .unwrap()
                .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap();
            assert!(
                decl.contains("[REDACTED]") && !decl.contains("atomic-sealed-secret"),
                "labels.declaration must redact secret: {decl}"
            );
            assert!(
                sealed.is_some(),
                "labels.sealed_declaration must be present atomically on start"
            );

            // Tamper: wipe `sealed_declaration` to simulate an unsealed row.
            conn.prepare_cached(
                "UPDATE labels SET sealed_declaration = NULL WHERE name = 'header'",
            )
            .unwrap()
            .execute([])
            .unwrap();
        }

        let mut resumed = engine(&env);
        let reply = resumed.ask(
            "resume-tampered",
            "run.resume",
            &json!({ "run_id": run_id, "settings": run_settings }),
        );
        assert!(
            reply.get("error").is_some(),
            "run.resume must fail closed when sensitive label has NULL sealed_declaration: {reply}"
        );
        assert!(resumed.finished());
    }
}

/// Real-Chromium end-to-end regression for R3 Blockers 1 & 2 across `kill` +
/// `run.resume` (ADR 0056, ADR 0092; #1615):
/// - Same-origin `<iframe>` (`frame_locator`) `locator.fill`,
///   `locator.press_sequentially`, and `locator.set_input_files`, plus
///   selector-less `isolated_probed` `locator.clear` (`ActiveGuardTarget::Context`),
///   each persisting `document.cookie` and `localStorage` across resume.
/// - Unsolicited navigation (`window.location.href` observed via
///   `page.wait_for_url` -> `judge_unjudged_once`) persisting `document.cookie`
///   and `localStorage` across resume.
/// - `page.pause` resolved by `PauseOutcome::Condition` (after navigation
///   during pause) and by `PauseOutcome::Person { HandBack }` (after a
///   same-document mutation during pause) persisting `document.cookie` and
///   `localStorage` across resume.
///
/// Covers: `story:6-255`, `story:5-136`
#[test]
fn label_pool_persists_iframe_inputs_unsolicited_nav_and_pause_across_resume() {
    const LOCAL_HOST: &str = "r4.local.test";
    let env = TestEnv::new();
    let server = R3FixtureServer::start();

    let run_settings = json!({
        "network": { "resolve": { LOCAL_HOST: ["127.0.0.1"] } },
        "egress": { "private_ranges": [LOCAL_HOST, "127.0.0.1/32"] },
        "fetch": { "tier": "browser" },
        "session": { "pool": { "max_size": 1 } },
        "run_state": { "durability": "full" },
        "crawl": { "handler": { "concurrency": 1 } },
    });

    let labels = json!({
        "if_fill": { "settings": { "session": { "source": null } } },
        "if_clear": { "settings": { "session": { "source": null } } },
        "if_press": { "settings": { "session": { "source": null } } },
        "if_file": { "settings": { "session": { "source": null } } },
        "unsol_nav": { "settings": { "session": { "source": null } } },
        "pause_nav": { "settings": { "session": { "source": null } } },
        "pause_sd": { "settings": { "session": { "source": null } } },
    });
    let seeds = [
        // Phase 1 (7 mutation requests before kill):
        json!({ "url": server.url(LOCAL_HOST, "/iframe-host?k=fill"), "label": "if_fill" }),
        json!({ "url": server.url(LOCAL_HOST, "/iframe-host?k=clear"), "label": "if_clear" }),
        json!({ "url": server.url(LOCAL_HOST, "/iframe-host?k=press"), "label": "if_press" }),
        json!({ "url": server.url(LOCAL_HOST, "/iframe-host?k=file"), "label": "if_file" }),
        json!({ "url": server.url(LOCAL_HOST, "/unsol-redirect"), "label": "unsol_nav" }),
        json!({ "url": server.url(LOCAL_HOST, "/pause-nav-start"), "label": "pause_nav" }),
        json!({ "url": server.url(LOCAL_HOST, "/pause-same-doc"), "label": "pause_sd" }),
        // Phase 2 (7 verification requests after `kill` + `run.resume`):
        json!({ "url": server.url(LOCAL_HOST, "/read?v=if_fill"), "label": "if_fill" }),
        json!({ "url": server.url(LOCAL_HOST, "/read?v=if_clear"), "label": "if_clear" }),
        json!({ "url": server.url(LOCAL_HOST, "/read?v=if_press"), "label": "if_press" }),
        json!({ "url": server.url(LOCAL_HOST, "/read?v=if_file"), "label": "if_file" }),
        json!({ "url": server.url(LOCAL_HOST, "/read?v=unsol_nav"), "label": "unsol_nav" }),
        json!({ "url": server.url(LOCAL_HOST, "/read?v=pause_nav"), "label": "pause_nav" }),
        json!({ "url": server.url(LOCAL_HOST, "/read?v=pause_sd"), "label": "pause_sd" }),
    ];
    let run_id = "r4-iframe-unsol-pause-resume";
    let child_frame = json!([{ "kind": "owner", "locator": { "selector": "#child" } }]);

    let call_sync = |eng: &mut Attached, id: &str, method: &str, params: &Value| -> Value {
        eng.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        loop {
            let reply = eng.next().expect("engine reply");
            if reply["id"] == id {
                assert!(reply.get("error").is_none(), "`{method}` failed: {reply}");
                return reply["result"].clone();
            }
        }
    };

    // Phase 1: complete all 7 mutation requests, then kill as soon as request 8 arrives.
    let mut killed = cli_engine(&env);
    killed.send(&json!({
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
    let mut seen_before = 0_usize;
    let mut rpc_seq = 0_u64;
    let mut progress_seq = 0_u64;
    while seen_before < 8 {
        let message = killed.next().expect("engine open before kill");
        if message["method"] == "crawl_request.handle" {
            seen_before += 1;
            if seen_before == 8 {
                break;
            }
            let handle = &message["params"];
            let label = handle["crawl_request"]["label"].as_str().unwrap();
            let page_id = handle["page_id"].clone();
            match label {
                "if_fill" => {
                    rpc_seq += 1;
                    call_sync(
                        &mut killed,
                        &format!("p1-{rpc_seq}"),
                        "locator.fill",
                        &json!({
                            "locator": {
                                "page_id": page_id,
                                "selector": "#if-fill",
                                "frames": child_frame,
                            },
                            "value": "typed_if",
                        }),
                    );
                }
                "if_clear" => {
                    // Omit `frames` to exercise `isolated_probed` child-frame
                    // fallback (`ActiveGuardTarget::Context` + `STANDALONE_SETTLED`).
                    rpc_seq += 1;
                    call_sync(
                        &mut killed,
                        &format!("p1-{rpc_seq}"),
                        "locator.clear",
                        &json!({
                            "locator": {
                                "page_id": page_id,
                                "selector": "#if-clear",
                            },
                        }),
                    );
                }
                "if_press" => {
                    rpc_seq += 1;
                    call_sync(
                        &mut killed,
                        &format!("p1-{rpc_seq}"),
                        "locator.press_sequentially",
                        &json!({
                            "locator": {
                                "page_id": page_id,
                                "selector": "#if-press",
                                "frames": child_frame,
                            },
                            "text": "seq_if",
                        }),
                    );
                }
                "if_file" => {
                    rpc_seq += 1;
                    call_sync(
                        &mut killed,
                        &format!("p1-{rpc_seq}"),
                        "locator.set_input_files",
                        &json!({
                            "locator": {
                                "page_id": page_id,
                                "selector": "#if-file",
                                "frames": child_frame,
                            },
                            "files": [{
                                "name": "proof.txt",
                                "content_base64": "aGVsbG8=",
                            }],
                        }),
                    );
                }
                "unsol_nav" => {
                    server.release_unsol();
                    rpc_seq += 1;
                    call_sync(
                        &mut killed,
                        &format!("p1-{rpc_seq}"),
                        "page.wait_for_url",
                        &json!({
                            "page_id": page_id,
                            "url": { "kind": "glob", "pattern": "**/unsol-dest" },
                        }),
                    );
                }
                "pause_nav" => {
                    rpc_seq += 1;
                    let pause_id = format!("p1-pause-nav-{rpc_seq}");
                    killed.send(&json!({
                        "jsonrpc": "2.0",
                        "id": pause_id,
                        "method": "page.pause",
                        "params": {
                            "page_id": page_id,
                            "reason": "Wait for navigation during pause",
                            "until": {
                                "kind": "visible",
                                "locator": { "selector": "#pause-ready" },
                            },
                            "timeout": 15_000,
                        },
                    }));
                    // Wait until `run.progress` confirms the pause is active before
                    // unlocking the gated navigation so it strictly happens during pause.
                    let mut released = false;
                    let mut polling = false;
                    let mut after: Option<u64> = None;
                    loop {
                        if !released && !polling {
                            send_progress_poll(&mut killed, run_id, &mut progress_seq, after);
                            polling = true;
                        }
                        let msg = killed.next().expect("engine open during pause_nav");
                        if msg["id"] == pause_id {
                            assert!(msg.get("error").is_none(), "pause_nav failed: {msg}");
                            assert_eq!(msg["result"]["resolved_by"], json!("condition"));
                            break;
                        }
                        if msg["id"]
                            .as_str()
                            .is_some_and(|id| id.starts_with("progress-"))
                            && let Some(result) = msg.get("result")
                        {
                            polling = false;
                            after = result.get("position").and_then(Value::as_u64);
                            let active = result
                                .get("pauses")
                                .and_then(Value::as_array)
                                .is_some_and(|pauses| pauses.iter().any(|p| p["page"] == page_id));
                            if active && !released {
                                released = true;
                                server.release_pause_nav();
                            }
                        }
                    }
                }
                "pause_sd" => {
                    rpc_seq += 1;
                    let pause_id = format!("p1-pause-sd-{rpc_seq}");
                    killed.send(&json!({
                        "jsonrpc": "2.0",
                        "id": pause_id,
                        "method": "page.pause",
                        "params": {
                            "page_id": page_id,
                            "reason": "Same-document mutation during pause",
                            "timeout": 15_000,
                        },
                    }));
                    let mut released = false;
                    let mut polling = false;
                    let mut after: Option<u64> = None;
                    let mut wait_id: Option<String> = None;
                    let mut answer_id: Option<String> = None;
                    loop {
                        if !released && !polling {
                            send_progress_poll(&mut killed, run_id, &mut progress_seq, after);
                            polling = true;
                        }
                        let msg = killed.next().expect("engine open during pause_sd");
                        if msg["id"] == pause_id {
                            assert!(msg.get("error").is_none(), "pause_sd failed: {msg}");
                            assert_eq!(msg["result"]["resolved_by"], json!("person"));
                            break;
                        }
                        if wait_id.as_deref() == msg["id"].as_str() {
                            assert!(msg.get("error").is_none(), "wait_for failed: {msg}");
                            rpc_seq += 1;
                            let aid = format!("p1-ans-{rpc_seq}");
                            killed.send(&json!({
                                "jsonrpc": "2.0",
                                "id": aid,
                                "method": "page.pause_answer",
                                "params": {
                                    "page_id": page_id,
                                    "answer": "hand_back",
                                },
                            }));
                            answer_id = Some(aid);
                        } else if answer_id.as_deref() == msg["id"].as_str() {
                            assert_eq!(
                                msg["result"]["accepted"],
                                json!(true),
                                "pause_answer rejected: {msg}"
                            );
                        } else if msg["id"]
                            .as_str()
                            .is_some_and(|id| id.starts_with("progress-"))
                            && let Some(result) = msg.get("result")
                        {
                            polling = false;
                            after = result.get("position").and_then(Value::as_u64);
                            let active = result
                                .get("pauses")
                                .and_then(Value::as_array)
                                .is_some_and(|pauses| pauses.iter().any(|p| p["page"] == page_id));
                            if active && !released {
                                released = true;
                                server.release_pause_sd();
                                rpc_seq += 1;
                                let wid = format!("p1-wait-mut-{rpc_seq}");
                                killed.send(&json!({
                                    "jsonrpc": "2.0",
                                    "id": wid,
                                    "method": "locator.wait_for",
                                    "params": {
                                        "locator": {
                                            "page_id": page_id,
                                            "selector": "#mutated",
                                        },
                                        "state": "visible",
                                    },
                                }));
                                wait_id = Some(wid);
                            }
                        }
                    }
                }
                other => panic!("unexpected phase 1 label: {other}"),
            }
            killed.send(&json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": {},
            }));
        }
    }
    killed.kill();

    // Phase 2: resume and verify every pool Session's cookies and localStorage.
    let mut resumed = engine(&env);
    resumed.send(&json!({
        "jsonrpc": "2.0",
        "id": "resume",
        "method": "run.resume",
        "params": { "run_id": run_id, "settings": run_settings },
    }));
    let mut finish_sent = false;
    let mut results: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::new();
    let finished = loop {
        let message = resumed.next().expect("resumed engine open");
        if message["id"] == "resume" {
            assert!(
                message.get("error").is_none(),
                "run.resume failed: {message}"
            );
            if !finish_sent {
                finish_sent = true;
                resumed.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "finish",
                    "method": "run.finish",
                    "params": { "run_id": run_id },
                }));
            }
        } else if message["id"] == "finish" {
            assert!(
                message.get("error").is_none(),
                "run.finish failed: {message}"
            );
            break message;
        } else if message["method"] == "crawl_request.handle" {
            let handle = &message["params"];
            let label = handle["crawl_request"]["label"]
                .as_str()
                .unwrap()
                .to_owned();
            let page_id = handle["page_id"].clone();
            rpc_seq += 1;
            let state = call_sync(
                &mut resumed,
                &format!("p2-eval-{rpc_seq}"),
                "page.evaluate",
                &json!({
                    "page_id": page_id,
                    "function": "() => ({ cookie: document.cookie, ls: Object.fromEntries(Object.entries(localStorage)) })",
                }),
            );
            results.insert(label, state["value"].clone());
            resumed.send(&json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": {},
            }));
        }
    };
    assert!(resumed.finished());
    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(results.len(), 7, "all 7 pools resumed: {results:?}");

    let assert_persisted = |label: &str, cookie_kv: &str, ls_key: &str, ls_val: &str| {
        let rec = &results[label];
        assert!(
            rec["cookie"]
                .as_str()
                .unwrap_or_default()
                .contains(cookie_kv),
            "`{label}` lost cookie `{cookie_kv}` across resume: {rec}"
        );
        assert_eq!(
            rec["ls"][ls_key],
            json!(ls_val),
            "`{label}` lost localStorage `{ls_key}={ls_val}` across resume: {rec}"
        );
    };

    assert_persisted("if_fill", "if_fill_c=typed_if", "if_fill_ls", "typed_if");
    assert_persisted("if_clear", "if_clear_c=cleared", "if_clear_ls", "cleared");
    assert_persisted("if_press", "if_press_c=seq_if", "if_press_ls", "seq_if");
    assert_persisted("if_file", "if_file_c=proof.txt", "if_file_ls", "proof.txt");
    assert_persisted("unsol_nav", "unsol_c=alive", "unsol_ls", "alive");
    assert_persisted("pause_nav", "pnav_c=alive", "pnav_ls", "alive");
    assert_persisted("pause_sd", "psd_c=alive", "psd_ls", "alive");
}
