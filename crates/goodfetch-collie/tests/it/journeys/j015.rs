//! J-015, "Run the Daemon in the foreground, drain it with `SIGTERM` and
//! resume its runs when it starts again", on the `cli` surface (ADRs 0049,
//! 0063 and 0075): a person runs Collie's shipped executable as `daemon
//! run`, configured by a user configuration file and an environment
//! variable, and a program of theirs, a Client speaking the protocol, runs
//! two runs on it, each visiting its share of the Proving ground's catalog
//! in a browser, across a `SIGTERM` and a second start.

use std::path::Path;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_client::journey_steps::j015 as j015_steps;
use goodfetch_test_support::JourneyRun;

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// Covers: story:3-98, story:3-99
#[test]
fn cli() {
    let mut run = JourneyRun::start("J-015", "cli", Path::new(COLLIE), ResultDocument::journey)
        .expect("J-015's cli variant starts");
    j015_steps::run_foreground_daemon_journey(&mut run);
    run.finish()
        .expect("J-015's document is written")
        .assert_proved();
}
