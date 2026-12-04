//! Seam A: `xtask`'s command line, run against fixture workspaces copied into
//! a temporary folder per test (spec #130, Testing Decisions).
#![expect(
    clippy::disallowed_methods,
    reason = "the harness copies fixtures with blocking std::fs and runs xtask as a process; it is no async crate"
)]
#![expect(
    clippy::unwrap_used,
    reason = "test code, where STYLE.md allows unwrap; Clippy's test exemption does not reach integration-test helpers"
)]

#[path = "../common/mod.rs"]
mod common;

mod api_check;
mod artifacts;
mod clients;
mod diagnostic;
mod doc_obligations;
mod docs_reference;
mod docs_samples;
mod docs_site;
mod exercise_audit;
mod existing_code;
mod features;
mod features_report;
mod fixture_size;
mod ignored_sources;
mod ingest;
mod integration_docs;
mod journal;
mod journey_selection;
mod journey_variants;
mod journeys;
mod journeys_recipe;
mod journeys_report;
mod live_check;
mod live_run;
mod load_proofs;
mod minute_ceiling;
mod mocking_lockfile;
mod models;
mod older_engine_recipe;
mod package_dependencies;
mod package_readmes;
mod probes;
mod recordings;
mod refusals;
mod scorecard;
mod screenshots;
mod sdk_api;
mod sdk_exports;
mod sdk_manifests;
mod telemetry;
