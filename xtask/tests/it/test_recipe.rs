//! The `test` recipe's tool build (ADRs 0062 and 0094): every suite but
//! Quick builds the commit's executables through `xtask test-tools build`
//! before a runner starts and names the manifest in `GOODFETCH_TEST_TOOLS`.
//! The Quick suite builds none and leaves the variable unset: its tests run
//! in process (nextest's `quick` profile, Vitest's unit project, pytest
//! outside `tests/integration`) and none runs a tool, while the build of the
//! seven tools rebuilt every crate above the touched one and linked about
//! 1.3 GB of executables on each run, most of a `just test quick`'s time
//! (the implementation audit of 2026-11-25, measure 1). A quick test that
//! asks for one fails at once, naming `just test` (`tools()`). The recipe
//! runs here on a fixture workspace whose justfile imports the repository's,
//! so that the recipe's own `just _test-tools` finds it, with a stand-in
//! `cargo` that records each call and the variable's state when the test
//! runner starts.
#![cfg(unix)]

use std::path::Path;

use rstest::rstest;

use crate::workspace::{Workspace, write_executable};

/// The recipe's helper scripts, copied from the repository.
const SCRIPTS: [&str; 5] = [
    "ci/order-seed.sh",
    "ci/order-arguments.sh",
    "ci/nextest-skips.sh",
    "ci/os-services.sh",
    "ci/quick-targets.sh",
];

struct Run {
    code: Option<i32>,
    /// Each `cargo` call's arguments, in order.
    calls: Vec<String>,
    /// `GOODFETCH_TEST_TOOLS` as the test runner saw it: the manifest's
    /// path, or `unset`; `None` when no runner started.
    tools_variable: Option<String>,
    /// `GOODFETCH_TEST_SUITE` as the test runner saw it: the suite name, or
    /// `unset`; `None` when no runner started.
    suite_variable: Option<String>,
    /// Contents of `target/non-junit-failure.txt` after the run, if created.
    non_junit_failure: Option<String>,
    output: String,
}

impl Run {
    fn builds_the_tools(&self) -> bool {
        self.test_tools_build_call().is_some()
    }

    fn test_tools_build_call(&self) -> Option<&str> {
        self.calls
            .iter()
            .find(|call| call.contains("-- test-tools build "))
            .map(String::as_str)
    }

    fn starts_the_test_runner(&self) -> bool {
        self.calls
            .iter()
            .any(|call| call.starts_with("insta test ") || call.starts_with("nextest run "))
    }
}

fn create_fixture_workspace(repository: &Path) -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    for script in SCRIPTS {
        let copy = workspace.path().join(script);
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        std::fs::copy(repository.join(script), copy).unwrap();
    }
    for manifest in [
        "crates/goodfetch-engine/Cargo.toml",
        "crates/goodfetch-collie/Cargo.toml",
        "crates/goodfetch-page/Cargo.toml",
        "sdks/typescript/collie/package.json",
        "sdks/typescript/collie-client/package.json",
        "sdks/typescript/smoke/package.json",
        "sdks/typescript/foxhound/package.json",
        "sdks/python/collie/pyproject.toml",
        "sdks/python/collie/tests/integration/test_five_word_port.py",
        "sdks/python/collie-client/pyproject.toml",
        "sdks/python/foxhound/pyproject.toml",
        "evals/package.json",
        "adapters/foxhound/custom/package.json",
        "crates/foxhound/goodfetch-custom-future/Cargo.toml",
    ] {
        let path = workspace.path().join(manifest);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "{}\n").unwrap();
    }
    std::fs::write(
        workspace.path().join("justfile"),
        format!("import '{}'\n", repository.join("justfile").display()),
    )
    .unwrap();
    // `ci/order-seed.sh` reads the committed tree.
    workspace.git(&["init", "--quiet"]);
    workspace.git(&["add", "--all"]);
    workspace.git(&["commit", "--quiet", "--no-verify", "--message", "fixture"]);
    workspace
}

/// Runs `just test <suite> <packages...>` in a fixture workspace, with a stale
/// manifest path in `GOODFETCH_TEST_TOOLS` and extra `env` overrides, as a
/// shell that ran `just test` earlier may hold one. The stand-in `cargo`
/// answers `metadata` with one library crate, `quarantine exclude` with no
/// exclusion and `os-services check` with no skipped service, writes the
/// manifest a `test-tools build` asks for, records the variable when the test
/// runner starts, and fails on any later command, which ends the recipe after
/// what this module checks.
fn test_recipe_with(suite: &str, packages: &[&str], env: &[(&str, &str)]) -> Run {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let workspace = create_fixture_workspace(&repository);
    let stand_in = workspace.path().join("stand-in");
    std::fs::create_dir_all(&stand_in).unwrap();
    let calls = stand_in.join("calls");
    let variable = stand_in.join("tools-variable");
    let suite_variable = stand_in.join("suite-variable");
    write_executable(
        &stand_in.join("cargo"),
        &format!(
            r#"#!/bin/sh
echo "$*" >>"{calls}"
case "$1" in
  metadata) echo '{{"packages":[{{"name":"sample","targets":[{{"kind":["lib"],"name":"sample"}}]}}]}}' ;;
  run)
    while [ "$1" != -- ]; do shift; done
    shift
    case "$1" in
      quarantine) echo '{{"nextest":[],"vitest":[],"playwright":[],"pytest":[]}}' ;;
      test-tools)
        while [ "$1" != --out ]; do shift; done
        mkdir -p "$(dirname "$2")" && echo '{{}}' >"$2"
        ;;
      *) : ;;
    esac
    ;;
  insta | nextest)
    echo "${{GOODFETCH_TEST_TOOLS-unset}}" >"{variable}"
    echo "${{GOODFETCH_TEST_SUITE-unset}}" >"{suite_variable}"
    if [ -n "${{GOODFETCH_TEST_STANDIN_JUNIT_PATH:-}}" ]; then
      mkdir -p "$(dirname "$GOODFETCH_TEST_STANDIN_JUNIT_PATH")"
      printf '%s\n' "${{GOODFETCH_TEST_STANDIN_JUNIT_BODY:-}}" >"$GOODFETCH_TEST_STANDIN_JUNIT_PATH"
    fi
    exit "${{GOODFETCH_TEST_STANDIN_EXIT:-0}}"
    ;;
  test)
    if [ "${{GOODFETCH_TEST_STANDIN_DOCTEST_PASS:-0}}" = 1 ]; then exit 0; fi
    exit 2
    ;;
  *) exit 2 ;;
esac
"#,
            calls = calls.display(),
            variable = variable.display(),
            suite_variable = suite_variable.display()
        ),
    );
    for runner in ["pnpm", "uv"] {
        write_executable(&stand_in.join(runner), "#!/bin/sh\nexit 0\n");
    }
    let mut command = workspace.just(&stand_in);
    command
        .arg("test")
        .arg(suite)
        .args(packages)
        .env("GOODFETCH_TEST_TOOLS", "/stale/test-tools.json")
        .env("CARGO_NET_OFFLINE", "true");
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().unwrap();
    Run {
        code: output.status.code(),
        calls: std::fs::read_to_string(&calls)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect(),
        tools_variable: std::fs::read_to_string(&variable)
            .ok()
            .map(|text| text.trim().to_owned()),
        suite_variable: std::fs::read_to_string(&suite_variable)
            .ok()
            .map(|text| text.trim().to_owned()),
        non_junit_failure: std::fs::read_to_string(
            workspace.path().join("target/non-junit-failure.txt"),
        )
        .ok()
        .map(|text| text.trim().to_owned()),
        output: format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    }
}

fn test_recipe(suite: &str) -> Run {
    test_recipe_with(suite, &["sample"], &[])
}

#[test]
fn the_quick_suite_builds_no_test_tool_and_runs_its_tests_with_the_manifest_unset() {
    let run = test_recipe("quick");

    assert_eq!(run.code, Some(0), "{}", run.output);
    assert!(
        !run.builds_the_tools(),
        "the Quick suite built the test tools:\n{}",
        run.calls.join("\n")
    );
    assert!(run.starts_the_test_runner(), "{}", run.calls.join("\n"));
    assert_eq!(
        run.tools_variable.as_deref(),
        Some("unset"),
        "{}",
        run.output
    );
}

#[test]
fn every_other_suite_builds_the_tools_before_its_runners_start_and_names_the_manifest() {
    let run = test_recipe("pre-merge");

    let built = run
        .calls
        .iter()
        .position(|call| call.contains("-- test-tools build "));
    let started = run
        .calls
        .iter()
        .position(|call| call.starts_with("insta test ") || call.starts_with("nextest run "));
    assert!(
        matches!((built, started), (Some(built), Some(started)) if built < started),
        "tools built at {built:?}, runner started at {started:?}:\n{}\n{}",
        run.calls.join("\n"),
        run.output
    );
    let manifest = run.tools_variable.as_deref().unwrap_or("unset");
    assert!(
        manifest.ends_with("/target/test-tools.json"),
        "{manifest}\n{}",
        run.output
    );
}

#[rstest]
#[case::engine(&["goodfetch-engine"])]
#[case::collie(&["goodfetch-collie"])]
#[case::page_and_engine(&["goodfetch-page", "goodfetch-engine"])]
#[case::proving_ground(&["goodfetch-proving-ground"])]
#[case::ts_collie(&["sdks/typescript/collie"])]
#[case::ts_collie_normalized(&["./sdks/typescript/collie/"])]
#[case::ts_collie_client(&["sdks/typescript/collie-client"])]
#[case::ts_smoke(&["sdks/typescript/smoke"])]
#[case::py_collie_client(&["sdks/python/collie-client"])]
fn collie_only_package_selection_builds_minimal_tools_and_skips_foxhound(
    #[case] packages: &[&str],
) {
    let run = test_recipe_with("pre-merge", packages, &[]);

    let build = run
        .test_tools_build_call()
        .unwrap_or_else(|| panic!("no test-tools build call:\n{}", run.output));
    assert!(
        build.contains(
            "--tool collie --tool proving_ground --tool test_env --tool scripted_engine --tool scripted_plugin"
        ),
        "expected minimal Collie tools, got: {build}"
    );
    assert!(
        !build.contains("foxhound"),
        "Collie-only selection must not build foxhound: {build}"
    );
}

#[rstest]
#[case::workspace(&[])]
#[case::foxhound(&["goodfetch-foxhound"])]
#[case::crawl(&["goodfetch-crawl"])]
#[case::fetch_tier(&["goodfetch-fetch-tier"])]
#[case::sink_wildcard(&["goodfetch-sink-s3"])]
#[case::foxhound_dir(&["crates/foxhound/goodfetch-frontier"])]
#[case::foxhound_crate_by_dir(&["goodfetch-custom-future"])]
#[case::ts_foxhound(&["sdks/typescript/foxhound"])]
#[case::ts_foxhound_dot_slash(&["./sdks/typescript/foxhound"])]
#[case::py_collie(&["sdks/python/collie"])]
#[case::py_collie_five_word_port(&["sdks/python/collie/tests/integration/test_five_word_port.py"])]
#[case::py_foxhound(&["sdks/python/foxhound"])]
#[case::bench(&["bench"])]
#[case::adapter_foxhound(&["adapters/foxhound/custom"])]
#[case::conformance(&["goodfetch-conformance"])]
#[case::stub_gateway(&["goodfetch-stub-gateway"])]
#[case::test_support(&["goodfetch-test-support"])]
#[case::xtask(&["xtask"])]
#[case::shuffled_all(&["--shuffled-all", "goodfetch-engine"])]
fn foxhound_cross_product_or_workspace_selection_builds_all_tools(#[case] packages: &[&str]) {
    let run = test_recipe_with("pre-merge", packages, &[]);

    let build = run
        .test_tools_build_call()
        .unwrap_or_else(|| panic!("no test-tools build call:\n{}", run.output));
    assert!(
        !build.contains("--tool "),
        "expected all tools (no --tool flag), got: {build}"
    );
}

#[test]
fn engine_override_builds_all_tools() {
    let run = test_recipe_with(
        "pre-merge",
        &["goodfetch-engine"],
        &[("GOODFETCH_TEST_ENGINE", "/tmp/custom-engine")],
    );

    let build = run
        .test_tools_build_call()
        .unwrap_or_else(|| panic!("no test-tools build call:\n{}", run.output));
    assert!(!build.contains("--tool "), "got: {build}");
    assert!(
        build.contains("--engine /tmp/custom-engine"),
        "got: {build}"
    );
}

#[test]
fn test_selection_builds_all_tools() {
    let selection_file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(selection_file.path(), "nextest\ttest(foo)\n").unwrap();

    let run = test_recipe_with(
        "pre-merge",
        &["goodfetch-engine"],
        &[(
            "GOODFETCH_TEST_SELECTION",
            selection_file.path().to_str().unwrap(),
        )],
    );

    let build = run
        .test_tools_build_call()
        .unwrap_or_else(|| panic!("no test-tools build call:\n{}", run.output));
    assert!(!build.contains("--tool "), "got: {build}");
}

#[rstest]
#[case::quick("quick", "quick", "quick")]
#[case::pre_merge("pre-merge", "pre-merge", "ci")]
#[case::t2("t2", "pre-merge", "t2")]
#[case::release("release", "release", "ci")]
fn test_recipe_exports_canonical_suite_and_selects_nextest_profile(
    #[case] suite_arg: &str,
    #[case] expected_env: &str,
    #[case] expected_profile: &str,
) {
    let run = test_recipe(suite_arg);

    assert_eq!(
        run.suite_variable.as_deref(),
        Some(expected_env),
        "just test {suite_arg} exported wrong GOODFETCH_TEST_SUITE:\n{}",
        run.output
    );
    let expected_flag = format!("--nextest-profile {expected_profile}");
    assert!(
        run.calls.iter().any(|call| call.contains(&expected_flag)),
        "just test {suite_arg} did not pass `{expected_flag}`:\n{}",
        run.calls.join("\n")
    );
}

#[test]
fn test_recipe_rejects_unknown_suite_before_building_tools() {
    let run = test_recipe("unknown-suite");

    assert_eq!(run.code, Some(2), "{}", run.output);
    assert!(
        !run.builds_the_tools(),
        "unknown suite must fail before building tools:\n{}",
        run.calls.join("\n")
    );
    assert!(
        !run.starts_the_test_runner(),
        "unknown suite must not start a test runner:\n{}",
        run.calls.join("\n")
    );
}

#[test]
fn cargo_insta_exit_one_with_junit_failure_does_not_record_nextest_crash() {
    let junit = r#"<testsuites><testsuite name="sample::it"><testcase name="known"><failure message="boom"/></testcase></testsuite></testsuites>"#;
    let run = test_recipe_with(
        "t2",
        &["sample"],
        &[
            ("GOODFETCH_TEST_STANDIN_EXIT", "1"),
            (
                "GOODFETCH_TEST_STANDIN_JUNIT_PATH",
                "target/nextest/t2/junit.xml",
            ),
            ("GOODFETCH_TEST_STANDIN_JUNIT_BODY", junit),
            ("GOODFETCH_TEST_STANDIN_DOCTEST_PASS", "1"),
        ],
    );

    assert_eq!(run.code, Some(100), "{}", run.output);
    assert_eq!(
        run.non_junit_failure, None,
        "cargo insta exit 1 with a JUnit <failure> must not be marked nextest-crash:\n{}",
        run.output
    );
}

#[rstest]
#[case::missing_junit("1", "", "")]
#[case::passing_junit_only(
    "1",
    "target/nextest/t2/junit.xml",
    r#"<testsuites><testsuite name="sample::it"><testcase name="ok"/></testsuite></testsuites>"#
)]
#[case::crash_signal_even_with_junit_failure(
    "139",
    "target/nextest/t2/junit.xml",
    r#"<testsuites><testsuite name="sample::it"><testcase name="known"><failure message="boom"/></testcase></testsuite></testsuites>"#
)]
fn cargo_insta_non_junit_or_crash_exit_records_nextest_crash(
    #[case] exit_code: &str,
    #[case] junit_path: &str,
    #[case] junit_body: &str,
) {
    let mut env = vec![
        ("GOODFETCH_TEST_STANDIN_EXIT", exit_code),
        ("GOODFETCH_TEST_STANDIN_DOCTEST_PASS", "1"),
    ];
    if !junit_path.is_empty() {
        env.push(("GOODFETCH_TEST_STANDIN_JUNIT_PATH", junit_path));
        env.push(("GOODFETCH_TEST_STANDIN_JUNIT_BODY", junit_body));
    }
    let run = test_recipe_with("t2", &["sample"], &env);

    assert_eq!(run.code, Some(100), "{}", run.output);
    assert_eq!(
        run.non_junit_failure.as_deref(),
        Some(format!("nextest-crash:{exit_code}").as_str()),
        "{}",
        run.output
    );
}

#[test]
fn direct_nextest_exit_one_still_records_nextest_crash() {
    let selection_file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(selection_file.path(), "nextest\ttest(foo)\n").unwrap();
    let junit = r#"<testsuites><testsuite name="sample::it"><testcase name="known"><failure message="boom"/></testcase></testsuite></testsuites>"#;
    let run = test_recipe_with(
        "t2",
        &["sample"],
        &[
            (
                "GOODFETCH_TEST_SELECTION",
                selection_file.path().to_str().unwrap(),
            ),
            ("GOODFETCH_TEST_STANDIN_EXIT", "1"),
            (
                "GOODFETCH_TEST_STANDIN_JUNIT_PATH",
                "target/nextest/t2/junit.xml",
            ),
            ("GOODFETCH_TEST_STANDIN_JUNIT_BODY", junit),
        ],
    );

    assert_eq!(run.code, Some(100), "{}", run.output);
    assert_eq!(
        run.non_junit_failure.as_deref(),
        Some("nextest-crash:1"),
        "direct `cargo nextest run` exiting 1 must still be treated as a crash:\n{}",
        run.output
    );
}

fn setup_split_runner_fixture(repository: &Path) -> (Workspace, std::path::PathBuf) {
    let workspace = create_fixture_workspace(repository);
    let stand_in = workspace.path().join("stand-in");
    std::fs::create_dir_all(&stand_in).unwrap();
    let cargo_calls = stand_in.join("cargo-calls");
    let runner_calls = stand_in.join("runner-calls");
    write_executable(
        &stand_in.join("cargo"),
        &format!(
            r#"#!/bin/sh
echo "$*" >>"{cargo_calls}"
case "$1" in
  metadata) echo '{{"packages":[{{"name":"sample","targets":[{{"kind":["lib"],"name":"sample"}}]}}]}}' ;;
  run)
    while [ "$1" != -- ]; do shift; done
    shift
    case "$1" in
      quarantine) echo '{{"nextest":[],"vitest":[],"playwright":[],"pytest":[]}}' ;;
      test-tools)
        while [ "$1" != --out ]; do shift; done
        mkdir -p "$(dirname "$2")" && echo '{{}}' >"$2"
        ;;
      docs-samples) echo "docs-samples $*" >>"{runner_calls}" ;;
      *) : ;;
    esac
    ;;
  insta | nextest | test) exit 0 ;;
  *) exit 2 ;;
esac
"#,
            cargo_calls = cargo_calls.display(),
            runner_calls = runner_calls.display(),
        ),
    );
    for runner in ["pnpm", "uv"] {
        write_executable(
            &stand_in.join(runner),
            &format!(
                "#!/bin/sh\necho \"{runner} $*\" >>\"{runner_calls}\"\nexit 0\n",
                runner_calls = runner_calls.display(),
            ),
        );
    }
    (workspace, stand_in)
}

#[rstest]
#[case::vitest("--vitest-only", "pnpm exec vitest run")]
#[case::playwright("--playwright-only", "pnpm exec playwright test")]
#[case::pytest("--pytest-only", "uv run pytest")]
fn single_runner_flags_isolate_non_rust_runner_and_preserve_rust_artifacts(
    #[case] flag: &str,
    #[case] expected_prefix: &str,
) {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let (workspace, stand_in) = setup_split_runner_fixture(&repository);

    // Pre-populate Rust exercise records, nextest JUnit, test-tools manifest,
    // and docs-samples manifest to prove concurrent non-Rust runs never wipe
    // Rust artifacts or rebuild test-tools or run docs-samples check inline.
    workspace.write("target/test-records/keep.json", b"{}\n");
    workspace.write("target/nextest/t2/junit.xml", b"<testsuites/>\n");
    workspace.write("target/test-tools.json", b"{}\n");
    workspace.write("target/docs-samples/manifest.json", b"{\"samples\":[]}\n");
    workspace.write("target/docs-samples/counts/vitest-collie.json", b"{}\n");

    let output = workspace
        .just(&stand_in)
        .args(["test", "t2", "--shuffled-all", flag])
        .env("GOODFETCH_GATE_RUNTIME_TEST_TOOLS_READY", "1")
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(0), "{combined}");

    let runner_calls: Vec<String> = std::fs::read_to_string(stand_in.join("runner-calls"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        runner_calls.len(),
        1,
        "expected exactly one runner invocation for {flag}, got: {runner_calls:?}\n{combined}"
    );
    assert!(
        runner_calls[0].starts_with(expected_prefix),
        "expected `{expected_prefix}`, got `{}`",
        runner_calls[0]
    );

    let cargo_calls = std::fs::read_to_string(stand_in.join("cargo-calls")).unwrap_or_default();
    assert!(
        !cargo_calls.contains("-- test-tools build "),
        "GOODFETCH_GATE_RUNTIME_TEST_TOOLS_READY=1 with existing manifest must skip test-tools build:\n{cargo_calls}"
    );
    assert!(
        !cargo_calls.contains("insta test ") && !cargo_calls.contains("nextest run "),
        "single-runner flag {flag} must not invoke Rust nextest:\n{cargo_calls}"
    );
    assert!(
        workspace
            .path()
            .join("target/test-records/keep.json")
            .is_file(),
        "non-Rust run must not wipe target/test-records"
    );
    assert!(
        workspace
            .path()
            .join("target/nextest/t2/junit.xml")
            .is_file(),
        "non-Rust run must not wipe target/nextest/t2/junit.xml"
    );
}

#[test]
fn test_tools_ready_flag_fails_safe_when_manifest_missing() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let (workspace, stand_in) = setup_split_runner_fixture(&repository);

    let output = workspace
        .just(&stand_in)
        .args(["test", "t2", "--shuffled-all", "--vitest-only"])
        .env("GOODFETCH_GATE_RUNTIME_TEST_TOOLS_READY", "1")
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let cargo_calls = std::fs::read_to_string(stand_in.join("cargo-calls")).unwrap_or_default();
    assert!(
        cargo_calls.contains("-- test-tools build "),
        "missing target/test-tools.json must fall back to building test tools:\n{cargo_calls}"
    );
}

#[test]
fn skip_docs_samples_check_env_and_private_docs_samples_check_recipe() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let (workspace, stand_in) = setup_split_runner_fixture(&repository);

    workspace.write("target/docs-samples/manifest.json", b"{\"samples\":[]}\n");
    workspace.write("target/docs-site/language-check.json", b"{}\n");
    workspace.write("target/docs-samples/counts/rustdoc-collie.json", b"{}\n");
    workspace.write("target/docs-samples/counts/vitest-collie.json", b"{}\n");

    let skipped = workspace
        .just(&stand_in)
        .args(["test", "t2", "sample"])
        .env("GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK", "1")
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    assert_eq!(
        skipped.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&skipped.stdout),
        String::from_utf8_lossy(&skipped.stderr)
    );
    let calls_during_rust =
        std::fs::read_to_string(stand_in.join("runner-calls")).unwrap_or_default();
    assert!(
        !calls_during_rust.contains("docs-samples check"),
        "GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK=1 must skip inline docs-samples check:\n{calls_during_rust}"
    );

    let check_out = workspace
        .just(&stand_in)
        .arg("_docs-samples-check")
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    assert_eq!(
        check_out.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&check_out.stdout),
        String::from_utf8_lossy(&check_out.stderr)
    );
    let calls_after = std::fs::read_to_string(stand_in.join("runner-calls")).unwrap_or_default();
    assert!(
        calls_after.contains("docs-samples check")
            && calls_after.contains("--language-check target/docs-site/language-check.json")
            && calls_after
                .contains("--runner-counts target/docs-samples/counts/rustdoc-collie.json")
            && calls_after
                .contains("--runner-counts target/docs-samples/counts/vitest-collie.json"),
        "_docs-samples-check must pass language-check and all runner-counts files:\n{calls_after}"
    );

    // Fail-closed: if language-check.json exists without manifest.json, _docs-samples-check must fail.
    std::fs::remove_file(workspace.path().join("target/docs-samples/manifest.json")).unwrap();
    let missing_manifest = workspace
        .just(&stand_in)
        .arg("_docs-samples-check")
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    assert_ne!(
        missing_manifest.status.code(),
        Some(0),
        "_docs-samples-check must fail closed when language-check.json exists without manifest.json"
    );
}

#[test]
fn justfile_pytest_miri_and_loom_honor_reserved_grants_and_reject_zero_grant() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();

    // 1. Real `just test t2 --shuffled-all --pytest-only` worker selection.
    let run_pytest = |envs: &[(&str, &str)]| -> String {
        let (workspace, stand_in) = setup_split_runner_fixture(&repository);
        workspace.write("target/test-tools.json", b"{}\n");
        let mut cmd = workspace.just(&stand_in);
        cmd.args(["test", "t2", "--shuffled-all", "--pytest-only"])
            .env_remove("CI")
            .env_remove("NEXTEST_TEST_THREADS")
            .env_remove("GOODFETCH_PYTEST_WORKERS")
            .env_remove("GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS")
            .env("GOODFETCH_GATE_RUNTIME_TEST_TOOLS_READY", "1")
            .env("GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK", "1")
            .env("CARGO_NET_OFFLINE", "true");
        for &(k, v) in envs {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::read_to_string(stand_in.join("runner-calls")).unwrap_or_default()
    };

    let grant_12 = run_pytest(&[("GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS", "12")]);
    assert!(
        grant_12.contains("-n 12 --dist=loadgroup"),
        "expected grant 12 in pytest invocation:\n{grant_12}"
    );
    let override_0 = run_pytest(&[
        ("GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS", "12"),
        ("GOODFETCH_PYTEST_WORKERS", "0"),
    ]);
    assert!(
        override_0.contains("-n 0 --dist=loadgroup"),
        "expected operator override 0 in pytest invocation:\n{override_0}"
    );
    let zero_grant_local = run_pytest(&[("GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS", "0")]);
    assert!(
        zero_grant_local.contains("-n 4 --dist=loadgroup"),
        "zero grant must be rejected and fall back to local default 4:\n{zero_grant_local}"
    );
    let zero_grant_ci = run_pytest(&[
        ("GOODFETCH_GATE_RUNTIME_GRANT_PYTEST_WORKERS", "0"),
        ("CI", "true"),
    ]);
    assert!(
        zero_grant_ci.contains("-n 8 --dist=loadgroup"),
        "zero grant in CI must fall back to CI default 8:\n{zero_grant_ci}"
    );
}

#[test]
fn justfile_miri_and_loom_honor_reserved_grants_and_reject_zero_grant() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();

    // Real `just miri` and `just loom` recipes with stand-in `uv` (real python3) and `cargo`.
    let workspace = create_fixture_workspace(&repository);
    workspace.write(
        "ci/miri.toml",
        b"toolchain = \"nightly-2026-01-01\"\n[[module]]\ncrate = \"goodfetch-engine\"\nfilter = \"lease::\"\n",
    );
    workspace.write(
        "ci/loom.toml",
        b"preemptions = 2\n[[module]]\ncrate = \"goodfetch-engine\"\nfilter = \"loom::\"\n",
    );
    let stand_in = workspace.path().join("stand-in");
    std::fs::create_dir_all(&stand_in).unwrap();
    let cargo_calls = stand_in.join("cargo-calls");
    write_executable(
        &stand_in.join("cargo"),
        &format!(
            "#!/bin/sh\necho \"$*\" >>\"{}\"\nexit 0\n",
            cargo_calls.display()
        ),
    );
    write_executable(
        &stand_in.join("uv"),
        "#!/bin/sh\nwhile [ \"$#\" -gt 0 ]; do\n  case \"$1\" in\n    python) shift; exec python3 \"$@\" ;;\n    *) shift ;;\n  esac\ndone\nexit 1\n",
    );

    let run_recipe = |recipe: &str, envs: &[(&str, &str)]| -> String {
        let _ = std::fs::remove_file(&cargo_calls);
        let mut cmd = workspace.just(&stand_in);
        cmd.arg(recipe)
            .env_remove("GOODFETCH_GATE_RUNTIME_GRANT_MIRI_JOBS")
            .env_remove("GOODFETCH_GATE_RUNTIME_GRANT_MIRI_THREADS")
            .env_remove("GOODFETCH_GATE_RUNTIME_GRANT_LOOM_JOBS")
            .env_remove("GOODFETCH_GATE_RUNTIME_GRANT_LOOM_THREADS");
        for &(k, v) in envs {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{recipe} failed:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::read_to_string(&cargo_calls).unwrap_or_default()
    };

    let miri_granted = run_recipe(
        "miri",
        &[
            ("GOODFETCH_GATE_RUNTIME_GRANT_MIRI_JOBS", "8"),
            ("GOODFETCH_GATE_RUNTIME_GRANT_MIRI_THREADS", "6"),
        ],
    );
    assert!(
        miri_granted.contains("--jobs 8") && miri_granted.contains("--test-threads=6"),
        "miri must honor grants:\n{miri_granted}"
    );
    let miri_default = run_recipe(
        "miri",
        &[
            ("GOODFETCH_GATE_RUNTIME_GRANT_MIRI_JOBS", "0"),
            ("GOODFETCH_GATE_RUNTIME_GRANT_MIRI_THREADS", "0"),
        ],
    );
    assert!(
        miri_default.contains("--jobs 4") && miri_default.contains("--test-threads=4"),
        "miri must reject 0 grants and fall back to 4/4:\n{miri_default}"
    );

    let loom_granted = run_recipe(
        "loom",
        &[
            ("GOODFETCH_GATE_RUNTIME_GRANT_LOOM_JOBS", "7"),
            ("GOODFETCH_GATE_RUNTIME_GRANT_LOOM_THREADS", "5"),
        ],
    );
    assert!(
        loom_granted.contains("--jobs 7") && loom_granted.contains("--test-threads=5"),
        "loom must honor grants:\n{loom_granted}"
    );
    let loom_default = run_recipe(
        "loom",
        &[
            ("GOODFETCH_GATE_RUNTIME_GRANT_LOOM_JOBS", "0"),
            ("GOODFETCH_GATE_RUNTIME_GRANT_LOOM_THREADS", "0"),
        ],
    );
    assert!(
        loom_default.contains("--jobs 4") && loom_default.contains("--test-threads=4"),
        "loom must reject 0 grants and fall back to 4/4:\n{loom_default}"
    );
}
