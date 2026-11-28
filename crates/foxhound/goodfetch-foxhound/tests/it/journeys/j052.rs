//! J-052, "Install a Plugin from a local OCI registry, approve it and run with
//! it", on the `foxhound-cli` surface (ADRs 0033, 0063, 0075 and 0094; ticket
//! #1092): Collie's Journey, given Foxhound's shipped executable.

use std::path::Path;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_support::JourneyRun;

#[path = "../../../../../goodfetch-collie/tests/it/journeys/j052_steps.rs"]
mod j052_steps;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// Covers: story:7-2, story:7-10
#[test]
fn foxhound_cli() {
    let mut run = JourneyRun::start(
        "J-052",
        "foxhound-cli",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-052's foxhound-cli variant starts");
    j052_steps::run_plugin_journey_add_and_run(&mut run);
    run.finish()
        .expect("J-052's document is written")
        .assert_proved();
}
