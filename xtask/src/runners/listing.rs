//! Each runner's own listing of the workspace's tests, as test IDs with
//! where each test is defined. The JavaScript and Python runners run from the
//! workspace's installed packages (`pnpm install`, `uv sync`), as the suite
//! commands run them. A listing is read from the runner's own output, so a
//! saved output reads as a fresh one (`xtask stress`).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use super::{Runner, TestId};

/// Every test `runner` lists in the workspace at `root`.
pub(crate) fn tests(
    runner: Runner,
    root: &Path,
    cargo: &OsStr,
    cargo_profile: Option<&str>,
) -> Result<BTreeSet<TestId>> {
    let output = output(runner, root, cargo, cargo_profile, None, None)?;
    Ok(parse(runner, root, &output)?
        .into_iter()
        .map(|listed| listed.test)
        .collect())
}

/// Shared Node script that lists Vitest tests with project and tag metadata
/// via Vitest's programmatic `collect()` API (ADR 0063; spec `#4339` / N6).
pub(crate) const VITEST_LISTING_SCRIPT: &str = include_str!("../journeys/vitest-listing.mjs");

/// One listed test and where it is defined.
pub(crate) struct Listed {
    pub(crate) test: TestId,
    pub(crate) location: Location,
    /// Declarative tags carried by the test (populated for Vitest; empty for
    /// runners whose listings carry no tag list).
    pub(crate) tags: Vec<String>,
}

/// Where a listed test is defined.
pub(crate) enum Location {
    /// A Rust test binary, which names no file: its package, its target's
    /// kind (`lib`, `test`, `bin`…) and its target's name.
    Target {
        package: String,
        kind: String,
        name: String,
    },
    /// A file, as a `/`-separated path from the workspace's folder; `None`
    /// when it lies outside it.
    File(Option<String>),
}

/// What `runner` prints when it lists the workspace's tests. With
/// `changed_since`, Vitest lists only the tests `--changed` reaches and
/// Playwright those `--only-changed` reaches: the tests of the files changed
/// since that commit and of the files that import them. nextest builds into
/// `target_directory` when given, else where Cargo resolves.
pub(crate) fn output(
    runner: Runner,
    root: &Path,
    cargo: &OsStr,
    cargo_profile: Option<&str>,
    target_directory: Option<&Path>,
    changed_since: Option<&str>,
) -> Result<Vec<u8>> {
    output_with_nextest_profile(
        runner,
        root,
        cargo,
        cargo_profile,
        None,
        target_directory,
        changed_since,
    )
}

/// Options controlling how a runner lists workspace tests.
#[derive(Default)]
pub(crate) struct ListingOptions<'a> {
    pub(crate) cargo_profile: Option<&'a str>,
    pub(crate) nextest_profile: Option<&'a str>,
    pub(crate) target_directory: Option<&'a Path>,
    pub(crate) changed_since: Option<&'a str>,
    pub(crate) test_suite: Option<&'a str>,
    pub(crate) quick: bool,
    pub(crate) extra_args: &'a [String],
    pub(crate) extra_env: &'a [(&'a str, &'a str)],
}

/// Like [`output`], additionally passing `--profile <nextest_profile>` to
/// `cargo nextest list` so `.config/nextest.toml` suite filters apply.
pub(crate) fn output_with_nextest_profile(
    runner: Runner,
    root: &Path,
    cargo: &OsStr,
    cargo_profile: Option<&str>,
    nextest_profile: Option<&str>,
    target_directory: Option<&Path>,
    changed_since: Option<&str>,
) -> Result<Vec<u8>> {
    output_with_options(
        runner,
        root,
        cargo,
        &ListingOptions {
            cargo_profile,
            nextest_profile,
            target_directory,
            changed_since,
            ..ListingOptions::default()
        },
    )
}

/// Lists the workspace's tests for `runner` using [`ListingOptions`].
pub(crate) fn output_with_options(
    runner: Runner,
    root: &Path,
    cargo: &OsStr,
    options: &ListingOptions<'_>,
) -> Result<Vec<u8>> {
    let (mut command, description, allowed) = build_command(runner, root, cargo, options)?;
    Ok(run(&mut command, description, allowed)?.stdout)
}

/// Builds the listing [`Command`] for `runner` along with its human label and
/// accepted exit codes.
pub(crate) fn build_command(
    runner: Runner,
    root: &Path,
    cargo: &OsStr,
    options: &ListingOptions<'_>,
) -> Result<(Command, &'static str, &'static [i32])> {
    match runner {
        Runner::Nextest => {
            let mut command = crate::child_cargo::command(cargo);
            command.args(["nextest", "list", "--workspace", "--message-format", "json"]);
            if let Some(profile) = options.nextest_profile {
                command.args(["--profile", profile]);
            }
            if let Some(profile) = options.cargo_profile {
                command.args(["--cargo-profile", profile]);
            }
            if let Some(folder) = options.target_directory {
                command.env("CARGO_TARGET_DIR", folder);
            }
            command.args(options.extra_args);
            command.current_dir(root);
            Ok((command, "cargo nextest list", &[0]))
        }
        Runner::Vitest => {
            let _installed = installed(root, "node_modules/.bin/vitest", "pnpm install")?;
            let mut command = Command::new("node");
            // Collected programmatically via Vitest's `collect()` API so both
            // `test.for`/`test.each` expansions and declarative tags/projects
            // are preserved (ADR 0063; spec #4339 / N6).
            command.args(["--input-type=module", "--eval", VITEST_LISTING_SCRIPT, "-"]);
            if options.quick {
                command.args(["--project", "unit"]);
            }
            if let Some(commit) = options.changed_since {
                command.arg(format!("--changed={commit}"));
            }
            if let Some(suite) = options.test_suite {
                command.env("GOODFETCH_TEST_SUITE", suite);
            }
            command.args(options.extra_args);
            command.current_dir(root);
            Ok((command, "vitest list", &[0]))
        }
        Runner::Playwright => {
            let program = installed(root, "node_modules/.bin/playwright", "pnpm install")?;
            let mut command = Command::new(program);
            // No test is no failure: a workspace may hold none yet.
            command.args(["test", "--list", "--reporter=json", "--pass-with-no-tests"]);
            if let Some(commit) = options.changed_since {
                command.arg(format!("--only-changed={commit}"));
            }
            if let Some(suite) = options.test_suite {
                command.env("GOODFETCH_TEST_SUITE", suite);
            }
            command.args(options.extra_args);
            command.envs(options.extra_env.iter().copied());
            command.current_dir(root);
            Ok((command, "playwright test --list", &[0]))
        }
        Runner::Pytest => {
            let mut command = pytest_collection(root)?;
            if options.quick {
                command.args([
                    "--ignore-glob=*/tests/integration/*",
                    "--ignore-glob=*/tests/journeys/*",
                ]);
            }
            if let Some(suite) = options.test_suite {
                command.env("GOODFETCH_TEST_SUITE", suite);
            }
            command.args(options.extra_args);
            Ok((command, PYTEST_COLLECTION, &[0, 5]))
        }
    }
}

/// What [`pytest_collection`] runs, as an error names it. It exits with 5
/// when it collects no test.
pub(crate) const PYTEST_COLLECTION: &str = "pytest --collect-only";

/// pytest collecting the workspace's tests at `root` without running them,
/// in their file order and with no cache written; its listing goes to its
/// standard output, unless a further argument sends it elsewhere.
pub(crate) fn pytest_collection(root: &Path) -> Result<Command> {
    let program = installed(root, ".venv/bin/pytest", "uv sync")?;
    let mut command = Command::new(program);
    command
        .args([
            "--collect-only",
            "-q",
            "-p",
            "no:randomly",
            "-p",
            "no:cacheprovider",
        ])
        .current_dir(root);
    Ok(command)
}

/// The tests in `output`, what `runner` printed listing the workspace at `root`.
pub(crate) fn parse(runner: Runner, root: &Path, output: &[u8]) -> Result<Vec<Listed>> {
    match runner {
        Runner::Nextest => nextest(output, false),
        Runner::Vitest => vitest(root, output, false),
        Runner::Playwright => playwright(root, output),
        Runner::Pytest => pytest(output),
    }
}

/// Like [`parse`], but keeps only executable test cases: for nextest, tests
/// that are not ignored and whose `filter-match.status` (when present) is
/// `"matches"`; for Vitest, tests whose `mode` is not `"skip"` or `"todo"`
/// (such as cases excluded by `--tags-filter`).
pub(crate) fn parse_executable(runner: Runner, root: &Path, output: &[u8]) -> Result<Vec<Listed>> {
    match runner {
        Runner::Nextest => nextest(output, true),
        Runner::Vitest => vitest(root, output, true),
        Runner::Playwright => playwright(root, output),
        Runner::Pytest => pytest(output),
    }
}

/// `cargo nextest list --message-format json`'s output.
#[derive(Deserialize)]
struct NextestListing {
    #[serde(rename = "rust-suites")]
    suites: BTreeMap<String, NextestSuite>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct NextestSuite {
    package_name: String,
    kind: String,
    binary_name: String,
    testcases: BTreeMap<String, NextestCase>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
struct NextestCase {
    #[serde(default)]
    ignored: bool,
    #[serde(default)]
    filter_match: Option<NextestFilterMatch>,
}

#[derive(Deserialize)]
struct NextestFilterMatch {
    status: String,
}

fn nextest(output: &[u8], executable_only: bool) -> Result<Vec<Listed>> {
    let listing: NextestListing =
        serde_json::from_slice(output).context("reading cargo nextest list's output")?;
    Ok(listing
        .suites
        .into_iter()
        .flat_map(|(binary, suite)| {
            let NextestSuite {
                package_name,
                kind,
                binary_name,
                testcases,
            } = suite;
            testcases
                .into_iter()
                .filter(move |(_, case)| {
                    !executable_only
                        || (!case.ignored
                            && case
                                .filter_match
                                .as_ref()
                                .is_none_or(|m| m.status == "matches"))
                })
                .map(move |(name, _)| Listed {
                    test: TestId(format!("{binary} {name}")),
                    location: Location::Target {
                        package: package_name.clone(),
                        kind: kind.clone(),
                        name: binary_name.clone(),
                    },
                    tags: Vec::new(),
                })
        })
        .collect())
}

#[derive(Deserialize)]
struct VitestTest {
    name: String,
    file: PathBuf,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    mode: Option<String>,
}

fn vitest(root: &Path, output: &[u8], executable_only: bool) -> Result<Vec<Listed>> {
    let tests: Vec<VitestTest> =
        serde_json::from_slice(output).context("reading vitest list's output")?;
    let root = canonical(root)?;
    Ok(tests
        .into_iter()
        .filter(|test| {
            !executable_only
                || test
                    .mode
                    .as_deref()
                    .is_none_or(|m| !matches!(m, "skip" | "todo"))
        })
        .map(|test| Listed {
            test: TestId(test.name),
            location: Location::File(relative(&root, &test.file)),
            tags: test.tags,
        })
        .collect())
}

#[derive(Deserialize)]
struct PlaywrightReport {
    config: PlaywrightConfig,
    #[serde(default)]
    suites: Vec<PlaywrightSuite>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaywrightConfig {
    /// The folder the suites' files are relative to.
    root_dir: PathBuf,
}

#[derive(Deserialize)]
struct PlaywrightSuite {
    title: String,
    file: PathBuf,
    #[serde(default)]
    specs: Vec<PlaywrightSpec>,
    #[serde(default)]
    suites: Vec<PlaywrightSuite>,
}

#[derive(Deserialize)]
struct PlaywrightSpec {
    title: String,
}

fn playwright(root: &Path, output: &[u8]) -> Result<Vec<Listed>> {
    let report: PlaywrightReport =
        serde_json::from_slice(output).context("reading Playwright's listing")?;
    let root = canonical(root)?;
    let mut tests = Vec::new();
    // Each top-level suite is a file, titled with its path.
    for file in &report.suites {
        let path = relative(&root, &report.config.root_dir.join(&file.file));
        collect_playwright(file, &file.title, path.as_ref(), &mut tests);
    }
    Ok(tests)
}

fn collect_playwright(
    suite: &PlaywrightSuite,
    title: &str,
    file: Option<&String>,
    tests: &mut Vec<Listed>,
) {
    for spec in &suite.specs {
        tests.push(Listed {
            test: TestId(format!("{title} › {}", spec.title)),
            location: Location::File(file.cloned()),
            tags: Vec::new(),
        });
    }
    for child in &suite.suites {
        collect_playwright(child, &format!("{title} › {}", child.title), file, tests);
    }
}

fn pytest(output: &[u8]) -> Result<Vec<Listed>> {
    let listing = std::str::from_utf8(output).context("reading pytest's listing")?;
    Ok(listing
        .lines()
        .filter(|line| line.contains("::"))
        .map(|line| {
            let id = line.trim();
            Listed {
                test: TestId(id.to_owned()),
                location: Location::File(id.split_once("::").map(|(file, _)| file.to_owned())),
                tags: Vec::new(),
            }
        })
        .collect())
}

fn canonical(path: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(path).with_context(|| format!("resolving {}", path.display()))
}

/// `path` from `root` (canonical), `/`-separated; `None` outside it.
pub(crate) fn relative(root: &Path, path: &Path) -> Option<String> {
    let path = std::fs::canonicalize(path).ok()?;
    let relative = path.strip_prefix(root).ok()?;
    Some(
        relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

fn installed(root: &Path, relative: &str, install: &str) -> Result<PathBuf> {
    let program = root.join(relative);
    if !program.is_file() {
        bail!(
            "{} is missing; run `{install}` to list the workspace's tests",
            program.display()
        );
    }
    Ok(program)
}

/// Runs `command`, which `name` names in an error, and fails unless it
/// exits with one of the `success` codes. The error holds the command's
/// stderr, or its stdout when stderr is empty: pytest prints a collection
/// error on stdout.
pub(crate) fn run(command: &mut Command, name: &str, success: &[i32]) -> Result<Output> {
    let output = command
        .output()
        .with_context(|| format!("running {name}"))?;
    if !output
        .status
        .code()
        .is_some_and(|code| success.contains(&code))
    {
        let cause = if output.stderr.trim_ascii().is_empty() {
            &output.stdout
        } else {
            &output.stderr
        };
        bail!("{name} failed: {}", String::from_utf8_lossy(cause));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A shell running the `unix` script, or on Windows, which has no
    /// `sh`, `cmd` running the `windows` one as its command line reads.
    fn shell(
        #[cfg_attr(
            windows,
            expect(unused_variables, reason = "`cmd` runs the Windows script")
        )]
        unix: &str,
        #[cfg_attr(
            not(windows),
            expect(unused_variables, reason = "`sh` runs the Unix script")
        )]
        windows: &str,
    ) -> Command {
        #[cfg(windows)]
        let command = {
            use std::os::windows::process::CommandExt as _;
            let mut command = Command::new("cmd");
            command.arg("/C").raw_arg(windows);
            command
        };
        #[cfg(not(windows))]
        let command = {
            let mut command = Command::new("sh");
            command.args(["-c", unix]);
            command
        };
        command
    }

    /// pytest prints a collection error on stdout and nothing on stderr, so
    /// a failure names whichever stream holds its cause; `cmd` ends a line
    /// with CR LF.
    #[rstest::rstest]
    #[case::on_stderr(
        "echo listed; echo 'unknown tag' >&2; exit 1",
        "echo listed& echo unknown tag>&2& exit 1"
    )]
    #[case::on_stdout_alone("echo 'unknown tag'; exit 1", "echo unknown tag& exit 1")]
    fn a_failed_listing_names_its_cause(#[case] unix: &str, #[case] windows: &str) {
        let error =
            run(&mut shell(unix, windows), "the listing", &[0]).expect_err("the listing exits 1");

        assert_eq!(
            error.to_string().replace("\r\n", "\n"),
            "the listing failed: unknown tag\n"
        );
    }

    #[test]
    fn build_command_sets_test_suite_env_and_quick_filters() {
        let root = tempfile::tempdir().unwrap();
        for rel in [
            "node_modules/.bin/vitest",
            "node_modules/.bin/playwright",
            ".venv/bin/pytest",
        ] {
            let path = root.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
        }
        let extra = vec!["--extra-arg".to_owned()];
        let opts = ListingOptions {
            test_suite: Some("quick"),
            quick: true,
            extra_args: &extra,
            ..ListingOptions::default()
        };

        for runner in [Runner::Vitest, Runner::Playwright, Runner::Pytest] {
            let (cmd, _, _) =
                build_command(runner, root.path(), OsStr::new("cargo"), &opts).unwrap();
            let env_suite = cmd
                .get_envs()
                .find(|(k, _)| *k == OsStr::new("GOODFETCH_TEST_SUITE"))
                .and_then(|(_, v)| v)
                .and_then(OsStr::to_str);
            assert_eq!(
                env_suite,
                Some("quick"),
                "GOODFETCH_TEST_SUITE must be set for {runner:?}"
            );
            let args: Vec<&str> = cmd.get_args().filter_map(OsStr::to_str).collect();
            assert!(
                args.contains(&"--extra-arg"),
                "extra_args must be forwarded for {runner:?}: {args:?}"
            );
            match runner {
                Runner::Vitest => {
                    assert!(
                        args.windows(2).any(|w| w == ["--project", "unit"]),
                        "{args:?}"
                    );
                }
                Runner::Pytest => {
                    assert!(
                        args.contains(&"--ignore-glob=*/tests/integration/*"),
                        "{args:?}"
                    );
                    assert!(
                        args.contains(&"--ignore-glob=*/tests/journeys/*"),
                        "{args:?}"
                    );
                }
                Runner::Playwright => {}
                Runner::Nextest => unreachable!(),
            }
        }
    }
}
