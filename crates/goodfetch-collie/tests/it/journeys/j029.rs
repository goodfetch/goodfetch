//! J-029, "Run a program through a provider adapter and see one exit per
//! Session and its proxy bytes in Usage", on the `cli` surface (ADRs 0021,
//! 0063, 0075, 0088 and 0101; ticket #891): a person names an Oxylabs
//! account in user configuration, its endpoint the Proving ground's forward
//! proxy, which reads Oxylabs' sticky usernames, runs Collie's shipped
//! executable as `daemon run`, and a program of theirs, a Client speaking
//! the protocol, runs two Sessions through the `oxylabs` adapter.

use std::path::Path;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_client::journey_steps::j029 as j029_steps;
use goodfetch_test_support::JourneyRun;

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// Covers: story:8-88, story:8-89, story:8-90, story:8-92
#[test]
fn cli() {
    let mut run = JourneyRun::start("J-029", "cli", Path::new(COLLIE), ResultDocument::journey)
        .expect("J-029's cli variant starts");
    j029_steps::run_provider_proxy_journey(&mut run);
    run.finish()
        .expect("J-029's document is written")
        .assert_proved();
}
