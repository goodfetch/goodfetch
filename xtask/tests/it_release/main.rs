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

mod browser_releases;
mod chromium_expectations;
mod chromium_gate;
mod chromium_package;
mod chromium_protocol;
mod chromium_regenerate;
mod chromium_surfaces;
#[cfg(unix)]
mod cross_compile;
mod deploy_templates;
mod fuzz_nightly;
mod image_pins;
mod kennel_manifest;
mod lazyfs_build;
mod notices;
mod os_services;
mod perf;
mod perf_ceilings;
mod perf_drift;
#[cfg(unix)]
mod perf_reference;
#[cfg(unix)]
mod perf_run;
mod perf_script;
#[cfg(unix)]
mod pgo;
mod plugin_index_workflows;
mod release;
mod release_assets;
mod release_benchmark;
mod release_build;
mod release_ceilings;
mod release_clean_up_pin;
mod release_cloud_run;
mod release_deploy_smoke;
mod release_digests;
#[cfg(unix)]
mod release_line;
mod release_nightly;
mod release_oci_helm;
mod release_package;
mod release_private_fuzz;
mod release_publish;
mod release_python_index;
mod release_rehearsal;
mod release_signing;
mod release_size_ci;
mod release_suite;
mod release_v8;
mod release_workflow;
mod rss;
mod runtimes;
mod seccomp;
mod semver_checks;
mod size;
mod skew_jobs;
mod skew_script;
mod static_pie;
mod targets;
mod tlc;
mod watchlist;
