//! Fail-closed macOS Kennel measurement CLI (`goodfetch-kennel-measure`).
//!
//! Replaces `kennel/scripts/measure.sh` (Spec #4669 / #4683). Emits tagged
//! Spec #4659 `Metric<T>`, `HostIdentityHard` (`host_hard_hash`), and
//! `HostIdentitySoft` JSON, exiting non-zero whenever a required probe is
//! denied, returns zero samples, or runs on an unsupported platform.

use std::process::ExitCode;

use goodfetch_kennel::measure::execute_cli;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[expect(
        clippy::disallowed_methods,
        reason = "CLI output writer is one of STYLE.md's three permitted stdout/stderr writers"
    )]
    let mut stdout = std::io::stdout().lock();
    #[expect(
        clippy::disallowed_methods,
        reason = "CLI diagnostic writer is one of STYLE.md's three permitted stdout/stderr writers"
    )]
    let mut stderr = std::io::stderr().lock();
    execute_cli(&args, &mut stdout, &mut stderr)
}
