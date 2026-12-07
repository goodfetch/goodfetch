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

use crate::common::workspace::{Workspace, write_executable};

/// The recipe's helper scripts, copied from the repository.
const SCRIPTS: [&str; 7] = [
    "ci/evidence-manifest.sh",
    "ci/insta-nextest-wrapper.sh",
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
    /// Each `pnpm` call's arguments, in order.
    pnpm_calls: Vec<String>,
    /// Each `uv` call's arguments, in order.
    uv_calls: Vec<String>,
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
        "adapters/collie/langchain/package.json",
        "adapters/collie/langchain/pyproject.toml",
        "adapters/foxhound/langchain/package.json",
        "adapters/foxhound/langchain/pyproject.toml",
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
struct StandInLogs {
    calls: std::path::PathBuf,
    pnpm_calls: std::path::PathBuf,
    uv_calls: std::path::PathBuf,
    variable: std::path::PathBuf,
    suite_variable: std::path::PathBuf,
}

fn write_standin_tools(stand_in: &Path) -> StandInLogs {
    std::fs::create_dir_all(stand_in).unwrap();
    let logs = StandInLogs {
        calls: stand_in.join("calls"),
        pnpm_calls: stand_in.join("pnpm-calls"),
        uv_calls: stand_in.join("uv-calls"),
        variable: stand_in.join("tools-variable"),
        suite_variable: stand_in.join("suite-variable"),
    };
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
    if [ "$1" = "insta" ] && [ -n "${{GOODFETCH_NEXTEST_EXIT_FILE:-}}" ] && [ -n "${{GOODFETCH_TEST_STANDIN_NEXTEST_EXIT:-}}" ]; then
      printf '%s\n' "$GOODFETCH_TEST_STANDIN_NEXTEST_EXIT" >"$GOODFETCH_NEXTEST_EXIT_FILE"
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
            calls = logs.calls.display(),
            variable = logs.variable.display(),
            suite_variable = logs.suite_variable.display()
        ),
    );
    write_executable(
        &stand_in.join("pnpm"),
        &format!(
            "#!/bin/sh\necho \"$*\" >>\"{}\"\nexit \"${{GOODFETCH_TEST_STANDIN_PNPM_EXIT:-0}}\"\n",
            logs.pnpm_calls.display()
        ),
    );
    write_executable(
        &stand_in.join("uv"),
        &format!(
            "#!/bin/sh\necho \"$*\" >>\"{}\"\nexit \"${{GOODFETCH_TEST_STANDIN_UV_EXIT:-0}}\"\n",
            logs.uv_calls.display()
        ),
    );
    logs
}

fn test_recipe_with(suite: &str, packages: &[&str], env: &[(&str, &str)]) -> Run {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let workspace = create_fixture_workspace(&repository);
    let stand_in = workspace.path().join("stand-in");
    let logs = write_standin_tools(&stand_in);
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
        calls: std::fs::read_to_string(&logs.calls)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect(),
        pnpm_calls: std::fs::read_to_string(&logs.pnpm_calls)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect(),
        uv_calls: std::fs::read_to_string(&logs.uv_calls)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect(),
        tools_variable: std::fs::read_to_string(&logs.variable)
            .ok()
            .map(|text| text.trim().to_owned()),
        suite_variable: std::fs::read_to_string(&logs.suite_variable)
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

#[test]
fn unified_workspace_chunk_uses_workspace_filterset_and_honors_hoisted_setup() {
    let tools = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tools.path(), "{}\n").unwrap();
    let quarantine = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        quarantine.path(),
        r#"{"nextest":[],"vitest":[],"playwright":[],"pytest":[]}"#,
    )
    .unwrap();

    let run = test_recipe_with(
        "pre-merge",
        &["crate-a", "crate-b"],
        &[
            ("GOODFETCH_TEST_UNIFIED_WORKSPACE", "1"),
            ("GOODFETCH_TEST_TOOLS", tools.path().to_str().unwrap()),
            ("GOODFETCH_TEST_TOOLS_PREPARED", "1"),
            (
                "GOODFETCH_TEST_QUARANTINE_FILE",
                quarantine.path().to_str().unwrap(),
            ),
            ("GOODFETCH_TEST_SKIP_DOCTESTS", "1"),
            ("GOODFETCH_TEST_DEFER_UNREFERENCED", "1"),
        ],
    );

    assert_eq!(run.code, Some(0), "{}", run.output);
    assert!(
        !run.builds_the_tools(),
        "prepared test tools must not be rebuilt per chunk: {:?}",
        run.calls
    );
    assert!(
        !run.calls.iter().any(|c| c.contains("quarantine exclude")),
        "prepared quarantine exclusions must not be re-queried per chunk: {:?}",
        run.calls
    );
    assert!(
        !run.calls
            .iter()
            .any(|c| c.starts_with("test ") && c.contains("--doc")),
        "doctests must be skipped inside chunk invocations: {:?}",
        run.calls
    );
    assert!(
        run.calls.iter().any(|c| {
            c.starts_with("insta test --workspace ") && c.contains("--unreferenced ignore")
        }),
        "chunked run must invoke cargo insta test --workspace with --unreferenced ignore: {:?}",
        run.calls
    );
}

#[test]
fn test_recipe_writes_immutable_evidence_manifest_when_evidence_dir_is_set() {
    let ev_dir = tempfile::tempdir().unwrap();
    let ev_path = ev_dir.path().join("001-t2-suite-chunk-1");
    let junit = r#"<testsuites><testsuite name="sample::it"><testcase name="ok"/></testsuite></testsuites>"#;
    let run = test_recipe_with(
        "t2",
        &["sample"],
        &[
            ("GOODFETCH_EVIDENCE_DIR", ev_path.to_str().unwrap()),
            ("GOODFETCH_EVIDENCE_STEP", "t2-suite"),
            ("GOODFETCH_EVIDENCE_CHUNK", "chunk-1"),
            ("GOODFETCH_TEST_STANDIN_EXIT", "0"),
            (
                "GOODFETCH_TEST_STANDIN_JUNIT_PATH",
                "target/nextest/t2/junit.xml",
            ),
            ("GOODFETCH_TEST_STANDIN_JUNIT_BODY", junit),
            ("GOODFETCH_TEST_STANDIN_DOCTEST_PASS", "1"),
        ],
    );
    assert_eq!(run.code, Some(0), "{}", run.output);
    let manifest_raw = std::fs::read_to_string(ev_path.join("manifest.json"))
        .expect("just test must write manifest.json into GOODFETCH_EVIDENCE_DIR");
    let manifest: serde_json::Value = serde_json::from_str(&manifest_raw).unwrap();
    assert_eq!(manifest["schema_version"], 1);
    assert_eq!(manifest["step"], "t2-suite");
    assert_eq!(manifest["chunk"], "chunk-1");
    assert_eq!(manifest["exit_status"], 0);
    assert!(ev_path.join("nextest.xml").is_file());
    assert!(
        manifest["runners"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["runner"] == "nextest"
                && r["junit_paths"] == serde_json::json!(["nextest.xml"])),
        "{manifest}"
    );
}

#[test]
fn test_recipe_logs_canonical_64bit_and_reduced_vitest_order_seeds() {
    let run = test_recipe_with(
        "quick",
        &["sample"],
        &[("GOODFETCH_ORDER_SEED", "18446744073709551615")],
    );
    assert!(
        run.output
            .contains("Test order seed: 18446744073709551615 (Vitest seed: 9007199254740991;"),
        "expected both canonical 64-bit seed and reduced Vitest seed in output:\n{}",
        run.output
    );
}

#[test]
fn dual_manifest_dispatch_honors_runner_prefixes_and_bare_folder_runs_both() {
    for folder in ["adapters/collie/langchain", "adapters/foxhound/langchain"] {
        let py_token = format!("pytest:{folder}");
        let ts_token = format!("ts:{folder}");
        let ts_arg = format!("{folder}/");

        let py_only = test_recipe_with("quick", &[&py_token], &[]);
        assert_eq!(py_only.code, Some(0), "{folder}: {}", py_only.output);
        assert!(
            py_only.pnpm_calls.is_empty(),
            "{folder}: pytest: prefix must not invoke pnpm: {:?}",
            py_only.pnpm_calls
        );
        assert!(
            py_only.uv_calls.iter().any(|call| call.contains(folder)),
            "{folder}: pytest: prefix must invoke uv on the folder: {:?}",
            py_only.uv_calls
        );

        // Planted Python-only break must fail non-zero without invoking pnpm.
        let py_break = test_recipe_with(
            "quick",
            &[&py_token],
            &[("GOODFETCH_TEST_STANDIN_UV_EXIT", "1")],
        );
        assert_ne!(
            py_break.code,
            Some(0),
            "{folder}: planted Python break must return non-zero: {}",
            py_break.output
        );
        assert!(py_break.pnpm_calls.is_empty(), "{:?}", py_break.pnpm_calls);

        let ts_only = test_recipe_with("quick", &[&ts_token], &[]);
        assert_eq!(ts_only.code, Some(0), "{folder}: {}", ts_only.output);
        assert!(
            ts_only.uv_calls.is_empty(),
            "{folder}: ts: prefix must not invoke uv: {:?}",
            ts_only.uv_calls
        );
        assert!(
            ts_only.pnpm_calls.iter().any(|call| call.contains(&ts_arg)),
            "{folder}: ts: prefix must invoke pnpm on the folder: {:?}",
            ts_only.pnpm_calls
        );

        // Planted TypeScript-only break must fail non-zero without invoking uv.
        let ts_break = test_recipe_with(
            "quick",
            &[&ts_token],
            &[("GOODFETCH_TEST_STANDIN_PNPM_EXIT", "1")],
        );
        assert_ne!(
            ts_break.code,
            Some(0),
            "{folder}: planted TypeScript break must return non-zero: {}",
            ts_break.output
        );
        assert!(ts_break.uv_calls.is_empty(), "{:?}", ts_break.uv_calls);

        let bare = test_recipe_with("quick", &[folder], &[]);
        assert_eq!(bare.code, Some(0), "{folder}: {}", bare.output);
        assert!(
            bare.pnpm_calls.iter().any(|call| call.contains(&ts_arg)),
            "{folder}: bare dual-manifest folder must invoke pnpm: {:?}",
            bare.pnpm_calls
        );
        assert!(
            bare.uv_calls.iter().any(|call| call.contains(folder)),
            "{folder}: bare dual-manifest folder must also invoke uv instead of dropping Python: {:?}",
            bare.uv_calls
        );
    }
}

#[test]
fn cargo_insta_separates_unreferenced_snapshot_from_nextest_failure() {
    let ev_dir = tempfile::tempdir().unwrap();
    let ev_path = ev_dir.path().join("001-t2-unreferenced");
    let passing_junit = r#"<testsuites><testsuite name="sample::it"><testcase name="ok"/></testsuite></testsuites>"#;
    let run = test_recipe_with(
        "t2",
        &["sample"],
        &[
            ("GOODFETCH_EVIDENCE_DIR", ev_path.to_str().unwrap()),
            ("GOODFETCH_EVIDENCE_STEP", "t2-suite"),
            ("GOODFETCH_TEST_STANDIN_NEXTEST_EXIT", "0"),
            ("GOODFETCH_TEST_STANDIN_EXIT", "1"),
            (
                "GOODFETCH_TEST_STANDIN_JUNIT_PATH",
                "target/nextest/t2/junit.xml",
            ),
            ("GOODFETCH_TEST_STANDIN_JUNIT_BODY", passing_junit),
            ("GOODFETCH_TEST_STANDIN_DOCTEST_PASS", "1"),
        ],
    );

    assert_eq!(run.code, Some(1), "{}", run.output);
    assert_eq!(
        run.non_junit_failure.as_deref(),
        Some("insta-unreferenced:1"),
        "{}",
        run.output
    );
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(ev_path.join("manifest.json")).unwrap())
            .unwrap();
    let runners = manifest["runners"].as_array().unwrap();
    assert!(
        runners
            .iter()
            .any(|r| r["runner"] == "nextest" && r["exit_status"] == 0),
        "{manifest}"
    );
    assert!(
        runners
            .iter()
            .any(|r| r["runner"] == "insta" && r["exit_status"] == 1),
        "{manifest}"
    );
}

#[test]
fn standalone_small_subset_retains_package_scoped_invocation() {
    let run = test_recipe_with(
        "t2",
        &["crate-a", "crate-b"],
        &[("GOODFETCH_TEST_STANDIN_DOCTEST_PASS", "1")],
    );

    assert_eq!(run.code, Some(0), "{}", run.output);
    assert!(
        run.calls
            .iter()
            .any(|c| c.starts_with("insta test -p crate-a -p crate-b ")),
        "standalone <=8 crate run must retain package-scoped -p invocation: {:?}",
        run.calls
    );
}

#[test]
fn cargo_insta_separates_snapshot_mismatch_from_nextest_failure() {
    let ev_dir = tempfile::tempdir().unwrap();
    let ev_path = ev_dir.path().join("002-t2-snapshot");
    let failing_junit = r#"<testsuites><testsuite name="sample::it"><testcase name="snap"><failure message="snapshot assertion for 'demo' failed in line 42">snapshot assertion for 'demo' failed in line 42</failure></testcase></testsuite></testsuites>"#;
    let run = test_recipe_with(
        "t2",
        &["sample"],
        &[
            ("GOODFETCH_EVIDENCE_DIR", ev_path.to_str().unwrap()),
            ("GOODFETCH_EVIDENCE_STEP", "t2-suite"),
            ("GOODFETCH_TEST_STANDIN_NEXTEST_EXIT", "100"),
            ("GOODFETCH_TEST_STANDIN_EXIT", "1"),
            (
                "GOODFETCH_TEST_STANDIN_JUNIT_PATH",
                "target/nextest/t2/junit.xml",
            ),
            ("GOODFETCH_TEST_STANDIN_JUNIT_BODY", failing_junit),
            ("GOODFETCH_TEST_STANDIN_DOCTEST_PASS", "1"),
        ],
    );

    assert_eq!(run.code, Some(100), "{}", run.output);
    assert_eq!(
        run.non_junit_failure.as_deref(),
        Some("insta-snapshot:1"),
        "{}",
        run.output
    );
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(ev_path.join("manifest.json")).unwrap())
            .unwrap();
    let runners = manifest["runners"].as_array().unwrap();
    assert!(
        runners
            .iter()
            .any(|r| r["runner"] == "nextest" && r["exit_status"] == 100),
        "{manifest}"
    );
    assert!(
        runners
            .iter()
            .any(|r| r["runner"] == "insta" && r["exit_status"] == 1),
        "{manifest}"
    );
}

#[test]
fn cargo_insta_pure_nextest_test_failure_records_exit_100_without_insta_error() {
    let ev_dir = tempfile::tempdir().unwrap();
    let ev_path = ev_dir.path().join("003-t2-nextest-100");
    let failing_junit = r#"<testsuites><testsuite name="sample::it"><testcase name="known"><failure message="boom"/></testcase></testsuite></testsuites>"#;
    let run = test_recipe_with(
        "t2",
        &["sample"],
        &[
            ("GOODFETCH_EVIDENCE_DIR", ev_path.to_str().unwrap()),
            ("GOODFETCH_EVIDENCE_STEP", "t2-suite"),
            ("GOODFETCH_TEST_STANDIN_NEXTEST_EXIT", "100"),
            ("GOODFETCH_TEST_STANDIN_EXIT", "1"),
            (
                "GOODFETCH_TEST_STANDIN_JUNIT_PATH",
                "target/nextest/t2/junit.xml",
            ),
            ("GOODFETCH_TEST_STANDIN_JUNIT_BODY", failing_junit),
            ("GOODFETCH_TEST_STANDIN_DOCTEST_PASS", "1"),
        ],
    );

    assert_eq!(run.code, Some(100), "{}", run.output);
    assert_eq!(run.non_junit_failure, None, "{}", run.output);
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(ev_path.join("manifest.json")).unwrap())
            .unwrap();
    let runners = manifest["runners"].as_array().unwrap();
    assert!(
        runners
            .iter()
            .any(|r| r["runner"] == "nextest" && r["exit_status"] == 100),
        "{manifest}"
    );
    assert!(
        !runners.iter().any(|r| r["runner"] == "insta"),
        "{manifest}"
    );
}

#[test]
fn insta_nextest_wrapper_prepends_nextest_subcommand_and_records_raw_exit_codes() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let wrapper = repository.join("ci/insta-nextest-wrapper.sh");
    let dir = tempfile::tempdir().unwrap();
    let probe = dir.path().join("probe-cargo");
    let argv_log = dir.path().join("argv.log");
    write_executable(
        &probe,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >\"{}\"\nexit \"${{PROBE_EXIT:-0}}\"\n",
            argv_log.display()
        ),
    );

    for (env_var, expected_code) in [
        ("CARGO", 0),
        ("CARGO", 100),
        ("CARGO", 101),
        ("GOODFETCH_REAL_CARGO_NEXTEST", 100),
    ] {
        let exit_file = dir.path().join(format!("exit-{env_var}-{expected_code}"));
        let mut command = std::process::Command::new(&wrapper);
        command
            .args([
                "run",
                "--package",
                "goodfetch-counted-work",
                "--profile",
                "quick",
            ])
            .env_remove("CARGO")
            .env_remove("GOODFETCH_REAL_CARGO_NEXTEST")
            .env_remove("GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE")
            .env(env_var, &probe)
            .env("PROBE_EXIT", expected_code.to_string())
            .env("GOODFETCH_NEXTEST_EXIT_FILE", &exit_file);
        let output = command.output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(expected_code),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let recorded = std::fs::read_to_string(&exit_file).unwrap();
        assert_eq!(recorded.trim(), expected_code.to_string());
        let recorded_argv = std::fs::read_to_string(&argv_log).unwrap();
        assert_eq!(
            recorded_argv.trim(),
            "nextest run --package goodfetch-counted-work --profile quick",
            "wrapper must pass `nextest` as the first subcommand when invoked via {env_var}"
        );
    }
}

/// Active inventory (`E6`, #4308): planned gate runs (`GOODFETCH_EVIDENCE_DIR`
/// set) disable silent empty-pass loopholes across Vitest, Playwright, and
/// pytest (exit 5 fails closed and writes `pytest-no-tests:5` instead of
/// rewriting exit 5 to 0).
#[test]
fn planned_gate_runs_disable_silent_empty_pass_loopholes_across_non_rust_runners() {
    let ev_dir = tempfile::tempdir().unwrap();
    let ev_str = ev_dir.path().to_str().unwrap();
    let run = test_recipe_with(
        "t2",
        &["--shuffled-all", "--non-rust-only"],
        &[
            ("GOODFETCH_EVIDENCE_DIR", ev_str),
            ("GOODFETCH_EVIDENCE_STEP", "t2-suite"),
            ("GOODFETCH_TEST_KEEP_GOING", "1"),
            ("GOODFETCH_TEST_STANDIN_UV_EXIT", "5"),
        ],
    );

    assert_eq!(
        run.code,
        Some(5),
        "pytest exit 5 must fail closed in planned gate runs:\n{}",
        run.output
    );
    assert!(
        run.pnpm_calls
            .iter()
            .any(|call| call.contains("vitest run") && call.contains("--passWithNoTests=false")),
        "planned Vitest run must pass --passWithNoTests=false: {:?}",
        run.pnpm_calls
    );
    assert!(
        run.pnpm_calls
            .iter()
            .any(|call| call.contains("playwright test") && !call.contains("--pass-with-no-tests")),
        "planned Playwright run must omit --pass-with-no-tests: {:?}",
        run.pnpm_calls
    );
    assert!(
        run.non_junit_failure
            .as_deref()
            .is_some_and(|text| text.contains("pytest-no-tests:5")),
        "pytest exit 5 must record a non-JUnit/inventory failure: {:?}",
        run.non_junit_failure
    );
    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(ev_dir.path().join("manifest.json")).unwrap(),
    )
    .unwrap();
    assert!(
        manifest["non_test_failures"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v == "pytest-no-tests:5")),
        "manifest must record pytest-no-tests:5: {manifest}"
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

const FETCH_ASSET_SCRIPTS: [&str; 20] = [
    "ci/lightpanda-fetch.sh",
    "ci/chrome-for-testing-fetch.sh",
    "ci/claude-code-fetch.sh",
    "ci/local-models-fetch.sh",
    "ci/toxiproxy-fetch.sh",
    "ci/lychee-fetch.sh",
    "ci/alpine/fetch.sh",
    "ci/integrations/fetch.sh",
    "ci/source-build/fetch.sh",
    "ci/valkey/fetch.sh",
    "ci/object-storage/fetch.sh",
    "ci/rustfs/fetch.sh",
    "ci/fake-gcs/fetch.sh",
    "ci/azurite/fetch.sh",
    "ci/postgres/fetch.sh",
    "ci/mariadb/fetch.sh",
    "ci/sftp/fetch.sh",
    "ci/ftp/fetch.sh",
    "ci/registry/fetch.sh",
    "ci/pypiserver/fetch.sh",
];

const FETCH_ASSET_PINS: [&str; 20] = [
    "crates/foxhound/goodfetch-fetch-tier/src/light_browser/pins.json",
    "crates/goodfetch-collie/src/pins.json",
    "test-support/claude-code/pins.toml",
    "test-support/local-models/pins.toml",
    "test-support/toxiproxy/pins.toml",
    "test-support/lychee/pins.toml",
    "ci/alpine/image.toml",
    "ci/integrations/images.toml",
    "ci/source-build/Containerfile",
    "ci/valkey/image.toml",
    "ci/object-storage/images.toml",
    "ci/rustfs/image.toml",
    "ci/fake-gcs/image.toml",
    "ci/azurite/image.toml",
    "ci/postgres/image.toml",
    "ci/mariadb/image.toml",
    "ci/sftp/image.toml",
    "ci/ftp/image.toml",
    "ci/registry/image.toml",
    "ci/pypiserver/image.toml",
];

fn setup_fetch_assets_fixture() -> tempfile::TempDir {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits directly under the workspace root");
    let fixture = tempfile::tempdir().expect("creating fetch-assets fixture dir");
    let root = fixture.path();

    for rel in ["ci/fetch-assets.sh", "ci/container.sh"] {
        let src = std::fs::read_to_string(repo_root.join(rel)).expect("reading ci script");
        write_executable(&root.join(rel), &src);
    }
    for script in FETCH_ASSET_SCRIPTS {
        let body = format!(
            "#!/usr/bin/env bash\nset -euo pipefail\necho \"{script}\" >> \"${{TEST_RUN_LOG}}\"\nif [[ \"${{TEST_FAIL_SCRIPT:-}}\" == \"{script}\" ]]; then\n  echo \"boom from {script}\" >&2\n  exit 42\nfi\n"
        );
        write_executable(&root.join(script), &body);
    }
    for pin in FETCH_ASSET_PINS {
        let path = root.join(pin);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("pin = \"{pin}\"\n")).unwrap();
    }
    fixture
}

#[test]
fn fetch_assets_stamps_skips_on_hit_invalidates_on_change_and_skips_stamp_on_failure() {
    let fixture = setup_fetch_assets_fixture();
    let root = fixture.path();
    let fetch_assets_dst = root.join("ci/fetch-assets.sh");
    let stamp_dir = root.join("stamps");
    let stamp_file = stamp_dir.join("fetch-assets.stamp");
    let run_log = root.join("runs.log");

    let run_fetch = |extra_env: &[(&str, &str)]| {
        std::fs::write(&run_log, "").unwrap();
        let mut cmd = std::process::Command::new(&fetch_assets_dst);
        cmd.current_dir(root)
            .env("GOODFETCH_FETCH_STAMP_DIR", &stamp_dir)
            .env("GOODFETCH_FETCH_JOBS", "4")
            .env("TEST_RUN_LOG", &run_log)
            .env_remove("GOODFETCH_FETCH_FORCE")
            .env_remove("GOODFETCH_FETCH_LOCAL_MODELS")
            .env_remove("TEST_FAIL_SCRIPT");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("running ci/fetch-assets.sh")
    };
    let read_runs = || -> Vec<String> {
        std::fs::read_to_string(&run_log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    };

    // 1. Cold run executes all 20 scripts and writes the stamp.
    let cold = run_fetch(&[]);
    assert!(
        cold.status.success(),
        "cold run failed:\n{}",
        String::from_utf8_lossy(&cold.stderr)
    );
    assert_eq!(read_runs().len(), 20);
    assert!(stamp_file.is_file());

    // 2. Second run hits the stamp and executes zero scripts.
    let hit = run_fetch(&[]);
    assert!(hit.status.success());
    assert_eq!(read_runs(), Vec::<String>::new());

    // 3. GOODFETCH_FETCH_FORCE=1 bypasses the stamp.
    let forced = run_fetch(&[("GOODFETCH_FETCH_FORCE", "1")]);
    assert!(forced.status.success());
    assert_eq!(read_runs().len(), 20);

    // 4. Editing a pin file invalidates the stamp.
    std::fs::write(root.join("ci/valkey/image.toml"), "pin = \"updated\"\n").unwrap();
    let pin_miss = run_fetch(&[]);
    assert!(pin_miss.status.success());
    assert_eq!(read_runs().len(), 20);

    // 5. Editing a fetch script invalidates the stamp.
    let lychee_path = root.join("ci/lychee-fetch.sh");
    let mut lychee_text = std::fs::read_to_string(&lychee_path).unwrap();
    lychee_text.push_str("# bumped\n");
    write_executable(&lychee_path, &lychee_text);
    let script_miss = run_fetch(&[]);
    assert!(script_miss.status.success());
    assert_eq!(read_runs().len(), 20);

    // 6. Changing a GOODFETCH_FETCH_* env var invalidates the stamp.
    let env_miss = run_fetch(&[("GOODFETCH_FETCH_LOCAL_MODELS", "yes")]);
    assert!(env_miss.status.success());
    assert_eq!(read_runs().len(), 20);

    // 7. Failure propagates cleanly and does NOT write the stamp.
    std::fs::remove_file(&stamp_file).unwrap();
    let failed = run_fetch(&[("TEST_FAIL_SCRIPT", "ci/postgres/fetch.sh")]);
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("ci/postgres/fetch.sh")
            && stderr.contains("boom from ci/postgres/fetch.sh"),
        "failure stderr must surface failing script and its log:\n{stderr}"
    );
    assert!(!stamp_file.exists());
}

#[test]
fn resume_filter_wrappers_combine_existing_filters_in_a_single_e_flag() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let probe = dir.path().join("probe-nextest");
    let argv_log = dir.path().join("argv.log");
    write_executable(
        &probe,
        &format!(
            "#!/bin/sh\n: >\"{log}\"\nfor arg in \"$@\"; do printf '%s\\n' \"$arg\" >>\"{log}\"; done\n",
            log = argv_log.display()
        ),
    );
    let resume_file = dir.path().join("resume.filter");
    std::fs::write(
        &resume_file,
        "binary_id(=crate-a::unit) & test(=flaky_a)\nbinary_id(=crate-a::unit) & test(=flaky_b)\n",
    )
    .unwrap();

    // 1. ci/quick-nextest.sh combines GOODFETCH_QUICK_PACKAGES + existing -E + resume filter in one -E.
    let quick_out = std::process::Command::new(repository.join("ci/quick-nextest.sh"))
        .args(["run", "-E", "test(/unit/)", "--profile", "quick"])
        .env("GOODFETCH_REAL_CARGO_NEXTEST", &probe)
        .env("GOODFETCH_QUICK_PACKAGES", "crate-a crate-b")
        .env("GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE", &resume_file)
        .env_remove("GOODFETCH_NEXTEST_EXIT_FILE")
        .output()
        .unwrap();
    assert!(
        quick_out.status.success(),
        "quick-nextest.sh failed: {}",
        String::from_utf8_lossy(&quick_out.stderr)
    );
    let quick_args: Vec<String> = std::fs::read_to_string(&argv_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let e_indices: Vec<usize> = quick_args
        .iter()
        .enumerate()
        .filter_map(|(i, a)| (a == "-E" || a == "--filterset").then_some(i))
        .collect();
    assert_eq!(
        e_indices.len(),
        1,
        "quick-nextest.sh must emit exactly one -E flag (never OR two -E flags): {quick_args:?}"
    );
    let expr = &quick_args[e_indices[0] + 1];
    assert!(
        expr.contains("package(=crate-a)")
            && expr.contains("test(/unit/)")
            && expr.contains("test(=flaky_a)")
            && expr.contains(" & "),
        "quick-nextest.sh must intersect package, existing -E, and resume filter with &: {expr}"
    );

    // 2. ci/insta-nextest-wrapper.sh combines --filterset=... + resume filter in one -E.
    let insta_out = std::process::Command::new(repository.join("ci/insta-nextest-wrapper.sh"))
        .args(["run", "--filterset=test(/unit/)", "--profile", "ci"])
        .env("GOODFETCH_REAL_CARGO_NEXTEST", &probe)
        .env("GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE", &resume_file)
        .env_remove("GOODFETCH_NEXTEST_EXIT_FILE")
        .output()
        .unwrap();
    assert!(
        insta_out.status.success(),
        "insta-nextest-wrapper.sh failed: {}",
        String::from_utf8_lossy(&insta_out.stderr)
    );
    let insta_args: Vec<String> = std::fs::read_to_string(&argv_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let insta_e_indices: Vec<usize> = insta_args
        .iter()
        .enumerate()
        .filter_map(|(i, a)| {
            (a == "-E" || a == "--filterset" || a.starts_with("--filterset=")).then_some(i)
        })
        .collect();
    assert_eq!(
        insta_e_indices.len(),
        1,
        "insta-nextest-wrapper.sh must emit exactly one -E flag: {insta_args:?}"
    );
    let insta_expr = &insta_args[insta_e_indices[0] + 1];
    assert!(
        insta_expr.contains("test(/unit/)")
            && insta_expr.contains("test(=flaky_a)")
            && insta_expr.contains(" & "),
        "insta-nextest-wrapper.sh must intersect existing filterset and resume filter with &: {insta_expr}"
    );
}

#[test]
fn prebuilt_nextest_metadata_and_unreferenced_snapshots_normalize_resume_paths() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let workspace = create_fixture_workspace(&repository);
    let stand_in = workspace.path().join("stand-in");
    let _logs = write_standin_tools(&stand_in);

    // 1. Prebuilt-metadata path (#282 seam): single -E combining pkg_filter & resume filter.
    let meta_dir = workspace.path().join("target/prebuilt-meta");
    std::fs::create_dir_all(&meta_dir).unwrap();
    let bin_meta = meta_dir.join("binaries-metadata.json");
    let cargo_meta = meta_dir.join("cargo-metadata.json");
    std::fs::write(&bin_meta, "{}\n").unwrap();
    std::fs::write(&cargo_meta, "{}\n").unwrap();
    let nextest_probe = stand_in.join("probe-real-nextest");
    let nextest_argv_log = workspace.path().join("target/prebuilt-nextest.argv");
    write_executable(
        &nextest_probe,
        &format!(
            "#!/bin/sh\n: >\"{log}\"\nfor arg in \"$@\"; do printf '%s\\n' \"$arg\" >>\"{log}\"; done\n",
            log = nextest_argv_log.display()
        ),
    );
    let resume_nextest = workspace.path().join("target/resume-nextest.filter");
    std::fs::write(
        &resume_nextest,
        "binary_id(=goodfetch-collie::unit) & test(=flaky)\n",
    )
    .unwrap();

    let mut prebuilt_cmd = workspace.just(&stand_in);
    prebuilt_cmd
        .args(["test", "t2", "goodfetch-collie"])
        .env("GOODFETCH_TEST_SKIP_DOCTESTS", "1")
        .env("GOODFETCH_REAL_CARGO_NEXTEST", &nextest_probe)
        .env(
            "GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA",
            &bin_meta,
        )
        .env("GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA", &cargo_meta)
        .env("GOODFETCH_GATE_RUNTIME_NEXTEST_LISTING_PROFILE", "t2")
        .env("GOODFETCH_GATE_RUNTIME_RESUME_FILTER_FILE", &resume_nextest);
    let prebuilt_out = prebuilt_cmd.output().unwrap();
    assert!(
        prebuilt_out.status.success(),
        "prebuilt metadata path failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&prebuilt_out.stdout),
        String::from_utf8_lossy(&prebuilt_out.stderr)
    );
    let prebuilt_args: Vec<String> = std::fs::read_to_string(&nextest_argv_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let prebuilt_e: Vec<usize> = prebuilt_args
        .iter()
        .enumerate()
        .filter_map(|(i, a)| (a == "-E" || a == "--filterset").then_some(i))
        .collect();
    assert_eq!(
        prebuilt_e.len(),
        1,
        "prebuilt-metadata path must emit exactly one -E flag: {prebuilt_args:?}"
    );
    let prebuilt_expr = &prebuilt_args[prebuilt_e[0] + 1];
    assert!(
        prebuilt_expr.contains("package(=goodfetch-collie)")
            && prebuilt_expr.contains("test(=flaky)")
            && prebuilt_expr.contains(" & "),
        "prebuilt-metadata -E must intersect pkg_filter and resume filter with &: {prebuilt_expr}"
    );
}

#[test]
fn unreferenced_snapshots_strips_pwd_prefix_to_match_repo_relative_refs() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let workspace = create_fixture_workspace(&repository);
    let stand_in = workspace.path().join("stand-in");
    let _logs = write_standin_tools(&stand_in);
    let meta_dir = workspace.path().join("target/prebuilt-meta");
    std::fs::create_dir_all(&meta_dir).unwrap();
    let cargo_meta = meta_dir.join("cargo-metadata.json");
    let snap_dir = workspace.path().join("crates/goodfetch-collie/snapshots");
    std::fs::create_dir_all(&snap_dir).unwrap();
    std::fs::write(snap_dir.join("abs.snap"), "---\n---\nok\n").unwrap();
    std::fs::write(snap_dir.join("rel.snap"), "---\n---\nok\n").unwrap();
    let refs_dir = workspace.path().join("target/test-refs");
    std::fs::create_dir_all(&refs_dir).unwrap();
    let ws_canon = workspace.path().canonicalize().unwrap();
    std::fs::write(
        refs_dir.join("chunk.txt"),
        format!(
            "{}/crates/goodfetch-collie/snapshots/abs.snap\ncrates/goodfetch-collie/snapshots/rel.snap\n",
            ws_canon.display()
        ),
    )
    .unwrap();
    std::fs::write(
        &cargo_meta,
        format!(
            r#"{{"packages":[{{"name":"goodfetch-collie","manifest_path":"{}/crates/goodfetch-collie/Cargo.toml"}}]}}"#,
            ws_canon.display()
        ),
    )
    .unwrap();
    let mut unref_cmd = workspace.just(&stand_in);
    unref_cmd
        .args([
            "_test-unreferenced-snapshots",
            "",
            refs_dir.to_str().unwrap(),
            "goodfetch-collie",
        ])
        .env("GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA", &cargo_meta);
    let unref_out = unref_cmd.output().unwrap();
    assert!(
        unref_out.status.success(),
        "_test-unreferenced-snapshots must normalize $PWD/ prefixes:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&unref_out.stdout),
        String::from_utf8_lossy(&unref_out.stderr)
    );
}

fn write_resume_arg_file(target: &Path, name: &str, contents: &str) -> std::path::PathBuf {
    let path = target.join(name);
    std::fs::write(&path, contents).unwrap();
    path
}

#[test]
fn non_rust_and_rustdoc_resume_args_files_wire_through_test_recipe() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let workspace = create_fixture_workspace(&repository);
    let stand_in = workspace.path().join("stand-in");
    std::fs::create_dir_all(&stand_in).unwrap();
    let target = workspace.path().join("target");
    std::fs::create_dir_all(&target).unwrap();

    let vitest_args = write_resume_arg_file(
        &target,
        "vitest.resume",
        "sdks/typescript/collie/src/foo.test.ts:12\n",
    );
    let playwright_args = write_resume_arg_file(&target, "pw.resume", "--grep\n^(?:smoke)$\n");
    let pytest_args = write_resume_arg_file(
        &target,
        "pytest.resume",
        "sdks/python/collie/tests/test_unit.py::test_flaky\n",
    );
    let rustdoc_args = write_resume_arg_file(
        &target,
        "rustdoc.resume",
        "--exact\nsrc/lib.rs - ok (line 1)\n",
    );

    let vitest_run = test_recipe_with(
        "t2",
        &["--vitest-only", "sdks/typescript/collie"],
        &[
            (
                "GOODFETCH_GATE_RUNTIME_VITEST_ARGS_FILE",
                vitest_args.to_str().unwrap(),
            ),
            ("GOODFETCH_GATE_RUNTIME_VITEST_OMIT_QUARANTINE", "1"),
        ],
    );
    assert_eq!(vitest_run.code, Some(0), "{}", vitest_run.output);
    assert!(
        vitest_run
            .pnpm_calls
            .iter()
            .any(|c| c.contains("sdks/typescript/collie/src/foo.test.ts:12")),
        "expected vitest resume args in pnpm calls: {:?}",
        vitest_run.pnpm_calls
    );

    let playwright_run = test_recipe_with(
        "t2",
        &["--playwright-only", "sdks/typescript/collie"],
        &[(
            "GOODFETCH_GATE_RUNTIME_PLAYWRIGHT_ARGS_FILE",
            playwright_args.to_str().unwrap(),
        )],
    );
    assert_eq!(playwright_run.code, Some(0), "{}", playwright_run.output);
    let pw_ok = playwright_run.pnpm_calls.iter().any(|c| {
        c.contains("playwright test")
            && c.contains("--grep ^(?:smoke)$")
            && c.contains("sdks/typescript/collie")
    });
    assert!(
        pw_ok,
        "expected playwright resume args + package target: {:?}",
        playwright_run.pnpm_calls
    );

    let pytest_run = test_recipe_with(
        "t2",
        &["--pytest-only", "sdks/python/collie"],
        &[(
            "GOODFETCH_GATE_RUNTIME_PYTEST_ARGS_FILE",
            pytest_args.to_str().unwrap(),
        )],
    );
    assert_eq!(pytest_run.code, Some(0), "{}", pytest_run.output);
    assert!(
        pytest_run
            .uv_calls
            .iter()
            .any(|c| c.contains("test_unit.py::test_flaky")),
        "expected pytest resume args in uv calls: {:?}",
        pytest_run.uv_calls
    );

    assert_rustdoc_resume_args_wire(&workspace, &stand_in, &rustdoc_args);
}

fn assert_rustdoc_resume_args_wire(workspace: &Workspace, stand_in: &Path, rustdoc_args: &Path) {
    let doc_cargo_log = workspace.path().join("target/doc-cargo.log");
    write_executable(
        &stand_in.join("cargo"),
        &format!(
            "#!/bin/sh\necho \"$*\" >>\"{log}\"\nif [ \"$1\" = \"metadata\" ]; then\n  echo '{{\"packages\":[{{\"name\":\"goodfetch-collie\",\"targets\":[{{\"kind\":[\"lib\"],\"name\":\"goodfetch_collie\"}}]}}]}}'\nfi\nexit 0\n",
            log = doc_cargo_log.display()
        ),
    );
    let mut doc_cmd = workspace.just(stand_in);
    doc_cmd.args(["_test-doctests", "goodfetch-collie"]).env(
        "GOODFETCH_GATE_RUNTIME_RUSTDOC_ARGS_FILE",
        rustdoc_args.to_str().unwrap(),
    );
    let doc_out = doc_cmd.output().unwrap();
    assert!(
        doc_out.status.success(),
        "_test-doctests resume failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&doc_out.stdout),
        String::from_utf8_lossy(&doc_out.stderr)
    );
    let doc_calls = std::fs::read_to_string(&doc_cargo_log).unwrap_or_default();
    assert!(
        doc_calls.contains("-- --exact src/lib.rs - ok (line 1)"),
        "expected rustdoc resume args forwarded after --: {doc_calls}"
    );
}

/// `just docs-site-build` skips redundant `docs-samples extract` ONLY when
/// both `GOODFETCH_DOCS_SAMPLES_EXTRACTED=1` is set AND
/// `target/docs-samples/manifest.json` exists (`R-7`, `#4529`). Standalone
/// local invocations and `gate=docs` (without the marker) or runs with a
/// missing manifest still run `docs-samples extract` before `docs-samples check`.
#[test]
fn docs_site_build_skips_extract_only_when_marker_and_manifest_are_present() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();

    for (case_name, marker, seed_manifest, expect_extract) in [
        ("standalone_no_manifest", None, false, true),
        ("standalone_warm_manifest", None, true, true),
        ("marker_without_manifest", Some("1"), false, true),
        ("marker_with_manifest", Some("1"), true, false),
    ] {
        let workspace = create_fixture_workspace(&repository);
        let stand_in = workspace.path().join("stand-in");
        std::fs::create_dir_all(&stand_in).unwrap();

        let pnpm_log = stand_in.join("pnpm-calls.log");
        write_executable(
            &stand_in.join("pnpm"),
            &format!(
                "#!/bin/sh\necho \"$*\" >>\"{}\"\nexit 0\n",
                pnpm_log.display()
            ),
        );

        let xtask_log = stand_in.join("xtask-calls.log");
        let stub_xtask = stand_in.join("stub-xtask");
        write_executable(
            &stub_xtask,
            &format!(
                "#!/bin/sh\necho \"$*\" >>\"{}\"\nexit 0\n",
                xtask_log.display()
            ),
        );

        if seed_manifest {
            let manifest = workspace.path().join("target/docs-samples/manifest.json");
            std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
            std::fs::write(&manifest, "{\"samples\":[]}\n").unwrap();
        }

        let mut cmd = workspace.just(&stand_in);
        cmd.arg(format!("xtask_bin={}", stub_xtask.display()))
            .arg("docs-site-build")
            .env_remove("GOODFETCH_DOCS_SAMPLES_EXTRACTED");
        if let Some(val) = marker {
            cmd.env("GOODFETCH_DOCS_SAMPLES_EXTRACTED", val);
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{case_name}: just docs-site-build failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let pnpm_calls = std::fs::read_to_string(&pnpm_log).unwrap_or_default();
        assert!(
            pnpm_calls.contains("--filter @goodfetch/website run build"),
            "{case_name}: website build must always run: {pnpm_calls}"
        );

        let xtask_calls: Vec<String> = std::fs::read_to_string(&xtask_log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        let ran_extract = xtask_calls.iter().any(|c| c == "docs-samples extract");
        assert_eq!(
            ran_extract, expect_extract,
            "{case_name}: unexpected docs-samples extract behavior; calls: {xtask_calls:?}"
        );
        assert!(
            xtask_calls
                .iter()
                .any(|c| c
                    == "docs-samples check --language-check target/docs-site/language-check.json"),
            "{case_name}: docs-samples check must always run; calls: {xtask_calls:?}"
        );
    }
}
