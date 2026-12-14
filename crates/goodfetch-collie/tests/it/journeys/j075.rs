//! J-075, "Prove a process Plugin's declared capabilities with `plugin test`
//! from the installed executable, and see them in `plugin list`", on `cli`
//! (ADRs 0033, 0043, 0063 and 0094; ticket #212).

use std::path::Path;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_client::journey_steps::j075 as j075_steps;
use goodfetch_test_support::JourneyRun;

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// Covers: `story:2-51`, `story:2-52`, `story:2-77`, `story:7-80`, `command:plugin.list`
#[test]
fn cli() {
    let mut run = JourneyRun::start("J-075", "cli", Path::new(COLLIE), ResultDocument::journey)
        .expect("J-075's cli variant starts");
    j075_steps::run_plugin_test_journey(&mut run);
    run.finish()
        .expect("J-075's document is written")
        .assert_proved();
}
