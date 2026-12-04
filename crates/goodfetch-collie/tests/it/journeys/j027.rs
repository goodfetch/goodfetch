//! J-027, "Switch a security control off for one run, then export the
//! Audit log and verify its chain", on the `cli` surface (ADRs 0014, 0016,
//! 0063, 0075 and 0092): a person names the runs' key-encryption key by a
//! Secret reference in user configuration, starts one run with
//! `security.audit_chain` off and another with every control on through
//! Collie's shipped executable, reads the first run's report, then exports
//! the Audit log and verifies the export and the log itself.

use std::path::Path;

use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_client::journey_steps::j027 as j027_steps;
use goodfetch_test_support::JourneyRun;

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// Covers: story:4-56, story:4-69, story:4-70, story:4-71, story:4-74, row:compliance-security-privacy
#[test]
fn cli() {
    let mut run = JourneyRun::start("J-027", "cli", Path::new(COLLIE), ResultDocument::journey)
        .expect("J-027's cli variant starts");
    j027_steps::run_audit_security_switch_journey(&mut run);
    run.finish()
        .expect("J-027's document is written")
        .assert_proved();
}
