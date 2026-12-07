//! Integration tests for `xtask flake-check` (`just flake-check`) and
//! `xtask quarantine triage` (ADR 0064; spec #4186, issue 4204).

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use rstest::rstest;
use serde_json::Value;

use crate::common::workspace::Workspace;

#[derive(Clone, Copy)]
enum JunitMode {
    /// Emit fresh matching `<testcase>` JUnit XML for pass and fail iterations.
    Matching,
    /// Emit valid empty `<testsuites tests="0" failures="0"/>` (simulates a zero-match filter / Vitest `passWithNoTests: true`).
    Empty,
    /// Write no JUnit XML file at all (simulates missing/stale JUnit output).
    Missing,
    /// Emit a passing `<testcase>` for a different test ID than the target.
    WrongTest,
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn stand_in_junit_xml(
    runner: &str,
    test_id: &str,
    mode: JunitMode,
    failed: bool,
) -> Option<String> {
    match mode {
        JunitMode::Missing => None,
        JunitMode::Empty => Some(r#"<testsuites tests="0" failures="0"/>"#.to_owned()),
        JunitMode::Matching | JunitMode::WrongTest => {
            let effective_id = match (mode, runner) {
                (JunitMode::Matching, _) => test_id,
                (JunitMode::WrongTest, "nextest") => "goodfetch-engine::it unrelated::other_test",
                (JunitMode::WrongTest, "vitest") => "other-suite > unrelated test",
                (JunitMode::WrongTest, "playwright") => "e2e/other.spec.ts › other › unrelated",
                (JunitMode::WrongTest, "pytest") => "tests/test_other.py::test_unrelated",
                (JunitMode::WrongTest, other) => panic!("unexpected runner `{other}`"),
                (JunitMode::Empty | JunitMode::Missing, _) => unreachable!(),
            };
            let failure_body = if failed {
                r#"<failure message="stand-in failure">failed</failure>"#
            } else {
                ""
            };
            let xml = match runner {
                "nextest" => {
                    let (suite, name) = effective_id
                        .split_once(' ')
                        .expect("nextest test_id has `<binary> <name>`");
                    format!(
                        r#"<testsuites tests="1"><testsuite name="{suite}"><testcase name="{name}" time="0.01">{failure_body}</testcase></testsuite></testsuites>"#,
                        suite = xml_escape(suite),
                        name = xml_escape(name),
                    )
                }
                "vitest" => format!(
                    r#"<testsuites tests="1"><testsuite name="vitest"><testcase classname="sdk.test.ts" name="{name}" time="0.01">{failure_body}</testcase></testsuite></testsuites>"#,
                    name = xml_escape(effective_id),
                ),
                "playwright" => {
                    let (class, name) = effective_id
                        .split_once(" › ")
                        .expect("playwright test_id has `<file> › <name>`");
                    format!(
                        r#"<testsuites tests="1"><testsuite name="playwright"><testcase classname="{class}" name="{name}" time="0.01">{failure_body}</testcase></testsuite></testsuites>"#,
                        class = xml_escape(class),
                        name = xml_escape(name),
                    )
                }
                "pytest" => {
                    let (file, name) = effective_id
                        .split_once("::")
                        .expect("pytest test_id has `<file>::<name>`");
                    let class = file.strip_suffix(".py").unwrap_or(file).replace('/', ".");
                    format!(
                        r#"<testsuites tests="1"><testsuite name="pytest"><testcase classname="{class}" name="{name}" time="0.01">{failure_body}</testcase></testsuite></testsuites>"#,
                        class = xml_escape(&class),
                        name = xml_escape(name),
                    )
                }
                other => panic!("unexpected runner `{other}`"),
            };
            Some(xml)
        }
    }
}

/// Writes a stand-in executable on `PATH` for `program` (`cargo`, `pnpm`, or
/// `uv`) that fails on iterations listed in `fail_iterations` and passes on
/// all others, emits JUnit XML according to `junit_mode`, and logs each
/// invocation's seeds and arguments to `log_file`.
fn install_stand_in_runner(
    bin_dir: &Path,
    program: &str,
    runner: &str,
    test_id: &str,
    fail_iterations: &[u32],
    junit_mode: JunitMode,
    log_file: &Path,
) -> PathBuf {
    std::fs::create_dir_all(bin_dir).unwrap();
    let fail_case = if fail_iterations.is_empty() {
        "__never__".to_owned()
    } else {
        fail_iterations
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join("|")
    };
    let write_xml_block = |xml: Option<String>| match xml {
        Some(body) => format!(
            "if [ -n \"$junit_path\" ]; then\n  mkdir -p \"$(dirname \"$junit_path\")\"\n  cat <<'GOODFETCH_JUNIT_EOF' >\"$junit_path\"\n{body}\nGOODFETCH_JUNIT_EOF\nfi"
        ),
        None => ":".to_owned(),
    };
    let fail_write = write_xml_block(stand_in_junit_xml(runner, test_id, junit_mode, true));
    let pass_write = write_xml_block(stand_in_junit_xml(runner, test_id, junit_mode, false));
    let script = format!(
        r#"#!/bin/sh
echo "iter=${{GOODFETCH_FLAKE_CHECK_ITERATION}}|order=${{GOODFETCH_ORDER_SEED}}|entropy=${{GOODFETCH_TEST_SEED}}|args=$*" >>"{log}"
junit_path=""
case "$0" in
  */cargo)
    junit_path="${{CARGO_TARGET_DIR:-target}}/nextest/ci/junit.xml"
    ;;
  */pnpm)
    if [ -n "${{PLAYWRIGHT_JUNIT_OUTPUT_FILE:-}}" ]; then
      junit_path="${{PLAYWRIGHT_JUNIT_OUTPUT_FILE}}"
    else
      for arg in "$@"; do
        case "$arg" in
          --outputFile.junit=*) junit_path="${{arg#--outputFile.junit=}}" ;;
        esac
      done
    fi
    ;;
  */uv)
    for arg in "$@"; do
      case "$arg" in
        --junitxml=*) junit_path="${{arg#--junitxml=}}" ;;
      esac
    done
    ;;
esac
case "${{GOODFETCH_FLAKE_CHECK_ITERATION}}" in
  {fail_case})
    {fail_write}
    exit 1
    ;;
  *)
    {pass_write}
    exit 0
    ;;
esac
"#,
        log = log_file.display()
    );
    let path = bin_dir.join(program);
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[rstest]
#[case::nextest("nextest", "goodfetch-engine::it durable::test_case", "cargo")]
#[case::vitest("vitest", "sdk > connects cleanly", "pnpm")]
#[case::playwright("playwright", "e2e/page.spec.ts › page › loads", "pnpm")]
#[case::pytest("pytest", "tests/test_client.py::test_connect", "uv")]
fn flake_check_reports_deterministic_pass_fail_and_flaky_splits_without_touching_gate_records(
    #[case] runner: &str,
    #[case] test_id: &str,
    #[case] program: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    let bin_dir = workspace.path().join("stand-in-bin");
    let log_file = workspace.path().join("runner.log");
    let gate_records = workspace.path().join("goodfetch-gate-runs");
    std::fs::create_dir_all(&gate_records).unwrap();

    let path_env = format!("{}:/usr/bin:/bin", bin_dir.display());
    let path_os = std::ffi::OsStr::new(&path_env);
    let records_os = gate_records.as_os_str();
    let cargo_bin = bin_dir.join("cargo");
    let env_for = |cargo_override: bool| -> Vec<(&str, &std::ffi::OsStr)> {
        let mut vars = vec![("PATH", path_os), ("GOODFETCH_GATE_RECORDS", records_os)];
        if cargo_override {
            vars.push(("CARGO", cargo_bin.as_os_str()));
        }
        vars
    };

    // 1. Deterministic pass (5/5 passed, 0/5 failed).
    install_stand_in_runner(
        &bin_dir,
        program,
        runner,
        test_id,
        &[],
        JunitMode::Matching,
        &log_file,
    );
    let pass = workspace.xtask_with_env(
        &[
            "flake-check",
            "--runner",
            runner,
            "--test",
            test_id,
            "--seed",
            "1000",
            "--json",
        ],
        &env_for(program == "cargo"),
    );
    assert_eq!(pass.code, 0, "{}", pass.stderr);
    let pass_json: Value = serde_json::from_str(&pass.stdout).unwrap();
    assert_eq!(pass_json["passed"], 5);
    assert_eq!(pass_json["failed"], 0);
    assert_eq!(pass_json["inconclusive"], 0);
    assert_eq!(pass_json["classification"], "deterministic-pass");
    assert_eq!(pass_json["repetitions"].as_array().unwrap().len(), 5);
    assert_eq!(pass_json["repetitions"][0]["order_seed"], 1001);
    assert_eq!(pass_json["repetitions"][4]["order_seed"], 1005);

    // 2. Flaky fixture (fails on runs 2 and 4 -> 3/5 passed, 2/5 failed).
    install_stand_in_runner(
        &bin_dir,
        program,
        runner,
        test_id,
        &[2, 4],
        JunitMode::Matching,
        &log_file,
    );
    let flaky = workspace.xtask_with_env(
        &[
            "flake-check",
            "--runner",
            runner,
            "--test",
            test_id,
            "--seed",
            "2000",
        ],
        &env_for(program == "cargo"),
    );
    assert_eq!(flaky.code, 1, "{}", flaky.stderr);
    assert!(
        flaky.stdout.contains("3/5 passed, 2/5 failed [flaky]")
            && flaky.stdout.contains("order_seed=2002")
            && flaky.stdout.contains("quarantine-triage"),
        "{}",
        flaky.stdout
    );

    // 3. Deterministic fail (0/5 passed, 5/5 failed).
    install_stand_in_runner(
        &bin_dir,
        program,
        runner,
        test_id,
        &[1, 2, 3, 4, 5],
        JunitMode::Matching,
        &log_file,
    );
    let fail = workspace.xtask_with_env(
        &[
            "flake-check",
            "--runner",
            runner,
            "--test",
            test_id,
            "--seed",
            "3000",
            "--json",
        ],
        &env_for(program == "cargo"),
    );
    assert_eq!(fail.code, 1, "{}", fail.stderr);
    let fail_json: Value = serde_json::from_str(&fail.stdout).unwrap();
    assert_eq!(fail_json["passed"], 0);
    assert_eq!(fail_json["failed"], 5);
    assert_eq!(fail_json["inconclusive"], 0);
    assert_eq!(fail_json["classification"], "deterministic-fail");

    // Verify `flake-check` never touches `goodfetch-gate-runs/`.
    let entries: Vec<_> = std::fs::read_dir(&gate_records).unwrap().collect();
    assert!(
        entries.is_empty(),
        "flake-check must never touch gate records: {entries:?}"
    );
    // Verify Playwright forwards `--shuffle=<seed>` (#4204) and nextest scopes without `--workspace` (#4509).
    let log = std::fs::read_to_string(&log_file).unwrap();
    if runner == "playwright" {
        assert!(
            log.contains("--shuffle=1001"),
            "Playwright flake-check must pass --shuffle=<order_seed>: {log}"
        );
    }
    if runner == "nextest" {
        assert!(
            log.contains("-p goodfetch-engine --test it") && !log.contains("--workspace"),
            "Nextest flake-check must scope to -p <pkg> --test <target> without --workspace: {log}"
        );
    }
}

#[rstest]
#[case::nextest("nextest", "goodfetch-engine::it durable::test_case", "cargo")]
#[case::vitest("vitest", "sdk > connects cleanly", "pnpm")]
#[case::playwright("playwright", "e2e/page.spec.ts › page › loads", "pnpm")]
#[case::pytest("pytest", "tests/test_client.py::test_connect", "uv")]
fn flake_check_classifies_exit_zero_without_matching_junit_as_inconclusive(
    #[case] runner: &str,
    #[case] test_id: &str,
    #[case] program: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    let bin_dir = workspace.path().join("stand-in-bin");
    let log_file = workspace.path().join("runner.log");

    let path_env = format!("{}:/usr/bin:/bin", bin_dir.display());
    let path_os = std::ffi::OsStr::new(&path_env);
    let cargo_bin = bin_dir.join("cargo");
    let env_for = |cargo_override: bool| -> Vec<(&str, &std::ffi::OsStr)> {
        let mut vars = vec![("PATH", path_os)];
        if cargo_override {
            vars.push(("CARGO", cargo_bin.as_os_str()));
        }
        vars
    };

    // 1. Exit 0 with empty JUnit testsuite (e.g. typo under Vitest `passWithNoTests: true`).
    install_stand_in_runner(
        &bin_dir,
        program,
        runner,
        test_id,
        &[],
        JunitMode::Empty,
        &log_file,
    );
    let empty_json_run = workspace.xtask_with_env(
        &[
            "flake-check",
            "--runner",
            runner,
            "--test",
            test_id,
            "--count",
            "2",
            "--seed",
            "4000",
            "--json",
        ],
        &env_for(program == "cargo"),
    );
    assert_eq!(
        empty_json_run.code, 1,
        "exit-0 empty JUnit must exit non-zero: stdout={} stderr={}",
        empty_json_run.stdout, empty_json_run.stderr
    );
    let empty_json: Value = serde_json::from_str(&empty_json_run.stdout).unwrap();
    assert_eq!(empty_json["classification"], "inconclusive");
    assert_eq!(empty_json["passed"], 0);
    assert_eq!(empty_json["failed"], 0);
    assert_eq!(empty_json["inconclusive"], 2);
    assert_eq!(empty_json["repetitions"][0]["outcome"], "inconclusive");
    assert_eq!(empty_json["repetitions"][0]["passed"], false);
    assert!(
        empty_json["repetitions"][0]["inconclusive_reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("0 matching test cases")),
        "expected 0-matching-cases reason in JSON: {empty_json}"
    );

    // Human-readable output reports inconclusive and never emits quarantine-triage.
    let empty_text_run = workspace.xtask_with_env(
        &[
            "flake-check",
            "--runner",
            runner,
            "--test",
            test_id,
            "--count",
            "2",
            "--seed",
            "4100",
        ],
        &env_for(program == "cargo"),
    );
    assert_eq!(empty_text_run.code, 1, "{}", empty_text_run.stderr);
    assert!(
        empty_text_run
            .stdout
            .contains("0/2 passed, 0/2 failed, 2/2 inconclusive [inconclusive]")
            && empty_text_run.stdout.contains("INCONCLUSIVE")
            && !empty_text_run.stdout.contains("deterministic-pass")
            && !empty_text_run.stdout.contains("quarantine-triage"),
        "{}",
        empty_text_run.stdout
    );

    // 2. Seed a fresh passing run first so a stale JUnit file exists on disk
    //    for nextest, then verify exit 0 with missing JUnit never falls back to
    //    exit-code pass or stale JUnit.
    install_stand_in_runner(
        &bin_dir,
        program,
        runner,
        test_id,
        &[],
        JunitMode::Matching,
        &log_file,
    );
    let seed_pass = workspace.xtask_with_env(
        &[
            "flake-check",
            "--runner",
            runner,
            "--test",
            test_id,
            "--count",
            "1",
            "--seed",
            "4150",
            "--json",
        ],
        &env_for(program == "cargo"),
    );
    assert_eq!(seed_pass.code, 0, "{}", seed_pass.stderr);

    install_stand_in_runner(
        &bin_dir,
        program,
        runner,
        test_id,
        &[],
        JunitMode::Missing,
        &log_file,
    );
    let missing_run = workspace.xtask_with_env(
        &[
            "flake-check",
            "--runner",
            runner,
            "--test",
            test_id,
            "--count",
            "2",
            "--seed",
            "4200",
            "--json",
        ],
        &env_for(program == "cargo"),
    );
    assert_eq!(missing_run.code, 1, "{}", missing_run.stderr);
    let missing_json: Value = serde_json::from_str(&missing_run.stdout).unwrap();
    assert_eq!(missing_json["classification"], "inconclusive");
    assert_eq!(missing_json["passed"], 0);
    assert_eq!(missing_json["inconclusive"], 2);

    // 3. Exit 0 when a different test executed instead of the target test.
    install_stand_in_runner(
        &bin_dir,
        program,
        runner,
        test_id,
        &[],
        JunitMode::WrongTest,
        &log_file,
    );
    let wrong_run = workspace.xtask_with_env(
        &[
            "flake-check",
            "--runner",
            runner,
            "--test",
            test_id,
            "--count",
            "2",
            "--seed",
            "4300",
            "--json",
        ],
        &env_for(program == "cargo"),
    );
    assert_eq!(wrong_run.code, 1, "{}", wrong_run.stderr);
    let wrong_json: Value = serde_json::from_str(&wrong_run.stdout).unwrap();
    assert_eq!(wrong_json["classification"], "inconclusive");
    assert_eq!(wrong_json["passed"], 0);
    assert_eq!(wrong_json["inconclusive"], 2);
}

#[test]
fn flake_check_masks_vitest_53bit_seed_and_forwards_nextest_profile_and_lazyfs_filter() {
    let workspace = Workspace::from_fixture("empty");
    let bin_dir = workspace.path().join("stand-in-bin");
    let log_file = workspace.path().join("args.log");
    let path_env = format!("{}:/usr/bin:/bin", bin_dir.display());
    let path_os = std::ffi::OsStr::new(&path_env);

    // 1. Vitest 64-bit seed is masked to 53 bits (`2^53 - 1`, matching vitest.config.ts).
    install_stand_in_runner(
        &bin_dir,
        "pnpm",
        "vitest",
        "sdk > connects cleanly",
        &[],
        JunitMode::Matching,
        &log_file,
    );
    let large_seed = (1_u64 << 60) + 41;
    let vitest = workspace.xtask_with_env(
        &[
            "flake-check",
            "--runner",
            "vitest",
            "--test",
            "sdk > connects cleanly",
            "--count",
            "1",
            "--seed",
            &large_seed.to_string(),
        ],
        &[("PATH", path_os)],
    );
    assert_eq!(vitest.code, 0, "{}", vitest.stderr);
    let log = std::fs::read_to_string(&log_file).unwrap();
    assert!(
        log.contains("--sequence.seed=42"),
        "expected 53-bit masked Vitest seed 42, got: {log}"
    );

    // 2. Nextest forwards `--cargo-profile`, adds `--ignore-default-filter` for `lazyfs::`,
    //    and scopes to `-p goodfetch-engine --test it` without `--workspace`.
    std::fs::write(&log_file, "").unwrap();
    let cargo_bin = install_stand_in_runner(
        &bin_dir,
        "cargo",
        "nextest",
        "goodfetch-engine::it lazyfs::power_cut",
        &[],
        JunitMode::Matching,
        &log_file,
    );
    let nextest = workspace.xtask_with_env(
        &[
            "flake-check",
            "--runner",
            "nextest",
            "--test",
            "goodfetch-engine::it lazyfs::power_cut",
            "--count",
            "1",
            "--cargo-profile",
            "ci-test",
        ],
        &[("PATH", path_os), ("CARGO", cargo_bin.as_os_str())],
    );
    assert_eq!(nextest.code, 0, "{}", nextest.stderr);
    let nextest_log = std::fs::read_to_string(&log_file).unwrap();
    assert!(
        nextest_log.contains("--cargo-profile ci-test")
            && nextest_log.contains("--ignore-default-filter")
            && nextest_log.contains("-p goodfetch-engine --test it")
            && !nextest_log.contains("--workspace"),
        "expected --cargo-profile, --ignore-default-filter, and scoped target without --workspace for lazyfs::, got: {nextest_log}"
    );
}

#[test]
fn quarantine_triage_emits_and_writes_valid_quarantine_toml_entry() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write("quarantine.toml", b"# Quarantine list\n");

    let printed = workspace.xtask(&[
        "quarantine",
        "triage",
        "--runner",
        "nextest",
        "--id",
        "goodfetch-engine::it durable::flaky",
        "--issue",
        "4299",
        "--date",
        "2026-11-30",
        "--evidence",
        "3/5 passed, 2/5 failed (order_seeds=2001..2005)",
    ]);
    assert_eq!(printed.code, 0, "{}", printed.stderr);
    assert!(
        printed.stdout.contains("[[test]]")
            && printed.stdout.contains("runner = \"nextest\"")
            && printed
                .stdout
                .contains("id = \"goodfetch-engine::it durable::flaky\"")
            && printed.stdout.contains("issue = 4299")
            && printed.stdout.contains("date = 2026-11-30")
            && printed.stdout.contains("# Flake evidence: 3/5 passed"),
        "{}",
        printed.stdout
    );

    // `--write` appends to `quarantine.toml` and `xtask quarantine exclude` accepts it.
    let written = workspace.xtask(&[
        "quarantine",
        "triage",
        "--runner",
        "nextest",
        "--id",
        "goodfetch-engine::it durable::flaky",
        "--issue",
        "4299",
        "--date",
        "2026-11-30",
        "--evidence",
        "3/5 passed, 2/5 failed",
        "--write",
    ]);
    assert_eq!(written.code, 0, "{}", written.stderr);
    let excluded = workspace.xtask(&["quarantine", "exclude"]);
    assert_eq!(excluded.code, 0, "{}", excluded.stderr);
    assert!(
        excluded.stdout.contains("durable::flaky"),
        "{}",
        excluded.stdout
    );

    // Duplicate `--write` is refused cleanly.
    let dup = workspace.xtask(&[
        "quarantine",
        "triage",
        "--runner",
        "nextest",
        "--id",
        "goodfetch-engine::it durable::flaky",
        "--issue",
        "4299",
        "--date",
        "2026-11-30",
        "--write",
    ]);
    assert_ne!(dup.code, 0);
}
