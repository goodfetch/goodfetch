//! J-019, "Restore a Daemon group from its backup after the Lead Daemon is
//! stopped", on the `cli` surface (ADRs 0055, 0063 and 0075, issue 246):
//! forms a three-member Daemon group with a shared Secret provider KEK, sets a
//! Daemon Limit and runs a script extracting a Proving ground catalog product
//! page, takes an on-demand Group backup, verifies promotion is refused while
//! the Lead Daemon still runs, stops the Lead Daemon, promotes another Group
//! member from the backup, starts the former Lead Daemon again, and verifies
//! it is fenced off and becomes an ordinary Group member while the new Lead
//! Daemon alone holds the group's state and counts the second script's Usage.
#![expect(
    clippy::disallowed_methods,
    reason = "the person's steps write configuration and drive three live Collie Daemons"
)]

use std::path::Path;
use std::time::{Duration, Instant};

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_client::{DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, JourneyRun, RuntimeFile, TestEnv, browser_cache, cli as run_cli,
};
use serde_json::{Map, Value, json};

use crate::daemon::{StopsTheDaemon, runtime_file, wait_until_stopped};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// Shared synthetic KEK passed via `env:J019_GROUP_KEK` to every member.
const GROUP_KEK_ENV: &str = "J019_GROUP_KEK";
const GROUP_KEK_VALUE: &str = "j019-synthetic-group-kek-for-test-only-not-a-secret";

fn resolving(proving_ground: &goodfetch_test_support::ProvingGround) -> Value {
    let resolve: Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), json!([address])))
        .collect();
    json!({
        "network": { "resolve": resolve },
        "egress": { "private_ranges": resolve.keys().collect::<Vec<_>>() },
    })
}

fn cli_json(env: &TestEnv, browsers: &str, args: &[&str], definition: &str) -> Value {
    let checked = run_cli(env, COLLIE)
        .env(BROWSERS_PATH_VARIABLE, browsers)
        .env(GROUP_KEK_ENV, GROUP_KEK_VALUE)
        .args(args)
        .arg("--json")
        .json(definition)
        .unwrap();
    assert_eq!(checked.output.exit, Some(0), "{}", checked.output);
    checked.documents[0].clone()
}

fn cli_refused(env: &TestEnv, browsers: &str, args: &[&str]) -> String {
    let output = run_cli(env, COLLIE)
        .env(BROWSERS_PATH_VARIABLE, browsers)
        .env(GROUP_KEK_ENV, GROUP_KEK_VALUE)
        .args(args)
        .arg("--json")
        .run()
        .unwrap();
    assert_ne!(output.exit, Some(0), "expected refusal, got: {output}");
    let doc: Value = serde_json::from_str(output.stdout.trim())
        .unwrap_or_else(|e| panic!("expected JSON error on stdout ({e}): {output}"));
    doc["error"]["code"]
        .as_str()
        .or_else(|| doc["code"].as_str())
        .or_else(|| doc["error"]["data"]["code"].as_str())
        .unwrap_or_else(|| panic!("expected error code in {doc}"))
        .to_owned()
}

fn configure_member_home(env: &TestEnv, is_lead: bool) {
    let layout = HomeLayout::of(env.home());
    std::fs::create_dir_all(layout.per_major()).unwrap();
    env.user_configuration(&format!(
        "daemon.idle_timeout = 60000\nrun_state.key_reference = \"env:{GROUP_KEK_ENV}\"\n"
    ));
    if is_lead {
        std::fs::write(
            layout.operator_policy(),
            format!(
                "version = \"0.1\"\n\n[settings.politeness]\nsharing = \"per_daemon\"\n\n[settings.run_state]\nkey_reference = \"env:{GROUP_KEK_ENV}\"\n"
            ),
        )
        .unwrap();
    }
}

fn wait_for_replicated_policy(env: &TestEnv, browsers: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        let doc = cli_json(env, browsers, &["config", "explain"], "SettingsExplanation");
        let has_sharing = doc["settings"].as_array().is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry["key"] == "politeness.sharing"
                    && entry["value"] == "per_daemon"
                    && entry["layer"] == "operator_policy"
            })
        });
        if has_sharing {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("worker did not receive replicated Operator policy in time");
}

fn open_daemon(env: &TestEnv) -> DaemonClient {
    let found = RuntimeFile::read(&runtime_file(env)).unwrap();
    let mut client = DaemonClient::connect(&found.endpoint);
    let hello = client.open(
        &Hello::needing(Product::Collie)
            .id("hello")
            .surface(Surface::Cli)
            .token(&found.token),
    );
    assert!(hello.get("result").is_some(), "{hello}");
    client
}

fn run_product_extraction(
    env: &TestEnv,
    run_id: &str,
    url: &str,
    run_settings: &Value,
    group_member: &str,
) {
    let mut client = open_daemon(env);
    let started = client.call(
        1,
        "run.start",
        &json!({
            "run_id": run_id,
            "settings": run_settings,
            "group_member": group_member,
        }),
    );
    assert!(started.get("result").is_some(), "{run_id} start: {started}");
    let page = client.call(2, "run.new_page", &json!({ "run_id": run_id }));
    let page_id = page["result"]["page_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{run_id} new_page: {page}"))
        .to_owned();
    let went = client.call(3, "page.goto", &json!({ "page_id": page_id, "url": url }));
    assert!(went.get("result").is_some(), "{run_id} goto: {went}");
    let saved = client.call(
        4,
        "key_value_store.set",
        &json!({
            "run_id": run_id,
            "key": "product",
            "value": { "url": url },
        }),
    );
    assert!(saved.get("result").is_some(), "{run_id} kv.set: {saved}");
    let closed = client.call(5, "page.close", &json!({ "page_id": page_id }));
    assert!(closed.get("result").is_some(), "{run_id} close: {closed}");
    let finished = client.call(6, "run.finish", &json!({ "run_id": run_id }));
    assert!(
        finished.get("result").is_some(),
        "{run_id} finish: {finished}"
    );
}

fn daemon_limit_used(env: &TestEnv) -> u64 {
    let mut client = open_daemon(env);
    let reply = client.call(1, "usage.list", &json!({}));
    assert!(reply.get("result").is_some(), "usage.list: {reply}");
    reply["result"]["limits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| {
            entry["limit"]["scope"]["kind"] == "daemon"
                && entry["limit"]["usage_kind"] == "requests"
        })
        .map_or(0, |entry| {
            entry["charged"].as_u64().unwrap_or(0) + entry["held"].as_u64().unwrap_or(0)
        })
}

fn daemon_limit_amount(env: &TestEnv) -> Option<u64> {
    let mut client = open_daemon(env);
    let reply = client.call(1, "usage.list", &json!({}));
    assert!(reply.get("result").is_some(), "usage.list: {reply}");
    reply["result"]["limits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| {
            entry["limit"]["scope"]["kind"] == "daemon"
                && entry["limit"]["usage_kind"] == "requests"
        })
        .and_then(|entry| entry["limit"]["amount"].as_u64())
}

fn run_list_ids(env: &TestEnv) -> Vec<String> {
    let mut client = open_daemon(env);
    let reply = client.call(1, "run.list", &json!({}));
    assert!(reply.get("result").is_some(), "run.list: {reply}");
    reply["result"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["run_id"].as_str().map(str::to_owned))
        .collect()
}

/// Covers: story:3-113
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "a Journey variant is one test of its every step and check, in its file's order (TESTING.md, Journeys)"
)]
fn cli() {
    let mut run = JourneyRun::start("J-019", "cli", Path::new(COLLIE), ResultDocument::journey)
        .expect("J-019's cli variant starts");
    let cache = browser_cache(run.env())
        .expect("Playwright's Chrome for Testing is installed")
        .to_string_lossy()
        .into_owned();

    let lead = TestEnv::new();
    let worker_one = TestEnv::new();
    let worker_two = TestEnv::new();
    let backup_dir = TestEnv::new();
    let _stop_lead = StopsTheDaemon::of(&lead, COLLIE);
    let _stop_one = StopsTheDaemon::of(&worker_one, COLLIE);
    let _stop_two = StopsTheDaemon::of(&worker_two, COLLIE);

    let mut run_settings = Value::Null;
    let mut product_url_1 = String::new();
    let mut product_url_2 = String::new();
    let mut backup_location = String::new();
    let mut refused_while_running = String::new();
    let mut lead_status_after_refusal = Value::Null;
    let mut promoted_doc = Value::Null;
    let mut usage_after_first = 0_u64;
    let mut usage_after_second = 0_u64;
    let mut promoted_limit_amount = None;
    let mut promoted_run_ids = Vec::new();
    let mut former_lead_status_after_restart = String::new();

    run.step(
        "Form a Daemon group of three Daemons, each with its own Goodfetch home",
        |_run| {
            configure_member_home(&lead, true);
            configure_member_home(&worker_one, false);
            configure_member_home(&worker_two, false);
            for env in [&lead, &worker_one, &worker_two] {
                let status = cli_json(env, &cache, &["daemon", "start"], "DaemonStatus");
                assert!(status["pid"].is_number(), "{status}");
            }
            let formed = cli_json(
                &lead,
                &cache,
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
            let peer_address = formed["peer_address"].as_str().unwrap().to_owned();
            let authority_key = formed["authority_key"].as_str().unwrap().to_owned();

            for (worker_env, name) in [(&worker_one, "worker-one"), (&worker_two, "worker-two")] {
                let minted = cli_json(&lead, &cache, &["group", "token"], "JoinTokenMinted");
                let joined = cli_json(
                    worker_env,
                    &cache,
                    &[
                        "group",
                        "join",
                        "--lead",
                        &peer_address,
                        "--token",
                        minted["token"].as_str().unwrap(),
                        "--authority-key",
                        &authority_key,
                        "--name",
                        name,
                        "--peer-address",
                        "127.0.0.1:0",
                    ],
                    "GroupJoined",
                );
                assert_eq!(joined["lead_epoch"].as_u64(), Some(1));
                wait_for_replicated_policy(worker_env, &cache);
            }
        },
    );

    run.step(
        "Set a Daemon Limit and run a script that extracts the catalog's product page on the Daemon group",
        |run| {
            let proving_ground = run
                .proving_ground()
                .expect("J-019 starts its Proving ground");
            run_settings = resolving(proving_ground);
            product_url_1 = proving_ground.url("catalog.test", "/products/P-0001");
            product_url_2 = proving_ground.url("catalog.test", "/products/P-0002");

            let mut lead_client = open_daemon(&lead);
            let set_limit = lead_client.call(
                1,
                "usage.set",
                &json!({
                    "scope": "daemon",
                    "usage_kind": "requests",
                    "amount": 500,
                }),
            );
            assert!(
                set_limit.get("result").is_some(),
                "usage.set failed: {set_limit}"
            );

            run_product_extraction(&worker_one, "j019-first", &product_url_1, &run_settings, "worker-one");
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if run_list_ids(&lead).iter().any(|id| id == "j019-first") {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            usage_after_first = daemon_limit_used(&lead);
        },
    );

    run.step("Take a Group backup on demand", |_run| {
        let dest = backup_dir.home().join("group-backup.json");
        let dest_str = dest.to_string_lossy().into_owned();
        let taken = cli_json(
            &lead,
            &cache,
            &["group", "backup", "--destination", &dest_str],
            "GroupBackupTaken",
        );
        backup_location = taken["location"].as_str().unwrap().to_owned();
        assert!(Path::new(&backup_location).is_file(), "backup file missing");
        let text = std::fs::read_to_string(&backup_location).unwrap();
        assert!(
            !text.contains("BEGIN PRIVATE KEY"),
            "CA private key must be wrapped, never plaintext"
        );
    });

    run.step(
        "Ask to promote another Group member from the backup while the Lead Daemon still runs",
        |_run| {
            refused_while_running = cli_refused(
                &worker_one,
                &cache,
                &[
                    "group",
                    "promote",
                    "--from-backup",
                    &backup_location,
                    "--former-lead-stopped",
                ],
            );
            lead_status_after_refusal =
                cli_json(&lead, &cache, &["group", "lead"], "GroupLeadStatus");
        },
    );

    run.step("Stop the Lead Daemon and confirm it stopped", |_run| {
        let stopped = run_cli(&lead, COLLIE)
            .env(BROWSERS_PATH_VARIABLE, &cache)
            .env(GROUP_KEK_ENV, GROUP_KEK_VALUE)
            .args(["daemon", "stop"])
            .run()
            .unwrap();
        assert_eq!(stopped.exit, Some(0), "{stopped}");
        wait_until_stopped(&lead);
    });

    run.step("Promote the other Group member from the backup", |_run| {
        promoted_doc = cli_json(
            &worker_one,
            &cache,
            &[
                "group",
                "promote",
                "--from-backup",
                &backup_location,
                "--former-lead-stopped",
            ],
            "GroupPromoted",
        );
        promoted_limit_amount = daemon_limit_amount(&worker_one);
        promoted_run_ids = run_list_ids(&worker_one);
    });

    run.step(
        "Start the former Lead Daemon again and run another script on the Daemon group",
        |_run| {
            let started = cli_json(&lead, &cache, &["daemon", "start"], "DaemonStatus");
            assert!(started["pid"].is_number(), "{started}");

            // Wait until the former Lead Daemon discovers epoch 2 from the
            // group and becomes an ordinary Group member (so `group lead` is
            // refused with `not_lead_daemon` or `lead_epoch_stale`).
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let output = run_cli(&lead, COLLIE)
                    .env(BROWSERS_PATH_VARIABLE, &cache)
                    .env(GROUP_KEK_ENV, GROUP_KEK_VALUE)
                    .args(["group", "lead", "--json"])
                    .run()
                    .unwrap();
                if output.exit != Some(0) {
                    let doc: Value =
                        serde_json::from_str(output.stdout.trim()).unwrap_or(Value::Null);
                    former_lead_status_after_restart = doc["error"]["code"]
                        .as_str()
                        .or_else(|| doc["code"].as_str())
                        .or_else(|| doc["error"]["data"]["code"].as_str())
                        .unwrap_or("refused")
                        .to_owned();
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "former Lead Daemon did not become fenced / ordinary member in time: {}",
                    output.stdout
                );
                std::thread::sleep(Duration::from_millis(50));
            }

            run_product_extraction(
                &worker_two,
                "j019-second",
                &product_url_2,
                &run_settings,
                "worker-two",
            );
            usage_after_second = daemon_limit_used(&worker_one);
        },
    );

    run.check(
        "The promotion asked for while the Lead Daemon still ran was refused, and the Daemon group kept its Lead Daemon",
        |_run| {
            assert_eq!(refused_while_running, "former_lead_running");
            assert_eq!(lead_status_after_refusal["name"], json!("lead"));
            assert_eq!(lead_status_after_refusal["lead_epoch"], json!(1));
            assert_eq!(lead_status_after_refusal["confirmed"], json!(true));
        },
    );

    run.check(
        "The promoted Group member is the Lead Daemon, and holds the Daemon group's Run index and Limits as the Group backup kept them",
        |_run| {
            assert_eq!(promoted_doc["name"], json!("worker-one"));
            assert_eq!(promoted_doc["lead_epoch"], json!(2));
            assert_eq!(promoted_doc["confirmed"], json!(true));
            assert_eq!(promoted_doc["re_reporting_complete"], json!(true));
            assert_eq!(promoted_limit_amount, Some(500));
            assert!(
                promoted_run_ids.iter().any(|id| id == "j019-first"),
                "promoted Lead Daemon Run index missing j019-first: {promoted_run_ids:?}"
            );
        },
    );

    run.check(
        "The former Lead Daemon, started again, granted no slice, and the second script's Usage was counted by the new Lead Daemon alone",
        |_run| {
            assert!(
                former_lead_status_after_restart == "not_lead_daemon"
                    || former_lead_status_after_restart == "lead_epoch_stale",
                "former Lead Daemon must be fenced / demoted, got: {former_lead_status_after_restart}"
            );
            assert!(
                usage_after_first > 0,
                "first script's Usage must be non-zero before promotion ({usage_after_first})"
            );
            assert!(
                usage_after_second > usage_after_first,
                "new Lead Daemon Usage must strictly increase after the second script ({usage_after_second} vs {usage_after_first})"
            );
        },
    );

    run.finish()
        .expect("J-019's document is written")
        .assert_proved();
}
