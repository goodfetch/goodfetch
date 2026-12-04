//! J-051, "Resume a run whose third-party Plugin changed, refused then
//! accepted with `--accept-plugin-change`", on the `cli` surface (ADRs 0033,
//! 0063 and 0094; ticket #1036).

use std::path::Path;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_client::journey_steps::j051 as j051_steps;
use goodfetch_test_support::JourneyRun;

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// Covers: story:7-98
#[test]
fn cli() {
    let mut run = JourneyRun::start("J-051", "cli", Path::new(COLLIE), ResultDocument::journey)
        .expect("J-051's cli variant starts");
    j051_steps::run_plugin_resume_journey(&mut run);
    run.finish()
        .expect("J-051's document is written")
        .assert_proved();
}
