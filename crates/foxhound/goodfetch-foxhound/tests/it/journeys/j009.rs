//! J-009, "See where each setting's value comes from", on the
//! `foxhound-cli` surface (ADRs 0063 and 0075): Collie's Journey, given
//! Foxhound's shipped executable, which keeps Collie's behaviour. A person
//! sets one setting in user configuration, the same one and a second in
//! project configuration, and asks `config explain` where each effective
//! value comes from, in a Goodfetch home and a project folder of the
//! test's own.
#![expect(
    clippy::disallowed_methods,
    reason = "the person's steps write their configuration files"
)]

use std::fs;
use std::path::Path;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_support::JourneyRun;
use serde_json::{Value, json};

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// Covers: story:3-89, row:RT-22
#[test]
fn foxhound_cli() {
    let mut run = JourneyRun::start(
        "J-009",
        "foxhound-cli",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-009's foxhound-cli variant starts");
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
            .unwrap();
        },
    );
    run.step("Ask where each effective value comes from", |run| {
        let output = run
            .command()
            .args(["config", "explain", "timeout", "--json"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        explained = serde_json::from_slice(&output.stdout).unwrap();
    });

    let by_key = |key: &str| {
        explained["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|setting| setting["key"] == key)
            .cloned()
            .unwrap()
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

    run.finish()
        .expect("J-009's document is written")
        .assert_proved();
}
