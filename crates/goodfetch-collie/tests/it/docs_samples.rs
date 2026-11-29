//! Runs Collie's `trycmd` console samples, `rmcp` MCP request/answer pairs,
//! and `rustdoc` fixture against a local Proving ground (ADRs 0068, 0070 and 0097).

use std::path::{Path, PathBuf};

use goodfetch_test_support::docs_samples::{
    run_rmcp_docs_samples, run_rustdoc_proving_ground_fixture, run_trycmd_docs_samples,
};

use crate::COLLIE;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

#[test]
fn trycmd_docs_samples_run_against_local_proving_ground() {
    run_trycmd_docs_samples(
        "collie",
        "goodfetch-collie",
        Path::new(COLLIE),
        &repo_root(),
    )
    .expect("Collie trycmd docs samples must pass");
}

#[test]
fn rmcp_docs_samples_run_against_local_proving_ground() {
    run_rmcp_docs_samples("collie", Path::new(COLLIE), &repo_root())
        .expect("Collie rmcp docs samples must pass");
}

#[test]
fn rustdoc_fixture_runs_against_local_proving_ground() {
    run_rustdoc_proving_ground_fixture().expect("Collie rustdoc fixture must pass");
}
