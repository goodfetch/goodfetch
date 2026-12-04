//! J-027, "Switch a security control off for one run, then export the
//! Audit log and verify its chain", on the `foxhound-cli` surface (ADRs
//! 0014, 0016, 0063, 0075, 0092 and 0094): Collie's smoke Journey, given
//! Foxhound's shipped executable.

use std::path::Path;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_client::journey_steps::j027 as j027_steps;
use goodfetch_test_support::JourneyRun;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// Covers: story:4-56, story:4-69, story:4-70, story:4-71, story:4-74, row:compliance-security-privacy
#[test]
fn foxhound_cli() {
    let mut run = JourneyRun::start(
        "J-027",
        "foxhound-cli",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-027's foxhound-cli variant starts");
    j027_steps::run_audit_security_switch_journey(&mut run);
    run.finish()
        .expect("J-027's document is written")
        .assert_proved();
}
