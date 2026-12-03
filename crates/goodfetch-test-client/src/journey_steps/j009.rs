//! Shared runner for J-009 (`J-009@cli` and `J-009@foxhound-cli`, ADRs 0063
//! and 0075).
#![expect(
    clippy::disallowed_methods,
    reason = "test-only Journey helper runs synchronously on the test thread, never an async worker"
)]

use std::fs;

use goodfetch_test_support::JourneyRun;
use serde_json::{Value, json};

/// Runs J-009's two steps and two expectations on `run`, shared between
/// `J-009@cli` (Collie) and `J-009@foxhound-cli` (Foxhound).
///
/// # Panics
///
/// Panics if writing the test configuration, running `config explain`, or any
/// Journey assertion fails.
pub fn run_config_explain_journey<C>(run: &mut JourneyRun<C>) {
    let mut explained = Value::Null;

    run.step(
        "Set one setting in the user configuration, and set it and a second setting in the project configuration",
        |run| {
            run.env()
                .user_configuration("timeout.navigation = 45000\n");
            fs::write(
                run.env().folder().join("goodfetch.toml"),
                "version = \"0.1\"\n\n[settings.timeout]\nnavigation = 60000\nfirst_byte = 10000\n",
            )
            .expect("project configuration file writes");
        },
    );
    run.step("Ask where each effective value comes from", |run| {
        let output = run
            .command()
            .args(["config", "explain", "timeout", "--json"])
            .output()
            .expect("config explain command runs");
        assert!(output.status.success(), "{output:?}");
        explained =
            serde_json::from_slice(&output.stdout).expect("config explain stdout is valid JSON");
    });

    let by_key = |key: &str| {
        explained["settings"]
            .as_array()
            .expect("config explain JSON includes settings array")
            .iter()
            .find(|setting| setting["key"] == key)
            .cloned()
            .expect("expected setting key is present in config explain output")
    };
    let shown = |setting: Value| {
        json!({
            "value": setting["value"],
            "layer": setting["layer"],
            "locked_by": setting.get("locked_by"),
        })
    };

    run.check(
        "Each effective value is shown with the layer that set it and the layer that locked it, or none: the project configuration for the setting both configurations set, and the built-in default for a setting no layer set",
        |_| {
            assert_eq!(
                (
                    shown(by_key("timeout.navigation")),
                    shown(by_key("timeout.first_byte")),
                    shown(by_key("timeout.run")),
                ),
                (
                    json!({ "value": 60000, "layer": "project_configuration", "locked_by": null }),
                    json!({ "value": 10000, "layer": "project_configuration", "locked_by": null }),
                    json!({ "value": null, "layer": "default", "locked_by": null }),
                )
            );
        },
    );
    run.check(
        "The setting both configurations set shows the project configuration's value, since no lower layer locked it",
        |_| {
            assert_eq!(by_key("timeout.navigation")["value"], json!(60000));
        },
    );
}
