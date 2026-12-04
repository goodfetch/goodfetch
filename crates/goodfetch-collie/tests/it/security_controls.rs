//! The switchable security controls through Collie's executable (spec
//! #564's seam; ADRs 0016, 0028 and 0102): one `security.*` setting per
//! control that costs speed, each on by default and settable from the run
//! up, which `config explain security` lists with the layer that set it;
//! an Operator policy that locks one refuses a run's attempt to switch it
//! off with `setting_locked`, and where nothing locks it the run switches
//! it off.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests write the Goodfetch home's Operator policy themselves"
)]

use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{Mode, TestEnv, cli};
use rstest::rstest;
use serde_json::{Value, json};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// `config explain security` lists the seven controls of both Products, each
/// on by default, and the one the user configuration switched off with that
/// layer, marked as weakening.
/// Covers: story:4-74, command:config.explain, setting:security.field_encryption, setting:security.secure_delete, setting:security.resolved_ip_check, setting:security.raw_cdp_egress_proxy, setting:security.browser_sandbox, setting:security.audit_chain, setting:security.redaction
#[test]
fn config_explain_security_lists_every_switchable_control_with_the_layer_that_set_it() {
    let env = TestEnv::new();
    env.user_configuration("security.redaction = false\n");

    let printed = cli(&env, COLLIE)
        .args(["config", "explain", "security", "--json"])
        .run()
        .unwrap();

    let explained: Value = serde_json::from_str(&printed.stdout).unwrap();
    let keys: Vec<Value> = explained["settings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|setting| {
            json!([
                setting["key"],
                setting["value"],
                setting["layer"],
                setting["weakens"],
                setting["products"]
            ])
        })
        .collect();
    assert_eq!(
        keys,
        [
            json!([
                "security.audit_chain",
                true,
                "default",
                false,
                ["collie", "foxhound"]
            ]),
            json!([
                "security.browser_sandbox",
                true,
                "default",
                false,
                ["collie", "foxhound"]
            ]),
            json!([
                "security.field_encryption",
                true,
                "default",
                false,
                ["collie", "foxhound"]
            ]),
            json!([
                "security.raw_cdp_egress_proxy",
                true,
                "default",
                false,
                ["collie", "foxhound"]
            ]),
            json!([
                "security.redaction",
                false,
                "user_configuration",
                true,
                ["collie", "foxhound"]
            ]),
            json!([
                "security.resolved_ip_check",
                true,
                "default",
                false,
                ["collie", "foxhound"]
            ]),
            json!([
                "security.secure_delete",
                true,
                "default",
                false,
                ["collie", "foxhound"]
            ]),
        ]
    );
}

/// Writes an Operator policy that locks the control `security.<control>`
/// on.
fn locking(env: &TestEnv, control: &str) {
    let layout = HomeLayout::of(env.home());
    std::fs::create_dir_all(layout.per_major()).unwrap();
    std::fs::write(
        layout.operator_policy(),
        format!("version = \"0.1\"\n\n[lock.security]\n{control} = true\n"),
    )
    .unwrap();
}

/// What `run start` with the control `security.<control>` switched off
/// answered.
fn started_without(env: &TestEnv, control: &str) -> Value {
    let checked = cli(env, COLLIE)
        .args(["run", "start", "--run-id", "unprotected", "--json"])
        .args(["--set", &format!("security.{control}=false")])
        .mode(Mode::Attached)
        .run()
        .unwrap();
    serde_json::from_str(&checked.stdout).unwrap()
}

/// An Operator policy that locks the switch on refuses the run that
/// switches it off with `setting_locked`, naming the lock; on a home
/// whose policy does not lock it, the same run starts (positive control).
/// Covers: story:4-75, error:setting_locked, command:run.start
#[rstest]
/// Covers: setting:security.audit_chain
#[case::audit_chain("audit_chain")]
/// Covers: story:4-67, setting:security.field_encryption
#[case::field_encryption("field_encryption")]
/// Covers: story:4-67, setting:security.secure_delete
#[case::secure_delete("secure_delete")]
fn an_operator_policy_that_locks_a_switch_refuses_a_run_that_switches_it_off(
    #[case] control: &str,
) {
    let (locked, unlocked) = (TestEnv::new(), TestEnv::new());
    locking(&locked, control);

    let (refused, started) = (
        started_without(&locked, control),
        started_without(&unlocked, control),
    );

    assert_eq!(
        (
            &refused["error"]["code"],
            &refused["error"]["limit"],
            &started["lifecycle"],
        ),
        (
            &json!("setting_locked"),
            &json!({ "key": format!("security.{control}"), "value": true, "layer": "operator_policy" }),
            &json!("running"),
        ),
        "{refused} {started}"
    );
}

/// Covers: story:4-76
#[test]
fn with_security_redaction_off_secrets_remain_masked_in_call_returns() {
    use goodfetch_protocol::catalog::Product;
    use goodfetch_test_client::{Attached, hello};
    use goodfetch_test_support::{Canaries, MESSAGE_DEADLINE, SecretKind};

    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let secret = canaries.plant(SecretKind::RunDataKey).value().to_owned();
    env.user_configuration(
        "security.redaction = false\nrun_state.key_reference = \"env:GF_TEST_REDACT_KEY\"\n",
    );

    let mut engine = Attached::start_with(&env, COLLIE, MESSAGE_DEADLINE, |command| {
        command.env("GF_TEST_REDACT_KEY", &secret);
    });
    engine.send(&hello(Product::Collie));
    let _ = engine.next();
    let started = engine.ask(1, "run.start", &json!({ "run_id": "unredacted" }));
    assert!(started.get("result").is_some(), "{started}");
    let echoed = engine.ask(
        2,
        "sample.echo",
        &json!({ "text": format!("token={secret}") }),
    );
    let finished = engine.ask(3, "run.finish", &json!({ "run_id": "unredacted" }));
    let _ = engine.finish();

    assert!(echoed.get("result").is_some(), "{echoed}");
    let echoed_text = echoed["result"]["text"].as_str().unwrap();
    assert!(
        echoed_text.contains("token="),
        "expected echoed text prefix: {echoed}"
    );
    assert!(
        !echoed_text.contains(&secret),
        "secret must stay masked in call returns even when security.redaction = false: {echoed}"
    );
    let weakened_keys: Vec<&str> = finished["result"]["weakened"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|w| w["key"].as_str())
        .collect();
    assert!(
        weakened_keys.contains(&"security.redaction"),
        "expected security.redaction in weakened: {finished}"
    );
}
