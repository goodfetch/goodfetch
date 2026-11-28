//! J-052, "Install a Plugin from a local OCI registry, approve it and run with
//! it", on the `cli` surface (ADRs 0033, 0063, 0075 and 0094; ticket #1092).

use std::path::Path;

use goodfetch_protocol::home::RUN_TRACE_PLUGIN_CALLS;
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{JourneyRun, run_plugin_journey_add_and_run};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// Covers: story:7-2, story:7-10
#[test]
fn cli() {
    let mut run = JourneyRun::start("J-052", "cli", Path::new(COLLIE), ResultDocument::journey)
        .expect("J-052's cli variant starts");
    let layout = HomeLayout::of(run.env().home());
    let policy_path = layout.operator_policy();
    let trace_path = layout.run_trace("plugin-journey", RUN_TRACE_PLUGIN_CALLS);
    run_plugin_journey_add_and_run(&mut run, &policy_path, &trace_path);
    run.finish()
        .expect("J-052's document is written")
        .assert_proved();
}
