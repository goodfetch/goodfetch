//! J-009, "See where each setting's value comes from", on the `cli`
//! surface (ADRs 0063 and 0075): a person sets one setting in user
//! configuration, the same one and a second in project configuration, and
//! asks `config explain` where each effective value comes from, through
//! Collie's shipped executable in a Goodfetch home and a project folder of
//! the test's own.

use std::path::Path;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_client::journey_steps::j009 as j009_steps;
use goodfetch_test_support::JourneyRun;

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// Covers: `story:3-89`, `row:RT-22`
#[test]
fn cli() {
    let mut run = JourneyRun::start("J-009", "cli", Path::new(COLLIE), ResultDocument::journey)
        .expect("J-009's cli variant starts");
    j009_steps::run_config_explain_journey(&mut run);
    run.finish()
        .expect("J-009's document is written")
        .assert_proved();
}
