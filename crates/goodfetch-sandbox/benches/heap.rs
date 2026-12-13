//! `goodfetch-sandbox` heap metrics under gungraun's DHAT (ADR 0071).

use goodfetch_confinement::launch::LaunchError;
use gungraun::prelude::*;
use gungraun::{ExitWith, Sandbox, Tool};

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
    config = BinaryBenchmarkConfig::default()
        .sandbox(Sandbox::new(true))
        .default_tool(Tool::DHAT),
    binary_benchmark_groups = sandbox
);
