//! `goodfetch-sandbox` startup and argument-rejection instruction counts under
//! gungraun's Callgrind (ADR 0071).
//!
//! Runs the shipped `goodfetch-sandbox` helper without `GOODFETCH_PLUGIN_LAUNCH`
//! so it deterministically exercises startup, allowed-root resolution, and
//! fail-closed request rejection without requiring host user namespaces.

use goodfetch_confinement::launch::LaunchError;
use gungraun::prelude::*;
use gungraun::{ExitWith, Sandbox};

const SANDBOX_BIN: &str = env!("CARGO_BIN_EXE_goodfetch-sandbox");

fn expected_exit() -> ExitWith {
    let status = if cfg!(target_os = "linux") {
        LaunchError::Request.status()
    } else {
        LaunchError::Unsupported.status()
    };
    ExitWith::Code(i32::from(status))
}

#[binary_benchmark]
fn reject_missing_launch() -> gungraun::Command {
    gungraun::Command::new(SANDBOX_BIN)
        .env("GOODFETCH_HOME", "/tmp/goodfetch-sandbox-bench")
        .exit_with(expected_exit())
        .build()
}

binary_benchmark_group!(name = sandbox, benchmarks = [reject_missing_launch]);

main!(
    config = BinaryBenchmarkConfig::default().sandbox(Sandbox::new(true)),
    binary_benchmark_groups = sandbox
);
