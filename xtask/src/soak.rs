//! Dedicated on-demand runner for multi-hour soaks and heavy endurance
//! benchmarks (Spec `#4668`, `#4677`, `#4678`, `#4679`, `#4681`, `#4682`).
//!
//! All targets dispatched here are marked `#[ignore = "on-demand soak"]` or
//! `#[ignore = "on-demand benchmark"]` so neither PR merge gates (`T1`/`T2`)
//! nor `nextest-t3` run them un-isolated, while `xtask nextest-parity` stays
//! intact.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and process bans target async crates (STYLE.md)"
)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};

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
    report_path: Option<PathBuf>,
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
        let report_path = command_report_path(command)
            .map(|report| resolve_report_path(report, base_dir))
            .transpose()?;
        let (package, test_target, test_name, required_tools, extra_env) = match command {
            Command::Collie(args) => (
                "goodfetch-collie",
                "it",
                "browser::soak::collie_browser_soak",
                &[Tool::ProvingGround][..],
                soak_env_vars(args, report_path.as_deref()),
            ),
            Command::Foxhound(args) => (
                "goodfetch-foxhound",
                "it",
                "soak::foxhound_disk_soak",
                &[Tool::ProvingGround][..],
                soak_env_vars(args, report_path.as_deref()),
            ),
            Command::Resume1m(_args) => (
                "goodfetch-foxhound",
                "it",
                "soak::resume_1m_urls_benchmark",
                &[Tool::ProvingGround][..],
                benchmark_env_vars(report_path.as_deref()),
            ),
            Command::Usl(_args) => (
                "goodfetch-partitioned-crawl",
                "usl_sweep",
                "usl_sweep_1_2_4_8_partitions_across_link_skew",
                &[Tool::Foxhound, Tool::ProvingGround][..],
                benchmark_env_vars(report_path.as_deref()),
            ),
            Command::Recipes(_args) => (
                "goodfetch-foxhound",
                "it",
                "soak::shipped_recipes_benchmark",
                &[Tool::ProvingGround][..],
                benchmark_env_vars(report_path.as_deref()),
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
            report_path,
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

fn has_trailing_separator(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    bytes
        .last()
        .is_some_and(|&byte| byte == b'/' || (cfg!(windows) && byte == b'\\'))
}

fn ends_with_dot_segment(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    bytes.ends_with(b"/.") || (cfg!(windows) && bytes.ends_with(b"\\."))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    normalized.pop();
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

fn resolve_report_path(report: &Path, base_dir: &Path) -> Result<PathBuf> {
    if report.as_os_str().is_empty()
        || has_trailing_separator(report)
        || ends_with_dot_segment(report)
        || report.file_name().is_none()
    {
        bail!(
            "--report path {} must name a file, not an empty path or directory",
            report.display()
        );
    }
    let resolved = normalize_lexical(&resolve_path(report, base_dir)?);
    if resolved.file_name().is_none() {
        bail!(
            "--report path {} must name a file, not a directory",
            resolved.display()
        );
    }
    Ok(resolved)
}

fn command_report_path(command: &Command) -> Option<&Path> {
    match command {
        Command::Collie(args) | Command::Foxhound(args) => args.report.as_deref(),
        Command::Resume1m(args) | Command::Usl(args) | Command::Recipes(args) => {
            args.report.as_deref()
        }
    }
}

fn soak_env_vars(args: &SoakArgs, report_path: Option<&Path>) -> Vec<(String, String)> {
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
    if let Some(report) = report_path {
        vars.push((
            "GOODFETCH_SOAK_REPORT_PATH".to_owned(),
            report.display().to_string(),
        ));
    }
    vars
}

fn benchmark_env_vars(report_path: Option<&Path>) -> Vec<(String, String)> {
    let mut vars = Vec::new();
    if let Some(report) = report_path {
        vars.push((
            "GOODFETCH_BENCH_REPORT_PATH".to_owned(),
            report.display().to_string(),
        ));
    }
    vars
}

fn validate_test_tools_manifest(manifest_path: &Path, required_tools: &[Tool]) -> Result<()> {
    let manifest = test_tools::ToolManifest::read(manifest_path).with_context(|| {
        format!(
            "invalid GOODFETCH_TEST_TOOLS manifest {}",
            manifest_path.display()
        )
    })?;
    for &tool in required_tools {
        let executable = manifest.path(tool).with_context(|| {
            format!(
                "GOODFETCH_TEST_TOOLS manifest {} is missing required tool",
                manifest_path.display()
            )
        })?;
        if !executable.is_absolute() {
            bail!(
                "GOODFETCH_TEST_TOOLS manifest {} entry {} must be an absolute path",
                manifest_path.display(),
                executable.display()
            );
        }
        let metadata = std::fs::metadata(executable).with_context(|| {
            format!(
                "GOODFETCH_TEST_TOOLS manifest {} points to missing executable {}",
                manifest_path.display(),
                executable.display()
            )
        })?;
        if !metadata.is_file() {
            bail!(
                "GOODFETCH_TEST_TOOLS manifest {} entry {} is not a file",
                manifest_path.display(),
                executable.display()
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if metadata.permissions().mode() & 0o111 == 0 {
                bail!(
                    "GOODFETCH_TEST_TOOLS manifest {} entry {} is not executable",
                    manifest_path.display(),
                    executable.display()
                );
            }
        }
    }
    Ok(())
}

fn ensure_report_parent_dir(report_path: &Path) -> Result<()> {
    if report_path.file_name().is_none() || report_path.is_dir() {
        bail!(
            "--report path {} must name a file, not a directory",
            report_path.display()
        );
    }
    if let Some(parent) = report_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "creating parent directory {} for report {}",
                parent.display(),
                report_path.display()
            )
        })?;
    }
    if report_path.is_dir() {
        bail!(
            "--report path {} must name a file, not a directory",
            report_path.display()
        );
    }
    Ok(())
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

    if !plan.build_test_tools {
        validate_test_tools_manifest(&plan.test_tools_manifest, plan.required_tools)?;
    }

    if let Some(report_path) = &plan.report_path {
        ensure_report_parent_dir(report_path)?;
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

    use rstest::rstest;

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
        let expected_tools = base.join("target").join("test-tools.json");
        let expected_report = base.join("target").join("soak-collie.json");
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
        let expected_tools = base.join("target").join("test-tools.json");
        let expected_report = base.join("target").join("usl-report.json");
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
        let expected_custom = base.join("custom").join("tools.json");
        assert!(!preset.build_test_tools);
        assert_eq!(preset.test_tools_manifest, expected_custom);
        assert!(preset.env_vars.contains(&(
            "GOODFETCH_TEST_TOOLS".to_owned(),
            expected_custom.display().to_string(),
        )));
    }

    #[test]
    fn absolute_report_path_is_preserved() {
        let base = test_base();
        let abs_report = base.join("external").join("soak-abs.json");
        let cmd = Command::Resume1m(BenchmarkArgs {
            report: Some(abs_report.clone()),
            dry_run: true,
        });

        let plan = Plan::for_command(&cmd, None, &base).expect("plan builds");
        assert!(plan.build_test_tools);
        assert!(plan.env_vars.contains(&(
            "GOODFETCH_BENCH_REPORT_PATH".to_owned(),
            abs_report.display().to_string(),
        )));
    }

    #[rstest]
    #[case::empty("")]
    #[case::spaces("   ")]
    #[case::tab_and_space("\t ")]
    fn blank_test_tools_env_is_treated_as_unset(#[case] blank: &str) {
        let base = test_base();
        let cmd = Command::Resume1m(BenchmarkArgs {
            report: None,
            dry_run: true,
        });
        let env = Environment::of(&[(
            OsString::from("GOODFETCH_TEST_TOOLS"),
            OsString::from(blank),
        )]);
        assert!(env.test_tools.is_none());

        let plan = Plan::for_command(&cmd, env.test_tools.as_deref(), &base).expect("plan builds");
        assert!(plan.build_test_tools);
        assert_eq!(
            plan.test_tools_manifest,
            base.join("target/test-tools.json")
        );
    }

    #[rstest]
    #[case::empty("")]
    #[case::root("/")]
    #[case::current_dir(".")]
    #[case::parent_dir("..")]
    #[case::trailing_slash("target/soak/")]
    #[case::dot_segment("target/soak/.")]
    fn plan_rejects_non_file_report_paths(#[case] raw_report: &str) {
        let base = test_base();
        let cmd = Command::Collie(SoakArgs {
            duration_secs: None,
            cycles: Some(1),
            warmup_cycles: None,
            report: Some(PathBuf::from(raw_report)),
            dry_run: false,
        });

        let err = Plan::for_command(&cmd, None, &base)
            .expect_err("non-file --report path must fail fast");
        let message = format!("{err:#}");
        assert!(
            message.contains("must name a file"),
            "expected non-file --report error for {raw_report:?}, got: {message}"
        );
    }

    fn write_stub_file(path: &Path, content: &str, executable: bool) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("creates stub parent dir");
        }
        std::fs::write(path, content).expect("writes stub file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = if executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                .expect("sets stub permissions");
        }
        #[cfg(not(unix))]
        let _ = executable;
    }

    fn write_manifest(path: &Path, entries: &[(&str, &Path)]) {
        let mut map = serde_json::Map::new();
        for (name, tool_path) in entries {
            map.insert(
                (*name).to_owned(),
                serde_json::Value::String(tool_path.display().to_string()),
            );
        }
        let body = serde_json::to_string(&map).expect("serializes manifest");
        std::fs::write(path, body).expect("writes manifest");
    }

    fn env_in(root: &Path, cargo: &Path, test_tools: Option<&Path>) -> Environment {
        let mut env = Environment::of(&[]);
        env.root = root.to_path_buf();
        env.cargo = cargo.as_os_str().to_owned();
        env.test_tools = test_tools.map(Path::to_path_buf);
        env
    }

    #[test]
    fn dry_run_does_not_create_report_parent_dir_or_require_existing_manifest() {
        let dir = tempfile::tempdir().expect("creates tempdir");
        let missing_manifest = dir.path().join("does-not-exist/tools.json");
        let missing_cargo = dir.path().join("no-such-cargo");
        let env = env_in(dir.path(), &missing_cargo, Some(&missing_manifest));
        let cmd = Command::Collie(SoakArgs {
            duration_secs: None,
            cycles: Some(1),
            warmup_cycles: None,
            report: Some(PathBuf::from("target/soak/nested/collie.json")),
            dry_run: true,
        });

        let code = run(&cmd, &env).expect("dry-run succeeds");
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(
            !dir.path().join("target").exists(),
            "dry-run must not create report parent directories"
        );
    }

    #[cfg(unix)]
    #[rstest]
    #[case::soak(
        Command::Collie(SoakArgs {
            duration_secs: None,
            cycles: Some(1),
            warmup_cycles: None,
            report: Some(PathBuf::from("target/soak/nested/collie.json")),
            dry_run: false,
        }),
        "target/soak/nested"
    )]
    #[case::benchmark(
        Command::Resume1m(BenchmarkArgs {
            report: Some(PathBuf::from("target/bench/deep/resume.json")),
            dry_run: false,
        }),
        "target/bench/deep"
    )]
    fn run_creates_nested_report_parent_dir_before_launching_cargo(
        #[case] cmd: Command,
        #[case] expected_parent: &str,
    ) {
        let dir = tempfile::tempdir().expect("creates tempdir");
        let pg_bin = dir.path().join("bin/goodfetch-proving-ground");
        write_stub_file(&pg_bin, "#!/bin/sh\nexit 0\n", true);
        let manifest = dir.path().join("tools.json");
        write_manifest(&manifest, &[("proving_ground", &pg_bin)]);

        let stub_cargo = dir.path().join("bin/fake-cargo");
        write_stub_file(
            &stub_cargo,
            "#!/bin/sh\nset -e\nreport=\"${GOODFETCH_SOAK_REPORT_PATH:-$GOODFETCH_BENCH_REPORT_PATH}\"\ntest -n \"$report\"\ntest -d \"$(dirname \"$report\")\"\n",
            true,
        );
        let env = env_in(dir.path(), &stub_cargo, Some(&manifest));

        assert_eq!(run(&cmd, &env).expect("run succeeds"), ExitCode::SUCCESS);
        assert!(dir.path().join(expected_parent).is_dir());
    }

    #[test]
    fn run_returns_error_when_report_parent_dir_cannot_be_created() {
        let dir = tempfile::tempdir().expect("creates tempdir");
        let pg_bin = dir.path().join("bin/goodfetch-proving-ground");
        write_stub_file(&pg_bin, "#!/bin/sh\nexit 0\n", true);
        let manifest = dir.path().join("tools.json");
        write_manifest(&manifest, &[("proving_ground", &pg_bin)]);

        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, "file").expect("writes blocker file");

        let (cargo, marker) = sentinel_cargo_stub(dir.path());
        let env = env_in(dir.path(), &cargo, Some(&manifest));
        let cmd = Command::Collie(SoakArgs {
            duration_secs: None,
            cycles: Some(1),
            warmup_cycles: None,
            report: Some(PathBuf::from("not-a-dir/collie.json")),
            dry_run: false,
        });

        let err = run(&cmd, &env).expect_err("uncreatable report parent must fail");
        let message = format!("{err:#}");
        assert!(
            message.contains("parent directory"),
            "expected parent-directory creation error, got: {message}"
        );
        assert!(
            !marker.exists(),
            "cargo must not run when parent creation fails"
        );
    }

    #[rstest]
    #[case::direct("existing-report-dir", None)]
    #[case::parent_traversal("missing/../existing-report-dir", Some("missing"))]
    fn run_rejects_existing_directory_report_path(
        #[case] report: &str,
        #[case] phantom_dir: Option<&str>,
    ) {
        let dir = tempfile::tempdir().expect("creates tempdir");
        let pg_bin = dir.path().join("bin/goodfetch-proving-ground");
        write_stub_file(&pg_bin, "#!/bin/sh\nexit 0\n", true);
        let manifest = dir.path().join("tools.json");
        write_manifest(&manifest, &[("proving_ground", &pg_bin)]);

        let existing_dir = dir.path().join("existing-report-dir");
        std::fs::create_dir_all(&existing_dir).expect("creates existing report dir");

        let (cargo, marker) = sentinel_cargo_stub(dir.path());
        let env = env_in(dir.path(), &cargo, Some(&manifest));
        let cmd = Command::Collie(SoakArgs {
            duration_secs: None,
            cycles: Some(1),
            warmup_cycles: None,
            report: Some(PathBuf::from(report)),
            dry_run: false,
        });

        let err = run(&cmd, &env).expect_err("existing directory --report must fail fast");
        let message = format!("{err:#}");
        assert!(
            message.contains("must name a file"),
            "expected non-file --report error, got: {message}"
        );
        assert!(
            !marker.exists(),
            "cargo must not run when --report points to a directory"
        );
        if let Some(phantom) = phantom_dir {
            assert!(
                !dir.path().join(phantom).exists(),
                "phantom directory {phantom} must not be created"
            );
        }
    }

    fn sentinel_cargo_stub(dir: &Path) -> (PathBuf, PathBuf) {
        let marker = dir.join("cargo-invoked");
        let stub = dir.join("bin/sentinel-cargo");
        #[cfg(unix)]
        write_stub_file(
            &stub,
            &format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
            true,
        );
        (stub, marker)
    }

    #[test]
    fn run_fails_fast_when_configured_test_tools_manifest_is_missing() {
        let dir = tempfile::tempdir().expect("creates tempdir");
        let (cargo, marker) = sentinel_cargo_stub(dir.path());
        let cmd = Command::Collie(SoakArgs {
            duration_secs: None,
            cycles: Some(1),
            warmup_cycles: None,
            report: Some(PathBuf::from("target/soak/should-not-exist/collie.json")),
            dry_run: false,
        });

        let missing = dir.path().join("missing-tools.json");
        let env = env_in(dir.path(), &cargo, Some(&missing));
        let err = run(&cmd, &env).expect_err("missing GOODFETCH_TEST_TOOLS must fail fast");
        let message = format!("{err:#}");
        assert!(
            message.contains("GOODFETCH_TEST_TOOLS"),
            "expected GOODFETCH_TEST_TOOLS error, got: {message}"
        );
        assert!(
            !marker.exists(),
            "cargo must not run when manifest is missing"
        );
        assert!(
            !dir.path().join("target").exists(),
            "report parent dir must not be created when manifest validation fails"
        );
    }

    #[test]
    fn run_fails_fast_when_configured_test_tools_manifest_is_unparsable() {
        let dir = tempfile::tempdir().expect("creates tempdir");
        let (cargo, marker) = sentinel_cargo_stub(dir.path());
        let cmd = Command::Collie(SoakArgs {
            duration_secs: None,
            cycles: Some(1),
            warmup_cycles: None,
            report: None,
            dry_run: false,
        });

        let invalid = dir.path().join("bad-tools.json");
        std::fs::write(&invalid, "{ not valid json").expect("writes invalid manifest");
        let env = env_in(dir.path(), &cargo, Some(&invalid));
        let err = run(&cmd, &env).expect_err("unparsable GOODFETCH_TEST_TOOLS must fail fast");
        let message = format!("{err:#}");
        assert!(
            message.contains("GOODFETCH_TEST_TOOLS"),
            "expected GOODFETCH_TEST_TOOLS error, got: {message}"
        );
        assert!(
            !marker.exists(),
            "cargo must not run when manifest is invalid"
        );
    }

    #[test]
    fn run_fails_fast_when_configured_test_tools_manifest_misses_required_tool() {
        let dir = tempfile::tempdir().expect("creates tempdir");
        let (cargo, marker) = sentinel_cargo_stub(dir.path());
        let pg_bin = dir.path().join("bin/goodfetch-proving-ground");
        write_stub_file(&pg_bin, "#!/bin/sh\nexit 0\n", true);
        let partial_manifest = dir.path().join("partial-tools.json");
        write_manifest(&partial_manifest, &[("proving_ground", &pg_bin)]);

        let env = env_in(dir.path(), &cargo, Some(&partial_manifest));
        let cmd = Command::Usl(BenchmarkArgs {
            report: None,
            dry_run: false,
        });

        let err = run(&cmd, &env).expect_err("partial manifest missing foxhound must fail fast");
        let message = format!("{err:#}");
        assert!(
            message.contains("foxhound"),
            "expected error naming missing foxhound tool, got: {message}"
        );
        assert!(
            !marker.exists(),
            "cargo must not run when required tool is missing"
        );
    }

    #[test]
    fn run_fails_fast_when_configured_test_tools_executable_is_relative() {
        let dir = tempfile::tempdir().expect("creates tempdir");
        let (cargo, marker) = sentinel_cargo_stub(dir.path());
        let manifest = dir.path().join("relative-bin.json");
        write_manifest(
            &manifest,
            &[(
                "proving_ground",
                Path::new("target/debug/goodfetch-proving-ground"),
            )],
        );

        let env = env_in(dir.path(), &cargo, Some(&manifest));
        let cmd = Command::Collie(SoakArgs {
            duration_secs: None,
            cycles: Some(1),
            warmup_cycles: None,
            report: None,
            dry_run: false,
        });

        let err = run(&cmd, &env).expect_err("relative tool executable path must fail fast");
        let message = format!("{err:#}");
        assert!(
            message.contains("absolute path"),
            "expected absolute-path error, got: {message}"
        );
        assert!(
            !marker.exists(),
            "cargo must not run for relative tool executable"
        );
    }

    #[test]
    fn run_fails_fast_when_configured_test_tools_executable_is_missing() {
        let dir = tempfile::tempdir().expect("creates tempdir");
        let (cargo, marker) = sentinel_cargo_stub(dir.path());
        let missing_bin = dir.path().join("bin/nonexistent-proving-ground");
        let manifest = dir.path().join("missing-bin.json");
        write_manifest(&manifest, &[("proving_ground", &missing_bin)]);

        let env = env_in(dir.path(), &cargo, Some(&manifest));
        let cmd = Command::Collie(SoakArgs {
            duration_secs: None,
            cycles: Some(1),
            warmup_cycles: None,
            report: None,
            dry_run: false,
        });

        let err = run(&cmd, &env).expect_err("manifest pointing to missing binary must fail fast");
        let message = format!("{err:#}");
        assert!(
            message.contains("GOODFETCH_TEST_TOOLS") && message.contains("missing executable"),
            "expected missing executable error, got: {message}"
        );
        assert!(
            !marker.exists(),
            "cargo must not run for missing executable"
        );
    }

    #[test]
    fn run_fails_fast_when_configured_test_tools_executable_is_directory() {
        let dir = tempfile::tempdir().expect("creates tempdir");
        let (cargo, marker) = sentinel_cargo_stub(dir.path());
        let dir_as_bin = dir.path().join("bin/dir-entry");
        std::fs::create_dir_all(&dir_as_bin).expect("creates dir entry");
        let manifest = dir.path().join("dir-bin.json");
        write_manifest(&manifest, &[("proving_ground", &dir_as_bin)]);

        let env = env_in(dir.path(), &cargo, Some(&manifest));
        let cmd = Command::Collie(SoakArgs {
            duration_secs: None,
            cycles: Some(1),
            warmup_cycles: None,
            report: None,
            dry_run: false,
        });

        let err = run(&cmd, &env).expect_err("manifest pointing to directory must fail fast");
        let message = format!("{err:#}");
        assert!(
            message.contains("not a file"),
            "expected not-a-file error, got: {message}"
        );
        assert!(
            !marker.exists(),
            "cargo must not run for directory tool entry"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_fails_fast_when_configured_test_tools_executable_is_not_executable() {
        let dir = tempfile::tempdir().expect("creates tempdir");
        let (cargo, marker) = sentinel_cargo_stub(dir.path());
        let non_exec_bin = dir.path().join("bin/non-exec-proving-ground");
        write_stub_file(&non_exec_bin, "#!/bin/sh\nexit 0\n", false);
        let manifest = dir.path().join("non-exec.json");
        write_manifest(&manifest, &[("proving_ground", &non_exec_bin)]);

        let env = env_in(dir.path(), &cargo, Some(&manifest));
        let cmd = Command::Collie(SoakArgs {
            duration_secs: None,
            cycles: Some(1),
            warmup_cycles: None,
            report: None,
            dry_run: false,
        });

        let err =
            run(&cmd, &env).expect_err("manifest pointing to non-executable file must fail fast");
        let message = format!("{err:#}");
        assert!(
            message.contains("not executable"),
            "expected not-executable error, got: {message}"
        );
        assert!(
            !marker.exists(),
            "cargo must not run for non-executable file"
        );
    }
}
