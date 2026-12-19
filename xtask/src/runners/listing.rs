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

use super::cache::{self, CleanHeadCache};
use super::{Runner, TestId};

pub(crate) use super::ListingOptions;
pub(crate) use super::cache::CleanHeadCache as ListingCache;

/// Probes `root` once for an immutable clean-`HEAD` listing cache so parallel
/// runner batches avoid repeating `git status` per runner.
pub(crate) fn probe_cache(root: &Path) -> Option<ListingCache> {
    CleanHeadCache::probe(root)
}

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
    /// A file, as a `/`-separated path from the workspace's folder (`None`
    /// when it lies outside it), plus an optional 1-based source line number
    /// when the runner's listing reports task locations (Vitest).
    File {
        path: Option<String>,
        line: Option<u32>,
    },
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

/// Lists the workspace's tests for `runner` using [`ListingOptions`], reusing
/// the immutable per-`HEAD` cache when `root` is a clean git worktree.
pub(crate) fn output_with_options(
    runner: Runner,
    root: &Path,
    cargo: &OsStr,
    options: &ListingOptions<'_>,
) -> Result<Vec<u8>> {
    let cache = options
        .target_directory
        .is_none()
        .then(|| CleanHeadCache::probe(root))
        .flatten();
    output_with_cache(cache.as_ref(), runner, root, cargo, options)
}

/// Like [`output_with_options`], reusing a pre-probed [`ListingCache`].
pub(crate) fn output_with_cache(
    cache: Option<&ListingCache>,
    runner: Runner,
    root: &Path,
    cargo: &OsStr,
    options: &ListingOptions<'_>,
) -> Result<Vec<u8>> {
    let active_cache = cache.filter(|_| options.target_directory.is_none());
    let key = active_cache.map(|c| c.key(runner, options));
    if let (Some(c), Some(k)) = (active_cache, key.as_deref())
        && let Some(cached) = c.read_output(k)
    {
        return Ok(cached);
    }

    let (mut command, description, allowed) = build_command(runner, root, cargo, options)?;
    let capture_pytest_markers = runner == Runner::Pytest
        && active_cache.is_some()
        && has_goodfetch_pytest_plugin(root)
        && !options
            .extra_args
            .iter()
            .any(|arg| arg.starts_with("--marker-listing"));
    let marker_file = if capture_pytest_markers {
        let tmp = tempfile::NamedTempFile::new()
            .context("creating temporary file for pytest marker listing")?;
        command.arg(format!("--marker-listing={}", tmp.path().display()));
        Some(tmp)
    } else {
        None
    };

    let stdout = run(&mut command, description, allowed)?.stdout;
    if let (Some(c), Some(k)) = (active_cache, key.as_deref()) {
        c.write_output(k, &stdout);
        if let Some(tmp) = marker_file
            && let Ok(markers) = std::fs::read(tmp.path())
            && !markers.is_empty()
        {
            c.write_markers(k, &markers);
        }
    }
    Ok(stdout)
}

/// Returns pytest's `--marker-listing` JSON for `root`, sharing the exact
/// per-`HEAD` cache entry (both stdout and marker JSON) with
/// [`output_with_cache`] for [`Runner::Pytest`].
pub(crate) fn pytest_marker_listing_with_cache(
    cache: Option<&ListingCache>,
    root: &Path,
    options: &ListingOptions<'_>,
) -> Result<Vec<u8>> {
    let active_cache = cache.filter(|_| options.target_directory.is_none());
    let key = active_cache.map(|c| c.key(Runner::Pytest, options));
    if let (Some(c), Some(k)) = (active_cache, key.as_deref())
        && let Some(cached) = c.read_markers(k)
    {
        return Ok(cached);
    }
    let tmp = tempfile::NamedTempFile::new()
        .context("creating temporary file for pytest marker listing")?;
    let (mut command, description, allowed) =
        build_command(Runner::Pytest, root, OsStr::new("cargo"), options)?;
    command.arg(format!("--marker-listing={}", tmp.path().display()));
    let stdout = run(&mut command, description, allowed)?.stdout;
    let markers = std::fs::read(tmp.path())
        .with_context(|| format!("reading pytest marker listing {}", tmp.path().display()))?;
    if let (Some(c), Some(k)) = (active_cache, key.as_deref()) {
        c.write_output(k, &stdout);
        c.write_markers(k, &markers);
    }
    Ok(markers)
}

fn has_goodfetch_pytest_plugin(root: &Path) -> bool {
    root.join("test-support/python/src/goodfetch_test_support/plugin.py")
        .is_file()
}

fn prebuilt_nextest_metadata(options: &ListingOptions<'_>) -> Option<(PathBuf, PathBuf)> {
    if options.target_directory.is_some() {
        return None;
    }
    let bin = PathBuf::from(cache::resolve_env(
        options,
        "GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA",
    )?);
    let cargo_meta = PathBuf::from(cache::resolve_env(
        options,
        "GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA",
    )?);
    let built_profile =
        cache::resolve_env(options, "GOODFETCH_GATE_RUNTIME_NEXTEST_LISTING_PROFILE")?;
    if !bin.is_file() || !cargo_meta.is_file() {
        return None;
    }
    if let Some(requested_cargo_profile) = options.cargo_profile {
        let built_cargo_profile =
            cache::resolve_env(options, "GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE")?;
        if built_cargo_profile.is_empty() || built_cargo_profile != requested_cargo_profile {
            return None;
        }
    }
    let compatible = matches!(built_profile.as_str(), "ci" | "default" | "t3")
        || options.nextest_profile == Some(built_profile.as_str());
    compatible.then_some((bin, cargo_meta))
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
            if let Some((bin_meta, cargo_meta)) = prebuilt_nextest_metadata(options) {
                command.args([
                    OsStr::new("nextest"),
                    OsStr::new("list"),
                    OsStr::new("--binaries-metadata"),
                    bin_meta.as_os_str(),
                    OsStr::new("--cargo-metadata"),
                    cargo_meta.as_os_str(),
                    OsStr::new("--message-format"),
                    OsStr::new("json"),
                ]);
                if let Some(profile) = options.nextest_profile {
                    command.args(["--profile", profile]);
                }
            } else {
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
            }
            command.args(options.extra_args);
            command.envs(options.extra_env.iter().copied());
            command.current_dir(root);
            Ok((command, "cargo nextest list", &[0]))
        }
        Runner::Vitest => {
            let _installed = installed(root, &node_bin("vitest"), "pnpm install")?;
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
            command.envs(options.extra_env.iter().copied());
            command.current_dir(root);
            Ok((command, "the Vitest listing", &[0]))
        }
        Runner::Playwright => {
            let program = installed(root, &node_bin("playwright"), "pnpm install")?;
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
            command.envs(options.extra_env.iter().copied());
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
    let program = installed(root, &venv_bin("pytest"), "uv sync")?;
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
    #[serde(default)]
    line: Option<u32>,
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
            location: Location::File {
                path: relative(&root, &test.file),
                line: test.line,
            },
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
        let file_title = file.title.replace('\\', "/");
        collect_playwright(file, &file_title, path.as_ref(), &mut tests);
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
            location: Location::File {
                path: file.cloned(),
                line: None,
            },
            tags: Vec::new(),
        });
    }
    for child in &suite.suites {
        collect_playwright(child, &format!("{title} › {}", child.title), file, tests);
    }
}

/// Positive empty-suite receipt written to `pytest.txt` when `pytest`
/// legitimately collects zero tests (`R-6c`, `#4526`). Strictly contains no
/// `::` substring so `pytest` parsers and `xtask gate inventory` always parse
/// it as zero tests while saved-listing readers can distinguish an explicit
/// empty suite from a 0-byte truncated file.
pub(crate) const PYTEST_EMPTY_RECEIPT: &str = "# goodfetch-pytest-listing-empty";

/// Returns `true` when `output` carries the explicit [`PYTEST_EMPTY_RECEIPT`]
/// marker line.
pub(crate) fn is_pytest_empty_receipt(output: &[u8]) -> bool {
    std::str::from_utf8(output)
        .is_ok_and(|text| text.lines().any(|line| line.trim() == PYTEST_EMPTY_RECEIPT))
}

fn pytest(output: &[u8]) -> Result<Vec<Listed>> {
    let listing = std::str::from_utf8(output).context("reading pytest's listing")?;
    Ok(listing
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#') && line.contains("::"))
        .map(|id| Listed {
            test: TestId(id.to_owned()),
            location: Location::File {
                path: id.split_once("::").map(|(file, _)| file.to_owned()),
                line: None,
            },
            tags: Vec::new(),
        })
        .collect())
}

fn canonical(path: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(path)
        .map(crate::tree::strip_verbatim_prefix)
        .with_context(|| format!("resolving {}", path.display()))
}

/// `path` from `root` (canonical), `/`-separated; `None` outside it.
pub(crate) fn relative(root: &Path, path: &Path) -> Option<String> {
    let path = crate::tree::strip_verbatim_prefix(std::fs::canonicalize(path).ok()?);
    let root = crate::tree::strip_verbatim_prefix(
        std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()),
    );
    let relative = path.strip_prefix(&root).ok()?;
    Some(
        relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

/// Relative path to an executable inside `.venv/` (`.venv\Scripts\<name>.exe`
/// on Windows, `.venv/bin/<name>` on Unix).
fn venv_bin(name: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(".venv")
            .join("Scripts")
            .join(format!("{name}.exe"))
    } else {
        PathBuf::from(".venv").join("bin").join(name)
    }
}

/// Relative path to an executable inside `node_modules/.bin/`
/// (`node_modules\.bin\<name>.cmd` on Windows, `node_modules/.bin/<name>` on Unix).
pub(crate) fn node_bin(name: &str) -> PathBuf {
    let base = PathBuf::from("node_modules").join(".bin");
    if cfg!(windows) {
        base.join(format!("{name}.cmd"))
    } else {
        base.join(name)
    }
}

fn installed(root: &Path, relative: &Path, install: &str) -> Result<PathBuf> {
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
            node_bin("vitest"),
            node_bin("playwright"),
            venv_bin("pytest"),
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

    #[cfg(unix)]
    fn init_clean_git_repo(root: &Path) {
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@goodfetch.dev"],
            vec!["config", "user.name", "Test User"],
            vec!["add", "-A"],
            vec!["commit", "-q", "-m", "initial"],
        ] {
            let status = Command::new("git")
                .args(&args)
                .current_dir(root)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        }
    }

    #[cfg(unix)]
    fn write_executable(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn clean_head_caches_runner_listing_and_invalidates_on_env_manifest_or_dirty_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".gitignore"), "/target\n").unwrap();
        std::fs::create_dir_all(root.join("test-support/python/src/goodfetch_test_support"))
            .unwrap();
        std::fs::write(
            root.join("test-support/python/src/goodfetch_test_support/plugin.py"),
            "# plugin\n",
        )
        .unwrap();
        let counter = root.join("target/pytest-invocations.log");
        write_executable(
            &root.join(venv_bin("pytest")),
            &format!(
                r#"#!/usr/bin/env bash
set -euo pipefail
mkdir -p "$(dirname "{counter}")"
echo "hit" >> "{counter}"
marker=""
for arg in "$@"; do
  case "$arg" in
    --marker-listing=*) marker="${{arg#--marker-listing=}}" ;;
  esac
done
if [[ -n "$marker" ]]; then
  printf '{{"tests":[{{"id":"tests/test_a.py::test_one","journey":[]}}]}}\n' > "$marker"
fi
echo "tests/test_a.py::test_one"
"#,
                counter = counter.display()
            ),
        );
        init_clean_git_repo(root);

        let opts = ListingOptions {
            test_suite: Some("pre-merge"),
            ..ListingOptions::default()
        };
        let first = output_with_options(Runner::Pytest, root, OsStr::new("cargo"), &opts).unwrap();
        let second = output_with_options(Runner::Pytest, root, OsStr::new("cargo"), &opts).unwrap();
        assert_eq!(first, second);
        let calls = std::fs::read_to_string(&counter).unwrap();
        assert_eq!(
            calls.lines().count(),
            1,
            "second identical listing on clean HEAD must hit the per-HEAD cache"
        );

        // Changing GOODFETCH_TEST_SUITE must miss the cache.
        let release_opts = ListingOptions {
            test_suite: Some("release"),
            ..ListingOptions::default()
        };
        let _ =
            output_with_options(Runner::Pytest, root, OsStr::new("cargo"), &release_opts).unwrap();
        let calls = std::fs::read_to_string(&counter).unwrap();
        assert_eq!(
            calls.lines().count(),
            2,
            "different GOODFETCH_TEST_SUITE must compute a distinct cache key"
        );

        // Writing target/docs-samples/manifest.json must miss the cache.
        let manifest = root.join("target/docs-samples/manifest.json");
        std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        std::fs::write(&manifest, r#"{"samples":[{"id":"s1"}]}"#).unwrap();
        let _ = output_with_options(Runner::Pytest, root, OsStr::new("cargo"), &opts).unwrap();
        let calls = std::fs::read_to_string(&counter).unwrap();
        assert_eq!(
            calls.lines().count(),
            3,
            "changing target/docs-samples/manifest.json must invalidate pytest listing cache"
        );

        // Dirtying a tracked file must bypass the cache completely.
        std::fs::write(
            root.join("test-support/python/src/goodfetch_test_support/plugin.py"),
            "# modified\n",
        )
        .unwrap();
        let _ = output_with_options(Runner::Pytest, root, OsStr::new("cargo"), &opts).unwrap();
        let _ = output_with_options(Runner::Pytest, root, OsStr::new("cargo"), &opts).unwrap();
        let calls = std::fs::read_to_string(&counter).unwrap();
        assert_eq!(
            calls.lines().count(),
            5,
            "dirty worktree must bypass per-HEAD listing cache"
        );
    }

    #[test]
    fn nextest_build_command_uses_prebuilt_metadata_only_when_profile_compatible() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let bin_meta = root.join("binaries-metadata.json");
        let cargo_meta = root.join("cargo-metadata.json");
        std::fs::write(&bin_meta, "{}").unwrap();
        std::fs::write(&cargo_meta, "{}").unwrap();
        let bin_str = bin_meta.display().to_string();
        let cargo_str = cargo_meta.display().to_string();

        // Compatible: built for t2 + test cargo-profile, requesting t2 + test -> uses --binaries-metadata & omits --workspace.
        let env_t2 = [
            (
                "GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA",
                bin_str.as_str(),
            ),
            (
                "GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA",
                cargo_str.as_str(),
            ),
            ("GOODFETCH_GATE_RUNTIME_NEXTEST_LISTING_PROFILE", "t2"),
            ("GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE", "test"),
        ];
        let opts_t2 = ListingOptions {
            cargo_profile: Some("test"),
            nextest_profile: Some("t2"),
            extra_env: &env_t2,
            ..ListingOptions::default()
        };
        let (cmd, _, _) =
            build_command(Runner::Nextest, root, OsStr::new("cargo"), &opts_t2).unwrap();
        let args: Vec<&str> = cmd.get_args().filter_map(OsStr::to_str).collect();
        assert!(
            args.contains(&"--binaries-metadata"),
            "compatible profile must use --binaries-metadata: {args:?}"
        );
        assert!(
            !args.contains(&"--workspace"),
            "--binaries-metadata must omit --workspace: {args:?}"
        );
        assert!(
            !args.contains(&"--cargo-profile"),
            "--binaries-metadata must omit --cargo-profile: {args:?}"
        );

        // Incompatible: built for t2, requesting unfiltered workspace (None) -> falls back to --workspace.
        let opts_full = ListingOptions {
            cargo_profile: Some("test"),
            nextest_profile: None,
            extra_env: &env_t2,
            ..ListingOptions::default()
        };
        let (cmd_full, _, _) =
            build_command(Runner::Nextest, root, OsStr::new("cargo"), &opts_full).unwrap();
        let args_full: Vec<&str> = cmd_full.get_args().filter_map(OsStr::to_str).collect();
        assert!(
            !args_full.contains(&"--binaries-metadata"),
            "t2-only binaries metadata must not be reused for unfiltered workspace listing: {args_full:?}"
        );
        assert!(
            args_full.contains(&"--workspace"),
            "fallback listing must include --workspace: {args_full:?}"
        );
    }

    #[test]
    fn nextest_build_command_checks_cargo_profile_compatibility() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let bin_meta = root.join("binaries-metadata.json");
        let cargo_meta = root.join("cargo-metadata.json");
        std::fs::write(&bin_meta, "{}").unwrap();
        std::fs::write(&cargo_meta, "{}").unwrap();
        let bin_str = bin_meta.display().to_string();
        let cargo_str = cargo_meta.display().to_string();

        let env_t2 = [
            (
                "GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA",
                bin_str.as_str(),
            ),
            (
                "GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA",
                cargo_str.as_str(),
            ),
            ("GOODFETCH_GATE_RUNTIME_NEXTEST_LISTING_PROFILE", "t2"),
            ("GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE", "test"),
        ];

        // Incompatible: cargo_profile mismatch (built for test, requesting release) -> falls back to --workspace.
        let opts_wrong_cargo = ListingOptions {
            cargo_profile: Some("release"),
            nextest_profile: Some("t2"),
            extra_env: &env_t2,
            ..ListingOptions::default()
        };
        let (cmd_wrong_cargo, _, _) = build_command(
            Runner::Nextest,
            root,
            OsStr::new("cargo"),
            &opts_wrong_cargo,
        )
        .unwrap();
        let args_wrong_cargo: Vec<&str> = cmd_wrong_cargo
            .get_args()
            .filter_map(OsStr::to_str)
            .collect();
        assert!(
            !args_wrong_cargo.contains(&"--binaries-metadata"),
            "mismatched cargo_profile metadata must not be reused: {args_wrong_cargo:?}"
        );
        assert!(
            args_wrong_cargo.contains(&"--workspace"),
            "mismatched cargo_profile fallback must include --workspace: {args_wrong_cargo:?}"
        );

        // Incompatible: missing/empty GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE when cargo_profile is requested -> falls back.
        // Pass an explicit empty override so an inherited outer-shell value (e.g. `ci/t3-run.sh`) cannot leak in.
        let env_missing_cargo = [
            (
                "GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA",
                bin_str.as_str(),
            ),
            (
                "GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA",
                cargo_str.as_str(),
            ),
            ("GOODFETCH_GATE_RUNTIME_NEXTEST_LISTING_PROFILE", "t2"),
            ("GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE", ""),
        ];
        let opts_missing_cargo = ListingOptions {
            cargo_profile: Some("test"),
            nextest_profile: Some("t2"),
            extra_env: &env_missing_cargo,
            ..ListingOptions::default()
        };
        let (cmd_missing_cargo, _, _) = build_command(
            Runner::Nextest,
            root,
            OsStr::new("cargo"),
            &opts_missing_cargo,
        )
        .unwrap();
        let args_missing_cargo: Vec<&str> = cmd_missing_cargo
            .get_args()
            .filter_map(OsStr::to_str)
            .collect();
        assert!(
            !args_missing_cargo.contains(&"--binaries-metadata"),
            "missing cargo_profile env must fail closed when cargo_profile is requested: {args_missing_cargo:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pytest_stdout_and_marker_listing_share_one_cached_execution() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".gitignore"), "/target\n").unwrap();
        std::fs::create_dir_all(root.join("test-support/python/src/goodfetch_test_support"))
            .unwrap();
        std::fs::write(
            root.join("test-support/python/src/goodfetch_test_support/plugin.py"),
            "# plugin\n",
        )
        .unwrap();
        let counter = root.join("target/pytest-shared.log");
        write_executable(
            &root.join(venv_bin("pytest")),
            &format!(
                r#"#!/usr/bin/env bash
set -euo pipefail
mkdir -p "$(dirname "{counter}")"
echo "run" >> "{counter}"
marker=""
for arg in "$@"; do
  case "$arg" in
    --marker-listing=*) marker="${{arg#--marker-listing=}}" ;;
  esac
done
if [[ -n "$marker" ]]; then
  printf '{{"tests":[{{"id":"tests/test_shared.py::test_ok","journey":[]}}]}}\n' > "$marker"
fi
echo "tests/test_shared.py::test_ok"
"#,
                counter = counter.display()
            ),
        );
        init_clean_git_repo(root);

        let cache = probe_cache(root);
        assert!(cache.is_some(), "clean git repo must produce a cache");
        let opts = ListingOptions {
            test_suite: Some("pre-merge"),
            ..ListingOptions::default()
        };
        let stdout = output_with_cache(
            cache.as_ref(),
            Runner::Pytest,
            root,
            OsStr::new("cargo"),
            &opts,
        )
        .unwrap();
        let markers = pytest_marker_listing_with_cache(cache.as_ref(), root, &opts).unwrap();
        assert!(String::from_utf8_lossy(&stdout).contains("tests/test_shared.py::test_ok"));
        assert!(String::from_utf8_lossy(&markers).contains("tests/test_shared.py::test_ok"));
        let calls = std::fs::read_to_string(&counter).unwrap();
        assert_eq!(
            calls.lines().count(),
            1,
            "stdout and marker listing must share one pytest --collect-only run"
        );
    }

    #[test]
    fn vitest_listing_plumbs_line_numbers_into_location_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let test_file = root.join("sdks/typescript/collie/src/sample.test.ts");
        std::fs::create_dir_all(test_file.parent().unwrap()).unwrap();
        std::fs::write(&test_file, "// test\n").unwrap();

        let payload = serde_json::json!([
            {
                "name": "suite > with line",
                "file": test_file,
                "project": "unit",
                "tags": ["hermetic"],
                "mode": "run",
                "line": 42
            },
            {
                "name": "suite > null line",
                "file": test_file,
                "project": "unit",
                "tags": [],
                "mode": "run",
                "line": null
            },
            {
                "name": "suite > omitted line",
                "file": test_file,
                "project": "unit",
                "tags": [],
                "mode": "run"
            }
        ]);
        let bytes = serde_json::to_vec(&payload).unwrap();
        let listed = parse_executable(Runner::Vitest, root, &bytes).unwrap();
        assert_eq!(listed.len(), 3);
        assert!(matches!(
            &listed[0].location,
            Location::File {
                path: Some(path),
                line: Some(42),
            } if path == "sdks/typescript/collie/src/sample.test.ts"
        ));
        assert!(matches!(
            &listed[1].location,
            Location::File {
                path: Some(path),
                line: None,
            } if path == "sdks/typescript/collie/src/sample.test.ts"
        ));
        assert!(matches!(
            &listed[2].location,
            Location::File {
                path: Some(path),
                line: None,
            } if path == "sdks/typescript/collie/src/sample.test.ts"
        ));
        assert!(
            VITEST_LISTING_SCRIPT.contains("includeTaskLocation: true")
                && VITEST_LISTING_SCRIPT.contains("test.location?.line"),
            "vitest-listing.mjs must enable includeTaskLocation and emit test.location?.line"
        );
    }

    #[test]
    fn pytest_parser_ignores_comment_lines_and_empty_receipt_contains_no_double_colon() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            !PYTEST_EMPTY_RECEIPT.contains("::"),
            "PYTEST_EMPTY_RECEIPT must never contain `::`"
        );

        let receipt_bytes = format!("{PYTEST_EMPTY_RECEIPT}\n");
        assert!(is_pytest_empty_receipt(receipt_bytes.as_bytes()));
        assert!(!is_pytest_empty_receipt(b""));
        assert!(!is_pytest_empty_receipt(b"tests/test_a.py::test_ok\n"));
        assert!(
            parse(Runner::Pytest, dir.path(), receipt_bytes.as_bytes())
                .unwrap()
                .is_empty()
        );
        assert!(
            parse_executable(Runner::Pytest, dir.path(), receipt_bytes.as_bytes())
                .unwrap()
                .is_empty()
        );

        let with_comments =
            b"# goodfetch-pytest-listing-empty\n# comment::with::colons\n  # indented::comment\ntests/test_ok.py::test_one\n";
        let listed = parse_executable(Runner::Pytest, dir.path(), with_comments).unwrap();
        let names: Vec<&str> = listed.iter().map(|t| t.test.as_str()).collect();
        assert_eq!(names, vec!["tests/test_ok.py::test_one"]);
    }
}
