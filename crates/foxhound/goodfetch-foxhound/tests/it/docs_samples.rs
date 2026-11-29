//! Runs Foxhound's `trycmd` console samples, `rmcp` MCP request/answer pairs,
//! and `rustdoc` wrong-import check against a local Proving ground
//! (ADRs 0068, 0070 and 0097).

use std::path::{Path, PathBuf};

use goodfetch_test_support::docs_samples::{
    run_rmcp_docs_samples, run_rustdoc_wrong_import_fixture, run_trycmd_docs_samples,
};

use crate::FOXHOUND;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap()
}

#[test]
fn trycmd_docs_samples_run_against_local_proving_ground() {
    run_trycmd_docs_samples(
        "foxhound",
        "goodfetch-foxhound",
        Path::new(FOXHOUND),
        &repo_root(),
    )
    .expect("Foxhound trycmd docs samples must pass");
}

#[test]
fn rmcp_docs_samples_run_against_local_proving_ground() {
    run_rmcp_docs_samples("foxhound", Path::new(FOXHOUND), &repo_root())
        .expect("Foxhound rmcp docs samples must pass");
}

#[test]
fn rustdoc_foxhound_wrong_import_fails_static_check() {
    run_rustdoc_wrong_import_fixture().expect("Foxhound wrong-import rustdoc check must pass");
}
