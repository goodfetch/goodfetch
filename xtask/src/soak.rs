//! Dedicated on-demand runner for multi-hour soaks and heavy endurance
//! benchmarks (Spec `#4668`, `#4677`, `#4678`, `#4679`, `#4681`, `#4682`).
//!
//! All targets dispatched here are marked `#[ignore = "on-demand soak"]` or
//! `#[ignore = "on-demand benchmark"]` so neither PR merge gates (`T1`/`T2`)
//! nor `nextest-t3` run them un-isolated, while `xtask nextest-parity` stays
//! intact.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context as _, Result};

use crate::child_cargo;
use crate::environment::Environment;
use crate::output;

/// On-demand soak and endurance benchmark targets (`Spec #4668`).
#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Runs `collie_browser_soak` (`#[ignore = "on-demand soak"]`, `#4677`).
    Collie(SoakArgs),
    /// Runs `foxhound_disk_soak` (`#[ignore = "on-demand soak"]`, `#4678`).
    Foxhound(SoakArgs),
    /// Runs the `1M`-URL `run.resume` timing benchmark (`#[ignore = "on-demand benchmark"]`, `#4679`).
    Resume1m(BenchmarkArgs),
    /// Runs the `1/2/4/8`-Partition USL sweep (`#[ignore = "on-demand benchmark"]`, `#4681`).
    Usl(BenchmarkArgs),
    /// Runs the archive, monitoring, and news Recipe benchmarks (`#[ignore = "on-demand benchmark"]`, `#4682`).
    Recipes(BenchmarkArgs),
}

/// Shared options for multi-hour soak invocations.
#[derive(Clone, Debug, clap::Args)]
pub(crate) struct SoakArgs {
    /// Target soak duration in seconds (defaults to the test's multi-hour duration).
    #[arg(long)]
    duration_secs: Option<u64>,
    /// Optional fixed cycle cap (useful for bounded smoke verification).
    #[arg(long)]
    cycles: Option<usize>,
    /// Optional warmup cycles discarded before steady-state trend evaluation.
    #[arg(long)]
    warmup_cycles: Option<usize>,
    /// Optional output path for the structured JSON soak evaluation report.
    #[arg(long)]
    report: Option<PathBuf>,
    /// Print the resolved `cargo test` command without executing it.
    #[arg(long)]
    dry_run: bool,
}

/// Shared options for on-demand endurance/scaling benchmarks.
#[derive(Clone, Debug, clap::Args)]
pub(crate) struct BenchmarkArgs {
    /// Optional output path for the structured JSON benchmark report.
    #[arg(long)]
    report: Option<PathBuf>,
    /// Print the resolved `cargo test` command without executing it.
    #[arg(long)]
    dry_run: bool,
}

/// Resolved `cargo test` invocation for an on-demand soak or benchmark.
///
/// Runs via `cargo test` directly rather than `cargo nextest run` so multi-hour
/// soaks and long endurance benchmarks are not killed at nextest's 300-second
/// `[profile.default]` `slow-timeout` cap.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Plan {
    package: &'static str,
    test_target: &'static str,
    test_name: &'static str,
    env_vars: Vec<(String, String)>,
}

impl Plan {
    fn for_command(command: &Command) -> Self {
        match command {
            Command::Collie(args) => Self {
                package: "goodfetch-collie",
                test_target: "it",
                test_name: "browser::soak::collie_browser_soak",
                env_vars: soak_env_vars(args),
            },
            Command::Foxhound(args) => Self {
                package: "goodfetch-foxhound",
                test_target: "it",
                test_name: "soak::foxhound_disk_soak",
                env_vars: soak_env_vars(args),
            },
            Command::Resume1m(args) => Self {
                package: "goodfetch-foxhound",
                test_target: "it",
                test_name: "soak::resume_1m_urls_benchmark",
                env_vars: benchmark_env_vars(args),
            },
            Command::Usl(args) => Self {
                package: "goodfetch-partitioned-crawl",
                test_target: "usl_sweep",
                test_name: "usl_sweep_1_2_4_8_partitions_across_link_skew",
                env_vars: benchmark_env_vars(args),
            },
            Command::Recipes(args) => Self {
                package: "goodfetch-foxhound",
                test_target: "it",
                test_name: "soak::shipped_recipes_benchmark",
                env_vars: benchmark_env_vars(args),
            },
        }
    }

    fn cargo_test_args(&self) -> Vec<String> {
        vec![
            "test".to_owned(),
            "-p".to_owned(),
            self.package.to_owned(),
            "--test".to_owned(),
            self.test_target.to_owned(),
            "--no-fail-fast".to_owned(),
            "--".to_owned(),
            "--ignored".to_owned(),
            "--exact".to_owned(),
            self.test_name.to_owned(),
            "--nocapture".to_owned(),
        ]
    }
}

fn soak_env_vars(args: &SoakArgs) -> Vec<(String, String)> {
    let mut vars = Vec::new();
    if let Some(secs) = args.duration_secs {
        vars.push(("GOODFETCH_SOAK_DURATION_SECS".to_owned(), secs.to_string()));
    }
    if let Some(cycles) = args.cycles {
        vars.push(("GOODFETCH_SOAK_CYCLES".to_owned(), cycles.to_string()));
    }
    if let Some(warmup) = args.warmup_cycles {
        vars.push((
            "GOODFETCH_SOAK_WARMUP_CYCLES".to_owned(),
            warmup.to_string(),
        ));
    }
    if let Some(report) = &args.report {
        vars.push((
            "GOODFETCH_SOAK_REPORT_PATH".to_owned(),
            report.display().to_string(),
        ));
    }
    vars
}

fn benchmark_env_vars(args: &BenchmarkArgs) -> Vec<(String, String)> {
    let mut vars = Vec::new();
    if let Some(report) = &args.report {
        vars.push((
            "GOODFETCH_BENCH_REPORT_PATH".to_owned(),
            report.display().to_string(),
        ));
    }
    vars
}

fn is_dry_run(command: &Command) -> bool {
    match command {
        Command::Collie(args) | Command::Foxhound(args) => args.dry_run,
        Command::Resume1m(args) | Command::Usl(args) | Command::Recipes(args) => args.dry_run,
    }
}

/// Runs or prints the resolved on-demand soak / endurance benchmark command.
pub(crate) fn run(command: &Command, environment: &Environment) -> Result<ExitCode> {
    let plan = Plan::for_command(command);
    let args = plan.cargo_test_args();

    if is_dry_run(command) {
        let mut prefix = String::new();
        for (key, value) in &plan.env_vars {
            prefix.push_str(key);
            prefix.push('=');
            prefix.push_str(value);
            prefix.push(' ');
        }
        output::line(&format!("{prefix}cargo {}", args.join(" ")));
        return Ok(ExitCode::SUCCESS);
    }

    let mut cmd = child_cargo::command(&environment.cargo);
    cmd.current_dir(&environment.root).args(&args);
    for (key, value) in &plan.env_vars {
        cmd.env(key, value);
    }
    let status = cmd
        .status()
        .with_context(|| format!("running on-demand soak target {}", plan.test_name))?;
    if status.success() {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::from(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collie_plan_targets_ignored_collie_browser_soak_with_env_overrides() {
        let cmd = Command::Collie(SoakArgs {
            duration_secs: Some(60),
            cycles: Some(12),
            warmup_cycles: Some(4),
            report: Some(PathBuf::from("report.json")),
            dry_run: true,
        });
        let plan = Plan::for_command(&cmd);
        let args = plan.cargo_test_args();
        assert_eq!(plan.package, "goodfetch-collie");
        assert_eq!(plan.test_target, "it");
        assert_eq!(plan.test_name, "browser::soak::collie_browser_soak");
        assert_eq!(
            args,
            vec![
                "test",
                "-p",
                "goodfetch-collie",
                "--test",
                "it",
                "--no-fail-fast",
                "--",
                "--ignored",
                "--exact",
                "browser::soak::collie_browser_soak",
                "--nocapture",
            ]
        );
        assert!(
            plan.env_vars
                .contains(&("GOODFETCH_SOAK_CYCLES".to_owned(), "12".to_owned()))
        );
    }

    #[test]
    fn foxhound_plan_targets_ignored_foxhound_disk_soak() {
        let cmd = Command::Foxhound(SoakArgs {
            duration_secs: None,
            cycles: None,
            warmup_cycles: None,
            report: None,
            dry_run: true,
        });
        let plan = Plan::for_command(&cmd);
        let args = plan.cargo_test_args();
        assert_eq!(plan.package, "goodfetch-foxhound");
        assert_eq!(plan.test_name, "soak::foxhound_disk_soak");
        assert!(!args.contains(&"nextest".to_owned()));
        assert!(args.contains(&"--ignored".to_owned()));
        assert!(args.contains(&"--exact".to_owned()));
    }
}
