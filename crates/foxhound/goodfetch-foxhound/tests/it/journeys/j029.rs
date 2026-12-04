//! J-029, "Run a program through a provider adapter and see one exit per
//! Session and its proxy bytes in Usage", on the `foxhound-cli` surface
//! (ADRs 0021, 0063, 0075, 0088, 0094 and 0101): Collie's Journey, given
//! Foxhound's shipped executable.

use std::path::Path;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_client::journey_steps::j029 as j029_steps;
use goodfetch_test_support::JourneyRun;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// Covers: story:8-88, story:8-89, story:8-90, story:8-92
#[test]
fn foxhound_cli() {
    let mut run = JourneyRun::start(
        "J-029",
        "foxhound-cli",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-029's foxhound-cli variant starts");
    j029_steps::run_provider_proxy_journey(&mut run);
    run.finish()
        .expect("J-029's document is written")
        .assert_proved();
}
