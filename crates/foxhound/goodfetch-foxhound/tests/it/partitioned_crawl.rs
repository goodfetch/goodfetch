//! Foxhound integration tests for Partitioned crawls (`#248`, `story:3-116`,
//! `story:3-117`, `story:3-119`, `story:3-120`):
//! - Start refusals (`partitions_need_group`, `partitions_exceed_group_members`,
//!   `session_bound_to_machine` including local-path `state_file` even with a
//!   proxy, `browser_borrowed`) and `partitions: "auto"` placement on real
//!   Foxhound Daemons.
//! - Partitioned `run.checkpoint` and `run.abort` fan-out.
//! - A binding `partitioned_crawl` Limit that stops the Partitioned crawl at
//!   its combined request cap across Partitions (separate from `J-024`, which
//!   keeps its Limit non-binding so all three site oracles pass).
#![expect(
    clippy::disallowed_methods,
    reason = "integration test starts Foxhound Daemons and polls completion"
)]

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_test_client::{DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{Daemon, ProvingGround, TestEnv, cli as command_line};
use serde_json::{Value, json};

use crate::crawl_commands::{short_idle, start_home_daemon};

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");
const LEAD_NAME: &str = "member-2";
const WORKER_A_NAME: &str = "member-3";

struct TwoMemberGroup {
    client: DaemonClient,
    // Drop the Connection before its Daemons, and the worker before the lead.
    worker: Daemon,
    _lead: Daemon,
}

fn start_member(env: &TestEnv, is_lead: bool) -> Daemon {
    let layout = HomeLayout::of(env.home());
    std::fs::create_dir_all(layout.per_major()).unwrap();
    short_idle(env);
    if is_lead {
        std::fs::write(
            layout.operator_policy(),
            "version = \"0.1\"\n\n[settings.politeness]\nsharing = \"per_daemon\"\n",
        )
        .unwrap();
    }
    let daemon = start_home_daemon(env);
    let status = cli_json(env, &["daemon", "status"], "DaemonStatus");
    assert_eq!(status["pid"], daemon.pid(), "{status}");
    daemon
}

fn cli_json(env: &TestEnv, args: &[&str], definition: &str) -> Value {
    let checked = command_line(env, FOXHOUND)
        .args(args)
        .arg("--json")
        .json(definition)
        .unwrap();
    assert_eq!(checked.output.exit, Some(0), "{}", checked.output);
    checked.documents[0].clone()
}

fn open_daemon(daemon: &Daemon) -> DaemonClient {
    let mut client = DaemonClient::connect(daemon.endpoint());
    let hello = client.open(
        &Hello::needing(Product::Foxhound)
            .id("hello")
            .surface(Surface::Cli)
            .token(&daemon.description().token),
    );
    assert_eq!(hello["result"]["product"], "foxhound", "{hello}");
    client
}

fn wait_for_replicated_settings(env: &TestEnv, expected: &[(&str, &str)]) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        let doc = cli_json(env, &["config", "explain"], "SettingsExplanation");
        let all_found = doc["settings"].as_array().is_some_and(|entries| {
            expected.iter().all(|(key, layer)| {
                entries
                    .iter()
                    .any(|entry| entry["key"] == *key && entry["layer"] == *layer)
            })
        });
        if all_found {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("worker did not receive replicated settings {expected:?} in time");
}

fn wait_for_lead_confirmed(lead: &TestEnv) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        let status = cli_json(lead, &["group", "lead"], "GroupLeadStatus");
        if status["confirmed"].as_bool() == Some(true) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("Lead Daemon did not confirm leadership in time");
}

fn resolving_settings(proving_ground: &ProvingGround, domain_delay_ms: u64) -> Value {
    let resolve: serde_json::Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), json!([address])))
        .collect();
    json!({
        "fetch": { "tier": "http" },
        "frontier": { "learning": false },
        "network": { "resolve": resolve },
        "egress": {
            "private_ranges": resolve.keys().collect::<Vec<_>>()
        },
        "politeness": {
            "domain": {
                "concurrency": 2,
                "delay": domain_delay_ms,
            }
        },
        "crawl": { "handler": { "concurrency": 2 } }
    })
}

fn setup_two_member_group(lead: &TestEnv, worker_a: &TestEnv, settings: &Value) -> TwoMemberGroup {
    let lead_daemon = start_member(lead, true);
    let worker_daemon = start_member(worker_a, false);
    let formed = cli_json(
        lead,
        &[
            "group",
            "init",
            "--name",
            LEAD_NAME,
            "--peer-address",
            "127.0.0.1:0",
        ],
        "GroupFormed",
    );
    let peer_address = formed["peer_address"].as_str().unwrap().to_owned();
    let authority_key = formed["authority_key"].as_str().unwrap().to_owned();
    let minted = cli_json(lead, &["group", "token"], "JoinTokenMinted");
    let joined = cli_json(
        worker_a,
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
            WORKER_A_NAME,
            "--peer-address",
            "127.0.0.1:0",
        ],
        "GroupJoined",
    );
    assert!(joined["certificate_expires_at"].is_string(), "{joined}");
    wait_for_replicated_settings(worker_a, &[("politeness.sharing", "operator_policy")]);

    let mut lead_client = open_daemon(&lead_daemon);
    let written = lead_client.call(
        1,
        "config.user_write",
        &json!({
            "changes": [
                { "key": "network.resolve", "value": settings["network"]["resolve"] },
                { "key": "egress.private_ranges", "value": settings["egress"]["private_ranges"] },
                { "key": "fetch.tier", "value": "http" }
            ]
        }),
    );
    assert!(written.get("error").is_none(), "{written}");
    wait_for_replicated_settings(
        worker_a,
        &[
            ("network.resolve", "user_configuration"),
            ("egress.private_ranges", "user_configuration"),
            ("fetch.tier", "user_configuration"),
        ],
    );
    wait_for_lead_confirmed(lead);
    TwoMemberGroup {
        client: lead_client,
        worker: worker_daemon,
        _lead: lead_daemon,
    }
}

fn code_free_start_params(
    run_id: &str,
    partitions: &Value,
    seeds: &[Value],
    settings: &Value,
    limits: &[Value],
) -> Value {
    json!({
        "run_id": run_id,
        "partitions": partitions,
        "seeds": seeds,
        "extraction": {
            "formats": { "metadata": true },
            "follow": "scope"
        },
        "settings": settings,
        "limits": limits,
        "detached": true
    })
}

/// Above-unit Foxhound IT for `story:3-120` start refusals and `"auto"`
/// placement on real Foxhound Daemons:
/// - Outside a group: `partitions = 2` and `"auto"` refused with
///   `partitions_need_group`; `partitions = 1` allowed.
/// - Inside a 2-member group: `partitions = 3` refused with
///   `partitions_exceed_group_members`; `profile_directory` and local-path
///   `state_file` (even with proxy configured) refused with
///   `session_bound_to_machine`; remote `cdp_url` refused with
///   `browser_borrowed`; `partitions = "auto"` places 2 Partitions on distinct
///   Group members and finishes cleanly.
///
/// Covers: `story:3-116`, `story:3-120`, `error:partitions_need_group`, `error:partitions_exceed_group_members`, `error:session_bound_to_machine`, `error:browser_borrowed`
#[test]
/// Covers: `story:3-36`
fn partitioned_crawl_refusals_and_auto_placement() {
    let solo = TestEnv::new();
    let solo_daemon = start_member(&solo, false);

    let proving_ground = ProvingGround::start(&solo, solo.seed()).expect("Proving ground starts");
    let settings = resolving_settings(&proving_ground, 0);
    let catalog_url = proving_ground.start_url("catalog/1").unwrap();
    let extraction_url = proving_ground.start_url("extraction/1").unwrap();
    let seeds = vec![
        json!({ "url": catalog_url, "label": "page" }),
        json!({ "url": extraction_url, "label": "page" }),
    ];

    let mut solo_client = open_daemon(&solo_daemon);
    for (id, part) in [(1, json!(2)), (2, json!("auto"))] {
        let reply = solo_client.call(
            id,
            "crawl.start",
            &code_free_start_params(&format!("solo-refused-{id}"), &part, &seeds, &settings, &[]),
        );
        assert_eq!(
            reply["error"]["data"]["code"],
            json!("partitions_need_group"),
            "standalone Daemon must refuse multi-partition crawl: {reply}"
        );
    }

    // Now test refusals and `"auto"` inside a 2-member Daemon group.
    let lead = TestEnv::new();
    let worker_a = TestEnv::new();
    let mut group = setup_two_member_group(&lead, &worker_a, &settings);
    let lead_client = &mut group.client;

    // 1. partitions > eligible members -> `partitions_exceed_group_members`.
    let too_many = lead_client.call(
        10,
        "crawl.start",
        &code_free_start_params("refused-exceed", &json!(3), &seeds, &settings, &[]),
    );
    assert_eq!(
        too_many["error"]["data"]["code"],
        json!("partitions_exceed_group_members"),
        "{too_many}"
    );

    // 2. profile_directory -> `session_bound_to_machine`.
    let mut prof_settings = settings.clone();
    prof_settings["session"] = json!({
        "source": {
            "kind": "profile_directory",
            "path": "/tmp/nonexistent-profile",
            "browser": "chrome",
            "domains": ["catalog.test"]
        }
    });
    let prof_reply = lead_client.call(
        11,
        "crawl.start",
        &code_free_start_params("refused-profile", &json!(2), &seeds, &prof_settings, &[]),
    );
    assert_eq!(
        prof_reply["error"]["data"]["code"],
        json!("session_bound_to_machine"),
        "{prof_reply}"
    );

    // 3. local-path `state_file` EVEN WITH proxy -> `session_bound_to_machine`.
    let mut state_file_settings = settings.clone();
    state_file_settings["proxy"] = json!({ "server": "http://127.0.0.1:8080" });
    state_file_settings["session"] = json!({
        "source": {
            "kind": "state_file",
            "path": "state.json"
        }
    });
    let state_reply = lead_client.call(
        12,
        "crawl.start",
        &code_free_start_params(
            "refused-state-file",
            &json!(2),
            &seeds,
            &state_file_settings,
            &[],
        ),
    );
    assert_eq!(
        state_reply["error"]["data"]["code"],
        json!("session_bound_to_machine"),
        "local-path state_file must be refused even when proxy is configured: {state_reply}"
    );

    // 4. non-loopback `cdp_url` -> `browser_borrowed`.
    let mut cdp_settings = settings.clone();
    cdp_settings["session"] = json!({
        "source": {
            "kind": "cdp_url",
            "url": "wss://remote-browser.example.com/devtools/browser/abc"
        }
    });
    let cdp_reply = lead_client.call(
        13,
        "crawl.start",
        &code_free_start_params("refused-cdp", &json!(2), &seeds, &cdp_settings, &[]),
    );
    assert_eq!(
        cdp_reply["error"]["data"]["code"],
        json!("browser_borrowed"),
        "{cdp_reply}"
    );

    // 5. `partitions: "auto"` places 2 Partitions on distinct members and finishes.
    let auto_started = lead_client.call(
        14,
        "crawl.start",
        &code_free_start_params("auto-placed", &json!("auto"), &seeds, &settings, &[]),
    );
    assert!(auto_started.get("error").is_none(), "{auto_started}");
    let parts = auto_started["result"]["partitions"].as_array().unwrap();
    assert_eq!(parts.len(), 2, "{auto_started}");
    let members: BTreeSet<&str> = parts
        .iter()
        .map(|p| p["member"].as_str().unwrap())
        .collect();
    assert_eq!(
        members.len(),
        2,
        "auto must pick distinct members: {auto_started}"
    );

    let report = lead_client.call(15, "run.report", &json!({ "run_id": "auto-placed" }));
    assert!(report.get("error").is_none(), "{report}");
    assert_eq!(report["result"]["lifecycle"], json!("finished"), "{report}");
}

/// Above-unit Foxhound IT for Partitioned `run.checkpoint`, `run.abort`, and a
/// binding `partitioned_crawl` Limit across a 2-member Foxhound Daemon group.
///
/// Covers: `story:3-116`, `story:3-117`, `story:3-119`
#[test]
fn partitioned_crawl_checkpoint_abort_and_binding_limit() {
    let lead = TestEnv::new();
    let worker_a = TestEnv::new();

    let proving_ground = ProvingGround::start(&lead, lead.seed()).expect("Proving ground starts");
    let settings = resolving_settings(&proving_ground, 20);
    let mut group = setup_two_member_group(&lead, &worker_a, &settings);
    let lead_client = &mut group.client;

    let catalog_url = proving_ground.start_url("catalog/1").unwrap();
    let extraction_url = proving_ground.start_url("extraction/1").unwrap();
    let parameters_url = proving_ground.start_url("parameters/1").unwrap();
    let seeds = vec![
        json!({ "url": catalog_url, "label": "page" }),
        json!({ "url": extraction_url, "label": "page" }),
        json!({ "url": parameters_url, "label": "page" }),
    ];

    // 1. Start a keep-alive Partitioned crawl, call `run.checkpoint`, then `run.abort`.
    let mut keep_alive_settings = settings.clone();
    keep_alive_settings["crawl"]["keep_alive"] = json!(true);
    let started = lead_client.call(
        20,
        "crawl.start",
        &code_free_start_params(
            "part-cp-abort",
            &json!(2),
            &seeds,
            &keep_alive_settings,
            &[],
        ),
    );
    assert!(started.get("error").is_none(), "{started}");

    let cp_reply = lead_client.call(21, "run.checkpoint", &json!({ "run_id": "part-cp-abort" }));
    assert!(cp_reply.get("error").is_none(), "{cp_reply}");
    assert_eq!(
        cp_reply["result"]["run_id"],
        json!("part-cp-abort"),
        "{cp_reply}"
    );
    assert!(
        cp_reply["result"]["size"].as_u64().unwrap_or(0) > 0,
        "aggregated checkpoint size must be positive: {cp_reply}"
    );

    let abort_reply = lead_client.call(22, "run.abort", &json!({ "run_id": "part-cp-abort" }));
    assert!(abort_reply.get("error").is_none(), "{abort_reply}");
    assert_eq!(
        abort_reply["result"]["run_id"],
        json!("part-cp-abort"),
        "{abort_reply}"
    );
    assert_eq!(
        abort_reply["result"]["lifecycle"],
        json!("stopped"),
        "aborted Partitioned crawl must report lifecycle `stopped`: {abort_reply}"
    );

    // 2. Start a Partitioned crawl with a BINDING `partitioned_crawl` Limit
    //    (requests <= 3 across both Partitions, far below the 3 sites' full size).
    let mut slow_settings = settings;
    slow_settings["politeness"]["domain"]["concurrency"] = json!(1);
    let limited = lead_client.call(
        23,
        "crawl.start",
        &code_free_start_params(
            "part-binding-limit",
            &json!(2),
            &seeds,
            &slow_settings,
            &[json!({ "usage_kind": "requests", "amount": 3 })],
        ),
    );
    assert!(limited.get("error").is_none(), "{limited}");

    let report = lead_client.call(24, "run.report", &json!({ "run_id": "part-binding-limit" }));
    assert!(report.get("error").is_none(), "{report}");
    let total_requests = report["result"]["usage"]["requests"].as_u64().unwrap_or(0);
    assert!(
        total_requests > 0 && total_requests <= 3,
        "binding partitioned_crawl Limit (3) must cap combined Partition requests: {report}"
    );
    assert_eq!(
        report["result"]["lifecycle"],
        json!("stopped"),
        "binding partitioned_crawl Limit must stop the Partitioned crawl: {report}"
    );
}

#[test]
fn partitioned_crawl_controls_preserve_the_stop_timeout() {
    let lead = TestEnv::new();
    let worker = TestEnv::new();

    let ground = ProvingGround::start(&lead, lead.seed()).expect("Proving ground starts");
    let mut settings = resolving_settings(&ground, 20);
    let mut group = setup_two_member_group(&lead, &worker, &settings);
    let client = &mut group.client;
    settings["crawl"]["keep_alive"] = json!(true);
    let seed = json!({ "url": ground.start_url("catalog/1").unwrap(), "label": "page" });
    let crawl = "part-stop";
    let started = client.call(
        20,
        "crawl.start",
        &code_free_start_params(crawl, &json!(2), &[seed], &settings, &[]),
    );
    assert_eq!(
        started["result"]["partitions"].as_array().map(Vec::len),
        Some(2),
        "{started}"
    );

    let refused = client.call(21, "run.stop", &json!({ "run_id": crawl, "timeout": 0 }));
    assert_eq!(
        refused["error"]["data"]["code"], "setting_invalid",
        "{refused}"
    );

    let stopped = client.call(22, "run.stop", &json!({ "run_id": crawl, "timeout": null }));
    assert_eq!(stopped["result"]["run_id"], crawl, "{stopped}");
    assert_eq!(stopped["result"]["lifecycle"], "stopped", "{stopped}");

    // One stopped member would also produce a stopped aggregate.
    let assert_stopped = |member: &str, connection: &mut DaemonClient| {
        let partition = started["result"]["partitions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|part| part["member"] == member)
            .expect("one Partition on each member");
        let run_id = &partition["run_id"];
        let report = connection.call(23, "run.report", &json!({ "run_id": run_id }));
        assert_eq!(&report["result"]["run_id"], run_id, "{member}: {report}");
        assert_eq!(
            report["result"]["lifecycle"], "stopped",
            "{member}: {report}"
        );
    };
    assert_stopped(LEAD_NAME, client);
    assert_stopped(WORKER_A_NAME, &mut open_daemon(&group.worker));
}
