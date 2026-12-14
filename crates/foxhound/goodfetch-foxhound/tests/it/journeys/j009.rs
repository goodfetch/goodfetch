//! J-009, "See where each setting's value comes from", on the
//! `foxhound-cli` surface (ADRs 0063 and 0075): Collie's Journey, given
//! Foxhound's shipped executable, which keeps Collie's behaviour. A person
//! sets one setting in user configuration, the same one and a second in
//! project configuration, and asks `config explain` where each effective
//! value comes from, in a Goodfetch home and a project folder of the
//! test's own.

use std::path::Path;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_client::journey_steps::j009 as j009_steps;
use goodfetch_test_support::JourneyRun;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// Covers: `story:3-89`, `row:RT-22`
#[test]
fn foxhound_cli() {
    let mut run = JourneyRun::start(
        "J-009",
        "foxhound-cli",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-009's foxhound-cli variant starts");
    j009_steps::run_config_explain_journey(&mut run);
    run.finish()
        .expect("J-009's document is written")
        .assert_proved();
}
