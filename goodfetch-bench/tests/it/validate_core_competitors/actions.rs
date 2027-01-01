//! Validate the action controls delivered to a driver against independent replies.

use std::path::PathBuf;

use goodfetch_bench::competitor::resolve_executable_on_path;
use goodfetch_test_support::{TestEnv, browser_cache_in_home};
use rstest::rstest;
use serde_json::{Value, json};

use crate::common::driver;

// Keep the assigned plan observable even when the adapter reports other settings.
const ADAPTER: &str = r"
import { appendFileSync, readFileSync, writeFileSync } from 'node:fs';
import { get } from 'node:http';
import { createInterface } from 'node:readline';
const { replies, quit } = JSON.parse(readFileSync(new URL('replies.json', import.meta.url)));
const log = new URL('dispatch.jsonl', import.meta.url);
const { GOODFETCH_HOME, XDG_RUNTIME_DIR, TMPDIR, TMP, TEMP } = process.env;
const inherited = [
    'NODE_OPTIONS', 'PYTHONHOME', 'GOODFETCH_BENCH_PARENT_MARKER', 'DBUS_SESSION_BUS_ADDRESS'
].filter(name => name in process.env);
async function run(spec, reply) {
    appendFileSync(log, JSON.stringify({
        extra: spec.extra, home: GOODFETCH_HOME, runtime: XDG_RUNTIME_DIR,
        scratch: [TMPDIR, TMP, TEMP], inherited
    }) + '\n');
    for (const id of [1, 2, 8, 9, 20]) {
        await new Promise((resolve, reject) => {
            get('http://' + spec.proving_ground_addr, {
                headers: { host: id + '.actionability.test' }
            }, response => {
                response.on('end', resolve).on('error', reject).resume();
            }).on('error', reject);
        });
    }
    return reply;
}
if (process.argv.includes('--warm')) {
    console.log(JSON.stringify({ type: 'ready', protocol: 1 }));
    let job = 1;
    for await (const line of createInterface({ input: process.stdin })) {
        const message = JSON.parse(line);
        if (message.type === 'quit') process.exit(quit);
        const result = await run(message.spec, replies[job++]);
        if (result === null) process.exit(0);
        console.log(JSON.stringify({ type: 'done', id: message.id, result }));
    }
} else {
    const arg = name => process.argv[process.argv.indexOf(name) + 1];
    const result = await run(JSON.parse(readFileSync(arg('--spec'))), replies[0]);
    writeFileSync(arg('--out'), JSON.stringify(result));
}
";

#[derive(serde::Deserialize)]
struct Dispatch {
    extra: Value,
    home: PathBuf,
    runtime: PathBuf,
    scratch: [PathBuf; 3],
    inherited: Vec<String>,
}

fn validate(arm: &str, replies: [&Value; 3]) -> (Value, Vec<Value>) {
    validate_with_quit(arm, replies, 0)
}

fn validate_with_quit(arm: &str, replies: [&Value; 3], quit: u8) -> (Value, Vec<Value>) {
    let env = TestEnv::new();
    let dir = env.folder();
    browser_cache_in_home(&env).unwrap();
    let node = resolve_executable_on_path("node").expect("Node for the action adapter");
    let node = std::path::absolute(node).unwrap();
    let manifest = format!(
        r#"name = "{arm}"
display_name = "Action controls"
ecosystem = "node"
tier = "scaffold"
version = "1.0.0"
lockfile = "competitor.toml"
license = "MIT"
lifecycles = ["cold", "warm"]
[build_cmd]
default = []
[run_cmd]
default = [{node}, "{{dir}}/adapter.mjs"]
[profiles.base_matched]
allocator = "v8"
row_class = "main"
pgo = "none"
symbol_ordering = false
[profiles.peak_matched]
allocator = "v8"
row_class = "main"
pgo = "none"
symbol_ordering = false
[scenarios.collie]
supported = true
guarantees = ["executes-java-script"]
"#,
        node = serde_json::to_string(&node).unwrap(),
    );
    std::fs::write(dir.join("competitor.toml"), manifest).unwrap();
    std::fs::write(dir.join("adapter.mjs"), ADAPTER).unwrap();
    std::fs::write(
        dir.join("replies.json"),
        serde_json::to_vec(&json!({ "replies": replies, "quit": quit })).unwrap(),
    )
    .unwrap();

    let report = driver::validate(&env, arm, dir, &[]);

    let dispatch = std::fs::read_to_string(dir.join("dispatch.jsonl"))
        .unwrap_or_else(|error| panic!("{error}: {report:#?}"))
        .lines()
        .map(|line| {
            let dispatch: Dispatch = serde_json::from_str(line).unwrap();
            assert_eq!(dispatch.runtime, dir.join("runtime"));
            assert!(dispatch.inherited.is_empty(), "{:?}", dispatch.inherited);
            assert_eq!(dispatch.home, env.home());
            let [root, aliases @ ..] = &dispatch.scratch;
            assert!(
                aliases.iter().all(|path| path == root),
                "{:?}",
                dispatch.scratch
            );
            assert_eq!(root.parent().unwrap(), dir.join("tmp"));
            assert!(!root.try_exists().unwrap());
            dispatch.extra
        })
        .collect();
    (serde_json::to_value(report).unwrap(), dispatch)
}

fn verified(task: &str, succeeded: bool, attempted: u64, completed: u64) -> Value {
    json!({
        "task": task, "tool_succeeded": succeeded, "oracle_outcome": "verified",
        "verified": true, "actions_attempted": attempted, "actions_succeeded": completed,
        "oracle_observation_valid": true,
    })
}

fn clean_reply(mode: &str, force: bool, provenance: Option<u64>) -> Value {
    json!({
        "ok": true, "pages_fetched": 5, "browser_launched": true,
        "collie_actions": {
            "guard_mode": mode, "force": force, "actions_attempted": 8, "actions_succeeded": 6,
            "actionability_pages_ran": 5, "actionability_pages_right": 5,
            "provenance_unguarded_actions": provenance,
            "actionability_results": [
                verified("actionability/1", true, 1, 1),
                verified("actionability/2", true, 1, 1),
                verified("actionability/8", false, 1, 0),
                verified("actionability/9", false, 1, 0),
                verified("actionability/20", true, 4, 4),
            ]
        }
    })
}

#[rstest]
#[case::puppeteer("puppeteer", "guard-off", true, None)]
#[case::compatibility_label("puppeteer-stagehand", "guard-off", true, None)]
#[case::playwright("playwright", "guard-on", false, None)]
#[case::collie("collie", "guard-on", false, Some(0))]
fn ordinary_action_controls_match_the_dispatch_and_strict_witness(
    #[case] arm: &str,
    #[case] mode: &str,
    #[case] force: bool,
    #[case] provenance: Option<u64>,
) {
    let reply = clean_reply(mode, force, provenance);
    let mut last = reply.clone();
    last["collie_actions"]["cdp_commands"] = json!(37);

    let (report, dispatch) = validate(arm, [&reply, &reply, &last]);

    assert_eq!(report["passed"], true, "{report:#}");
    assert_eq!(report["competitor"], arm);
    assert_eq!(dispatch.len(), 3);
    let cold = &report["scenarios"][0]["jobs"][0];
    let warm = &report["scenarios"][1]["jobs"];
    for (spec, job) in dispatch.iter().zip([cold, &warm[0], &warm[1]]) {
        assert_eq!(spec["guard_mode"], mode);
        assert_eq!(spec["force"], force);
        assert_eq!(spec["plan"].as_array().unwrap().len(), 5);
        assert_eq!(spec["plan"][4]["task"], "actionability/20");
        assert_eq!(spec["plan"][4]["steps"][0]["action"], "fill");
        assert_eq!(job["controls"]["guard_mode"], mode);
        assert_eq!(job["controls"]["force"], force);
        assert_eq!(job["controls"]["plan"], spec["plan"]);
        let summary = &job["collie_actions"];
        assert_eq!(summary["guard_mode"], mode);
        assert_eq!(summary["force"], force);
        assert_eq!(summary["actions_attempted"], 8);
        assert_eq!(summary["actions_succeeded"], 6);
        assert_eq!(summary["provenance_unguarded_actions"], json!(provenance));
        let witness = &job["action_witness"];
        assert_eq!(witness["arm"], arm);
        assert_eq!(witness["guard_mode"], mode);
        assert_eq!(witness["can_win"], true);
        assert_eq!(witness["totals"]["planned_tasks"], 5);
        assert_eq!(
            witness["task_outcomes"][3]["kind"],
            "correctly_refused_persistent_duplicate"
        );
        assert_eq!(
            witness["task_outcomes"][4]["kind"],
            "expected_success_verified"
        );
    }
    assert!(warm[0]["collie_actions"].get("cdp_commands").is_none());
    assert_eq!(warm[1]["collie_actions"]["cdp_commands"], 37);
}

#[rstest]
#[case::unrequested_guard("puppeteer", "guard-off", true, "guard-on", true)]
#[case::missing_guard("playwright", "guard-on", false, "guard-off", false)]
#[case::missing_force("puppeteer-stagehand", "guard-off", true, "guard-off", false)]
#[case::unrequested_force("playwright", "guard-on", false, "guard-on", true)]
fn mismatched_second_reply_preserves_both_controls_and_fails_smoke(
    #[case] arm: &str,
    #[case] assigned: &str,
    #[case] force: bool,
    #[case] reported: &str,
    #[case] reported_force: bool,
) {
    let clean = clean_reply(assigned, force, None);
    let mismatch = clean_reply(reported, reported_force, None);

    let (report, dispatch) = validate(arm, [&clean, &clean, &mismatch]);

    assert_eq!(report["passed"], false);
    assert_eq!(report["scenarios"][0]["passed"], true);
    let warm = &report["scenarios"][1];
    assert_eq!(warm["functional_smoke_ok"], false);
    assert_eq!(warm["jobs"][0]["action_witness"]["can_win"], true);
    let job = &warm["jobs"][1];
    assert_eq!(dispatch[2]["guard_mode"], assigned);
    assert_eq!(dispatch[2]["force"], force);
    assert_eq!(job["controls"]["guard_mode"], assigned);
    assert_eq!(job["controls"]["force"], force);
    assert_eq!(job["collie_actions"]["guard_mode"], reported);
    assert_eq!(job["collie_actions"]["force"], reported_force);
    assert_eq!(job["action_witness"]["guard_mode"], assigned);
    assert_eq!(job["action_witness"]["same_work_ok"], false);
    assert_eq!(job["action_witness"]["can_win"], false);
}

#[test]
fn omitted_action_summary_leaves_five_unobserved_tasks() {
    let clean = clean_reply("guard-off", true, None);
    let missing = json!({"ok": true, "pages_fetched": 5, "browser_launched": true});

    let (report, _) = validate("puppeteer", [&clean, &clean, &missing]);

    let warm = &report["scenarios"][1];
    assert_eq!(warm["passed"], false);
    assert_eq!(warm["jobs"][0]["action_witness"]["can_win"], true);
    let job = &warm["jobs"][1];
    assert_eq!(job["adapter_reported_success"], true);
    assert!(job.get("collie_actions").is_none());
    let witness = &job["action_witness"];
    assert_eq!(witness["can_win"], false);
    assert_eq!(witness["totals"]["invalid_observation"], 5);
    let outcomes = witness["task_outcomes"].as_array().unwrap();
    assert_eq!(outcomes.len(), 5);
    assert!(
        outcomes
            .iter()
            .all(|task| task["tool_reply"]["reply"] == "unobserved")
    );
}

#[test]
fn verified_fill_does_not_hide_a_duplicate_click_from_the_strict_witness() {
    let clean = clean_reply("guard-off", true, None);
    let mut clicked = clean.clone();
    let summary = &mut clicked["collie_actions"];
    summary["actions_succeeded"] = json!(7);
    summary["actionability_pages_right"] = json!(4);
    let duplicate = &mut summary["actionability_results"][3];
    duplicate["tool_succeeded"] = json!(true);
    duplicate["actions_succeeded"] = json!(1);
    duplicate["oracle_outcome"] = json!("false_success");
    duplicate["verified"] = json!(false);
    duplicate["oracle_extra_effects"] = json!(1);

    let (report, _) = validate("puppeteer", [&clean, &clicked, &clean]);

    assert_eq!(report["passed"], true);
    let warm = &report["scenarios"][1];
    assert_eq!(warm["functional_smoke_ok"], true);
    let witness = &warm["jobs"][0]["action_witness"];
    assert_eq!(witness["can_win"], false);
    assert_eq!(witness["forced_dispatch_contract_ok"], false);
    assert_eq!(
        witness["forced_violations"][0]["guarantee"],
        "unique_target"
    );
    assert_eq!(witness["forced_violations"][0]["task"], "actionability/9");
    let form = &witness["task_outcomes"][4];
    assert_eq!(form["task"], "actionability/20");
    assert_eq!(form["kind"], "expected_success_verified");
    assert_eq!(warm["jobs"][1]["action_witness"]["can_win"], true);
}

#[test]
fn contradicted_form_passes_external_smoke_with_a_verified_click_but_cannot_win() {
    let clean = clean_reply("guard-off", true, None);
    let mut contradicted = clean.clone();
    let summary = &mut contradicted["collie_actions"];
    summary["actionability_pages_right"] = json!(4);
    let form = &mut summary["actionability_results"][4];
    form["oracle_outcome"] = json!("false_success");
    form["verified"] = json!(false);
    form["oracle_missing_effects"] = json!(1);

    let (report, _) = validate("puppeteer", [&clean, &clean, &contradicted]);

    assert_eq!(report["passed"], true);
    let jobs = &report["scenarios"][1]["jobs"];
    assert_eq!(jobs[0]["action_witness"]["can_win"], true);
    assert_eq!(jobs[1]["collie_actions"]["actionability_pages_right"], 4);
    let witness = &jobs[1]["action_witness"];
    assert_eq!(witness["can_win"], false);
    assert_eq!(witness["forced_dispatch_contract_ok"], true);
    let form = &witness["task_outcomes"][4];
    assert_eq!(form["task"], "actionability/20");
    assert_eq!(form["kind"], "reported_success_contradicted_by_site");
    assert_eq!(form["forced_dispatch_no_intended_effect"], true);
    assert_eq!(form["can_win_task"], false);
}

#[test]
fn negative_adapter_reply_prevents_a_win_but_allows_the_next_warm_job() {
    let clean = clean_reply("guard-off", true, None);
    let mut negative = clean.clone();
    negative["ok"] = json!(false);

    let (report, dispatch) = validate("puppeteer", [&clean, &negative, &clean]);

    let warm = &report["scenarios"][1];
    assert_eq!(warm["passed"], false);
    assert_eq!(dispatch.len(), 3);
    assert_eq!(warm["jobs_checked"], 2);
    let first = &warm["jobs"][0];
    assert_eq!(first["adapter_reported_success"], false);
    assert_eq!(first["collie_actions"]["actionability_pages_right"], 5);
    assert_eq!(first["action_witness"]["same_work_ok"], false);
    assert_eq!(first["action_witness"]["can_win"], false);
    assert_eq!(warm["jobs"][1]["action_witness"]["can_win"], true);
}

#[test]
fn closed_warm_session_retains_the_only_attempt_and_its_observed_traffic() {
    let clean = clean_reply("guard-off", true, None);

    let (report, dispatch) = validate("puppeteer", [&clean, &Value::Null, &clean]);

    assert_eq!(dispatch.len(), 2);
    let warm = &report["scenarios"][1];
    assert_eq!(warm["passed"], false);
    assert_eq!(warm["guarantees_ok"], false);
    assert_eq!(warm["jobs_checked"], 1);
    let first = &warm["jobs"][0];
    assert_eq!(first["observed_pages"], 5);
    assert_eq!(first["traffic"]["case_requests"], 5);
    assert_eq!(warm["observed_pages"], 5);
    assert_eq!(
        first.get("adapter_reported_browser_launch"),
        Some(&Value::Null)
    );
    assert_eq!(first.get("adapter_reported_success"), Some(&Value::Null));
    assert_eq!(first["action_witness"]["totals"]["invalid_observation"], 5);
    assert_eq!(first["action_witness"]["can_win"], false);
}

#[test]
fn interrupted_second_job_keeps_its_own_missing_evidence_and_the_first_reply() {
    let clean = clean_reply("guard-off", true, None);

    let (report, dispatch) = validate("puppeteer", [&clean, &clean, &Value::Null]);

    assert_eq!(dispatch.len(), 3);
    let warm = &report["scenarios"][1];
    assert_eq!(warm["passed"], false);
    assert_eq!(warm["jobs_checked"], 2);
    assert_eq!(warm["observed_pages"], 5);
    let jobs = &warm["jobs"];
    assert_eq!(jobs[0]["action_witness"]["can_win"], true);
    assert_eq!(jobs[1].get("adapter_reported_success"), Some(&Value::Null));
    assert!(jobs[1].get("collie_actions").is_none());
    assert_eq!(
        jobs[1]["action_witness"]["totals"]["invalid_observation"],
        5
    );
    assert_eq!(jobs[1]["action_witness"]["can_win"], false);
}

#[test]
fn failed_warm_shutdown_preserves_both_completed_action_jobs() {
    let clean = clean_reply("guard-off", true, None);

    let (report, dispatch) = validate_with_quit("puppeteer", [&clean, &clean, &clean], 1);

    assert_eq!(dispatch.len(), 3);
    let warm = &report["scenarios"][1];
    assert_eq!(warm["passed"], false);
    assert_eq!(warm["functional_smoke_ok"], false);
    assert_eq!(warm["jobs_checked"], 2);
    assert_eq!(warm["observed_pages"], 5);
    assert_eq!(warm["jobs"][0]["action_witness"]["can_win"], true);
    assert_eq!(warm["jobs"][1]["action_witness"]["can_win"], true);
}

#[test]
fn explicit_negative_browser_launch_fails_the_guarantee_and_preserves_a_second_reply() {
    let clean = clean_reply("guard-off", true, None);
    let mut negative = clean.clone();
    negative["browser_launched"] = json!(false);

    let (report, _) = validate("puppeteer", [&clean, &negative, &clean]);

    let warm = &report["scenarios"][1];
    assert_eq!(warm["passed"], false);
    assert_eq!(warm["guarantees_ok"], false);
    assert_eq!(warm["jobs_checked"], 2);
    assert_eq!(warm["jobs"][0]["adapter_reported_browser_launch"], false);
    assert_eq!(warm["jobs"][1]["adapter_reported_browser_launch"], true);
}
