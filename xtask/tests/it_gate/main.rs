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

mod advisories;
mod affected;
mod agents_drift;
mod all_green;
mod allure;
mod budgets;
mod child_cargo_guard;
#[cfg(unix)]
mod clippy_excluded;
mod commit_messages;
#[cfg(unix)]
mod compiler_cache;
mod container_rm;
mod containment;
#[cfg(unix)]
mod counts;
mod dco;
mod deny_products;
mod dependency_direction;
mod evict_caches;
mod floor_guard;
mod head_order;
#[cfg(unix)]
mod host_env;
mod interrupted_locks;
mod junit_summary;
#[cfg(unix)]
mod lint;
mod mask_writers;
mod modules;
mod no_retry;
mod order_seed;
mod output_scans;
mod quarantine;
mod received_requests;
mod register;
mod register_coverage;
mod repeat;
mod scan;
mod subblock_resume;
mod sweep_target;
mod t3_scheduler;
mod t3_triage;
mod test_health;
mod test_recipe;
mod test_seams;
#[cfg(unix)]
mod tool_versions;
mod wording;
mod workflow_policy;
mod workflow_secrets;
mod workspace_hack;
