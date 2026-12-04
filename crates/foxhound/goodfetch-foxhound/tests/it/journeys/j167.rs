//! J-167, "Run CLI commands with `--json` and parse one JSON value from
//! stdout on success and on error", on the `foxhound-cli` surface (ADRs
//! 0069 and 0094): Collie's Journey, given Foxhound's shipped executable.

use std::path::Path;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_client::journey_steps::j167 as j167_steps;
use goodfetch_test_support::JourneyRun;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// Covers: story:11-204
#[test]
fn foxhound_cli() {
    let mut run = JourneyRun::start(
        "J-167",
        "foxhound-cli",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-167's foxhound-cli variant starts");
    j167_steps::run_cli_json_stdout_journey(&mut run);
    run.finish()
        .expect("J-167's document is written")
        .assert_proved();
}
