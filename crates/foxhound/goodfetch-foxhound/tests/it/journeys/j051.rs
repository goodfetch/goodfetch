//! J-051, "Resume a run whose third-party Plugin changed, refused then
//! accepted with `--accept-plugin-change`", on the `foxhound-cli` surface
//! (ADRs 0033, 0063 and 0094; ticket #1036): Collie's Journey, given
//! Foxhound's shipped executable.

use std::path::Path;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_support::JourneyRun;

#[path = "../../../../../goodfetch-collie/tests/it/journeys/j051_steps.rs"]
mod j051_steps;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// Covers: story:7-98
#[test]
fn foxhound_cli() {
    let mut run = JourneyRun::start(
        "J-051",
        "foxhound-cli",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-051's foxhound-cli variant starts");
    j051_steps::run_plugin_resume_journey(&mut run);
    run.finish()
        .expect("J-051's document is written")
        .assert_proved();
}
