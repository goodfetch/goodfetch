//! J-015, "Run the Daemon in the foreground, drain it with `SIGTERM` and
//! resume its runs when it starts again", on the `foxhound-cli` surface
//! (ADRs 0049, 0063, 0075 and 0094): Collie's Journey, given Foxhound's
//! shipped executable.

use std::path::Path;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_client::journey_steps::j015 as j015_steps;
use goodfetch_test_support::JourneyRun;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// Covers: story:3-98, story:3-99
#[test]
fn foxhound_cli() {
    let mut run = JourneyRun::start(
        "J-015",
        "foxhound-cli",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-015's foxhound-cli variant starts");
    j015_steps::run_foreground_daemon_journey(&mut run);
    run.finish()
        .expect("J-015's document is written")
        .assert_proved();
}
