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

mod batch_check;
mod chromium_launch_args;
mod codegen;
mod compat;
mod egress;
mod egress_canary;
mod egress_hosts;
mod egress_named;
mod egress_rules;
mod feature_generators;
#[cfg(unix)]
mod flake_check;
mod gate;
mod gate_hardening;
mod gate_worktree;
mod merge_pr;
#[cfg(unix)]
mod mutants;
mod mutants_typescript;
mod perf_build;
mod pre_merge;
mod quick;
mod stress;
mod test_tiers;
mod test_tools;
