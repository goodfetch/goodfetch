//! Dedicated on-demand runner for multi-hour soaks and heavy endurance
//! benchmarks (Spec `#4668`, `#4677`, `#4678`, `#4679`, `#4681`, `#4682`).
//!
//! All targets dispatched here are marked `#[ignore = "on-demand soak"]` or
//! `#[ignore = "on-demand benchmark"]` so neither PR merge gates (`T1`/`T2`)
//! nor `nextest-t3` run them un-isolated, while `xtask nextest-parity` stays
//! intact.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result};

use crate::child_cargo;
use crate::environment::Environment;
use crate::output;
use crate::test_tools::{self, Tool};

/// Default workspace-relative test tool manifest built when
/// `GOODFETCH_TEST_TOOLS` is unset in the caller's environment.
const DEFAULT_TEST_TOOLS_MANIFEST: &str = "target/test-tools.json";

/// Cargo profile matching direct `cargo test` invocations.
const TEST_TOOLS_PROFILE: &str = "test";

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
    required_tools: &'static [Tool],
    test_tools_manifest: PathBuf,
    build_test_tools: bool,
    env_vars: Vec<(String, String)>,
}

impl Plan {
    fn for_command(
        command: &Command,
        configured_test_tools: Option<&Path>,
        base_dir: &Path,
    ) -> Result<Self> {
        let (test_tools_manifest, build_test_tools) = match configured_test_tools {
            Some(manifest) => (resolve_path(manifest, base_dir)?, false),
            None => (
                resolve_path(Path::new(DEFAULT_TEST_TOOLS_MANIFEST), base_dir)?,
                true,
            ),
        };
        let mut env_vars = vec![(
            "GOODFETCH_TEST_TOOLS".to_owned(),
            test_tools_manifest.display().to_string(),
        )];
        let (package, test_target, test_name, required_tools, extra_env) = match command {
            Command::Collie(args) => (
                "goodfetch-collie",
                "it",
                "browser::soak::collie_browser_soak",
                &[Tool::ProvingGround][..],
                soak_env_vars(args, base_dir)?,
            ),
            Command::Foxhound(args) => (
                "goodfetch-foxhound",
                "it",
                "soak::foxhound_disk_soak",
                &[Tool::ProvingGround][..],
                soak_env_vars(args, base_dir)?,
            ),
            Command::Resume1m(args) => (
                "goodfetch-foxhound",
                "it",
                "soak::resume_1m_urls_benchmark",
                &[Tool::ProvingGround][..],
                benchmark_env_vars(args, base_dir)?,
            ),
            Command::Usl(args) => (
                "goodfetch-partitioned-crawl",
                "usl_sweep",
                "usl_sweep_1_2_4_8_partitions_across_link_skew",
                &[Tool::Foxhound, Tool::ProvingGround][..],
                benchmark_env_vars(args, base_dir)?,
            ),
            Command::Recipes(args) => (
                "goodfetch-foxhound",
                "it",
                "soak::shipped_recipes_benchmark",
                &[Tool::ProvingGround][..],
                benchmark_env_vars(args, base_dir)?,
            ),
        };
        env_vars.extend(extra_env);
        Ok(Self {
            package,
            test_target,
            test_name,
            required_tools,
            test_tools_manifest,
            build_test_tools,
            env_vars,
        })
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

/// Resolves a relative path against `base_dir` and returns an absolute path so
/// child `cargo test -p <pkg>` processes (which run in `CARGO_MANIFEST_DIR`)
/// still reference the caller's intended location.
fn resolve_path(path: &Path, base_dir: &Path) -> Result<PathBuf> {
    std::path::absolute(base_dir.join(path))
        .with_context(|| format!("resolving path {}", path.display()))
}

fn soak_env_vars(args: &SoakArgs, base_dir: &Path) -> Result<Vec<(String, String)>> {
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
        let resolved = resolve_path(report, base_dir)?;
        vars.push((
            "GOODFETCH_SOAK_REPORT_PATH".to_owned(),
            resolved.display().to_string(),
        ));
    }
    Ok(vars)
}

fn benchmark_env_vars(args: &BenchmarkArgs, base_dir: &Path) -> Result<Vec<(String, String)>> {
    let mut vars = Vec::new();
    if let Some(report) = &args.report {
        let resolved = resolve_path(report, base_dir)?;
        vars.push((
            "GOODFETCH_BENCH_REPORT_PATH".to_owned(),
            resolved.display().to_string(),
        ));
    }
    Ok(vars)
}

fn is_dry_run(command: &Command) -> bool {
    match command {
        Command::Collie(args) | Command::Foxhound(args) => args.dry_run,
        Command::Resume1m(args) | Command::Usl(args) | Command::Recipes(args) => args.dry_run,
    }
}

/// Runs or prints the resolved on-demand soak / endurance benchmark command.
pub(crate) fn run(command: &Command, environment: &Environment) -> Result<ExitCode> {
    let base_dir =
        std::path::absolute(&environment.root).context("resolving workspace root path")?;
    let plan = Plan::for_command(command, environment.test_tools.as_deref(), &base_dir)?;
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

    if plan.build_test_tools {
        test_tools::build_manifest(
            TEST_TOOLS_PROFILE,
            plan.required_tools,
            &plan.test_tools_manifest,
            environment,
        )?;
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
    use std::ffi::OsString;

    use super::*;

    fn test_base() -> PathBuf {
        std::path::absolute(Path::new("soak-test-root")).expect("resolves test base path")
    }

    #[test]
    fn collie_plan_targets_ignored_collie_browser_soak_with_absolutized_env_overrides() {
        let base = test_base();
        let cmd = Command::Collie(SoakArgs {
            duration_secs: Some(60),
            cycles: Some(12),
            warmup_cycles: Some(4),
            report: Some(PathBuf::from("target/soak-collie.json")),
            dry_run: true,
        });
        let plan = Plan::for_command(&cmd, None, &base).expect("plan builds");
        let args = plan.cargo_test_args();
        let expected_tools = base.join("target/test-tools.json");
        let expected_report = base.join("target/soak-collie.json");
        assert_eq!(plan.package, "goodfetch-collie");
        assert_eq!(plan.test_target, "it");
        assert_eq!(plan.test_name, "browser::soak::collie_browser_soak");
        assert_eq!(plan.required_tools, &[Tool::ProvingGround]);
        assert!(plan.build_test_tools);
        assert_eq!(plan.test_tools_manifest, expected_tools);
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
        assert!(plan.env_vars.contains(&(
            "GOODFETCH_TEST_TOOLS".to_owned(),
            expected_tools.display().to_string(),
        )));
        assert!(
            plan.env_vars
                .contains(&("GOODFETCH_SOAK_CYCLES".to_owned(), "12".to_owned()))
        );
        assert!(plan.env_vars.contains(&(
            "GOODFETCH_SOAK_REPORT_PATH".to_owned(),
            expected_report.display().to_string(),
        )));
    }

    #[test]
    fn foxhound_plan_targets_ignored_foxhound_disk_soak() {
        let base = test_base();
        let cmd = Command::Foxhound(SoakArgs {
            duration_secs: None,
            cycles: None,
            warmup_cycles: None,
            report: None,
            dry_run: true,
        });
        let plan = Plan::for_command(&cmd, None, &base).expect("plan builds");
        let args = plan.cargo_test_args();
        assert_eq!(plan.package, "goodfetch-foxhound");
        assert_eq!(plan.test_name, "soak::foxhound_disk_soak");
        assert_eq!(plan.required_tools, &[Tool::ProvingGround]);
        assert!(plan.build_test_tools);
        assert!(!args.contains(&"nextest".to_owned()));
        assert!(args.contains(&"--ignored".to_owned()));
        assert!(args.contains(&"--exact".to_owned()));
    }

    #[test]
    fn usl_plan_requires_foxhound_and_proving_ground_and_respects_existing_test_tools() {
        let base = test_base();
        let cmd = Command::Usl(BenchmarkArgs {
            report: Some(PathBuf::from("target/usl-report.json")),
            dry_run: true,
        });

        let unset = Plan::for_command(&cmd, None, &base).expect("unset plan builds");
        let expected_tools = base.join("target/test-tools.json");
        let expected_report = base.join("target/usl-report.json");
        assert!(unset.build_test_tools);
        assert_eq!(unset.required_tools, &[Tool::Foxhound, Tool::ProvingGround]);
        assert!(unset.env_vars.contains(&(
            "GOODFETCH_TEST_TOOLS".to_owned(),
            expected_tools.display().to_string(),
        )));
        assert!(unset.env_vars.contains(&(
            "GOODFETCH_BENCH_REPORT_PATH".to_owned(),
            expected_report.display().to_string(),
        )));

        let preset = Plan::for_command(&cmd, Some(Path::new("custom/tools.json")), &base)
            .expect("preset plan builds");
        let expected_custom = base.join("custom/tools.json");
        assert!(!preset.build_test_tools);
        assert_eq!(preset.test_tools_manifest, expected_custom);
        assert!(preset.env_vars.contains(&(
            "GOODFETCH_TEST_TOOLS".to_owned(),
            expected_custom.display().to_string(),
        )));
    }

    #[test]
    fn absolute_report_path_is_preserved_and_empty_test_tools_env_is_treated_as_unset() {
        let base = test_base();
        let abs_report = base.join("external/soak-abs.json");
        let cmd = Command::Resume1m(BenchmarkArgs {
            report: Some(abs_report.clone()),
            dry_run: true,
        });
        let env = Environment::of(&[(OsString::from("GOODFETCH_TEST_TOOLS"), OsString::new())]);
        assert!(env.test_tools.is_none());

        let plan = Plan::for_command(&cmd, env.test_tools.as_deref(), &base).expect("plan builds");
        assert!(plan.build_test_tools);
        assert!(plan.env_vars.contains(&(
            "GOODFETCH_BENCH_REPORT_PATH".to_owned(),
            abs_report.display().to_string(),
        )));
    }
}
