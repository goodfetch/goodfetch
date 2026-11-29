//! J-075, "Prove a process Plugin's declared capabilities with `plugin test`
//! from the installed executable, and see them in `plugin list`", on
//! `foxhound-cli` (ADRs 0033, 0043, 0063 and 0094; ticket #212): Collie's
//! Journey, given Foxhound's shipped executable.

use std::path::Path;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_support::JourneyRun;

#[path = "../../../../../goodfetch-collie/tests/it/journeys/j075_steps.rs"]
mod j075_steps;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// Covers: story:2-51, story:2-52, story:2-77, story:7-80
#[test]
fn foxhound_cli() {
    let mut run = JourneyRun::start(
        "J-075",
        "foxhound-cli",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-075's foxhound-cli variant starts");
    j075_steps::run_plugin_test_journey(&mut run);
    run.finish()
        .expect("J-075's document is written")
        .assert_proved();
}
