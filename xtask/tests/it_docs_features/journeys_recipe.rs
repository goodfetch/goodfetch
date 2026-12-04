//! `just journeys --junit <folder>`, through which a skew job (ADR 0066) reads
//! what a run's runners reported: their JUnit files, from the tree the tests
//! ran in. A stand-in `cargo` plays xtask and nextest, whose JUnit file holds
//! the tree's `version`; nextest itself runs no test.
//! Repository tooling: the module declares no Feature.
#![cfg(unix)]

use rstest::rstest;

use crate::common::workspace::{Outcome, Workspace, write_executable};

/// A workspace at `version` 2 whose tag `v1` is at 1, with the repository's
/// justfile and scripts, and a nextest that fails when `failing` is there.
fn workspace() -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    workspace.copy_justfile_and_ci();
    workspace.write(
        ".gitignore",
        b"/target/\n/stand-in/\n/failing\n/reports/\n/engine\n",
    );
    workspace.write("version", b"1\n");
    workspace.commit_all();
    workspace.git(&["tag", "v1"]);
    workspace.write("version", b"2\n");
    workspace.commit_all();
    let stand_in = workspace.path().join("stand-in");
    std::fs::create_dir_all(&stand_in).unwrap();
    let cargo = format!(
        r#"#!/bin/sh
case "$*" in
  *" journeys select "*) printf 'nextest\t-E\nnextest\ttest(chosen)\n' ;;
  *" quarantine exclude"*) echo '{{"nextest": [], "vitest": [], "playwright": [], "pytest": []}}' ;;
  "nextest run "*)
    mkdir -p target/nextest/ci
    cp version target/nextest/ci/junit.xml
    if [ -f "{failing}" ]; then exit 100; fi ;;
esac
"#,
        failing = workspace.path().join("failing").display()
    );
    write_executable(&stand_in.join("cargo"), &cargo);
    for program in ["pnpm", "uv"] {
        write_executable(&stand_in.join(program), "#!/bin/sh\nexit 0\n");
    }
    write_executable(&workspace.path().join("engine"), "#!/bin/sh\nexit 0\n");
    workspace
}

fn journeys(workspace: &Workspace, arguments: &[&str]) -> Outcome {
    let output = workspace
        .just(&workspace.path().join("stand-in"))
        .arg("journeys")
        .args(arguments)
        .env("HOME", workspace.path())
        .output()
        .unwrap();
    Outcome {
        code: output.status.code().unwrap(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

#[rstest]
#[case::this_tree(&[], "2\n")]
#[case::a_tags_tree(&["--tag", "v1", "--engine", "engine"], "1\n")]
fn the_folder_gets_each_runners_junit_file_from_the_tree_its_tests_ran_in(
    #[case] flags: &[&str],
    #[case] version: &str,
) {
    let workspace = workspace();

    let outcome = journeys(&workspace, &[&["--junit", "reports"], flags].concat());

    assert_eq!(outcome.code, 0, "{}{}", outcome.stdout, outcome.stderr);
    assert_eq!(workspace.read_text("reports/nextest.xml"), version);
}

#[test]
fn a_failed_run_still_gives_its_junit_files() {
    let workspace = workspace();
    workspace.write("failing", b"");

    let outcome = journeys(&workspace, &["--junit=reports"]);

    assert_eq!(outcome.code, 100, "{}{}", outcome.stdout, outcome.stderr);
    assert_eq!(workspace.read_text("reports/nextest.xml"), "2\n");
}

/// A job that uploads target/junit/ beside the folder counts no test twice.
#[test]
fn the_runs_own_junit_files_move_to_the_folder() {
    let workspace = workspace();

    let outcome = journeys(&workspace, &["--junit", "reports"]);

    assert_eq!(outcome.code, 0, "{}{}", outcome.stdout, outcome.stderr);
    assert_eq!(workspace.read("target/nextest/ci/junit.xml"), None);
}

/// A runner this run does not start, such as Vitest here, gives no file of an
/// earlier run's.
#[test]
fn an_earlier_runs_junit_file_is_not_this_runs() {
    let workspace = workspace();
    workspace.write("target/junit/vitest.xml", b"earlier\n");

    let outcome = journeys(&workspace, &["--junit", "reports"]);

    assert_eq!(outcome.code, 0, "{}{}", outcome.stdout, outcome.stderr);
    assert_eq!(workspace.read("reports/vitest.xml"), None);
}

/// Fixture workspace with the real `justfile`, real `xtask` for `journeys
/// select`, and stand-in `cargo`/`pnpm`/`uv` that log which runners executed.
fn smoke_recipe_workspace() -> (Workspace, String) {
    let workspace = Workspace::from_fixture("journey-listings");
    workspace.copy_justfile_and_ci();
    workspace.write(
        ".gitignore",
        b"/target/\n/stand-in/\n/reports/\n/ran.log\n/evidence/\n",
    );
    workspace.edit(
        "journeys/J-001.toml",
        "status = \"active\"",
        "status = \"active\"\nsmoke = true",
    );
    workspace.commit_all();
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let stand_in = workspace.path().join("stand-in");
    std::fs::create_dir_all(&stand_in).unwrap();
    let ran_log = workspace.path().join("ran.log");
    let xtask_bin = env!("CARGO_BIN_EXE_xtask");
    let cargo = format!(
        r#"#!/bin/sh
case "$*" in
  *" journeys listings "*)
    out=""
    prev=""
    for arg in "$@"; do
      if [ "$prev" = "--out" ]; then out="$arg"; fi
      prev="$arg"
    done
    mkdir -p "$out"
    cat >"$out/nextest.json" <<'EOF'
{{ "rust-suites": {{ "goodfetch-collie::it": {{ "package-name": "goodfetch-collie", "kind": "test", "binary-name": "it", "testcases": {{ "journeys::j001::cli": {{}} }} }} }} }}
EOF
    cat >"$out/vitest.json" <<'EOF'
[{{ "file": "sdks/typescript/collie/tests/journeys/J-001.test.ts", "name": "J-001@sdk-typescript", "tags": ["J-001", "sdk-typescript"] }}]
EOF
    cat >"$out/pytest.json" <<'EOF'
{{ "tests": [{{ "id": "sdks/python/collie/tests/journeys/test_j001.py::test_j001_sdk_python", "journey": [{{ "id": "J-001", "surface": "sdk-python" }}] }}] }}
EOF
    exit 0 ;;
  *" journeys select "*)
    while [ "$1" != "journeys" ]; do shift; done
    exec "{xtask_bin}" "$@" ;;
  *" quarantine exclude"*)
    echo '{{"nextest": [], "vitest": [], "playwright": [], "pytest": []}}'
    exit 0 ;;
  "nextest run "*)
    echo "nextest" >>"{ran_log}"
    mkdir -p target/nextest/ci
    printf '<testsuites><testsuite name="goodfetch-collie::it"><testcase classname="goodfetch-collie::it" name="journeys::j001::cli"/></testsuite></testsuites>\n' > target/nextest/ci/junit.xml
    exit 0 ;;
esac
"#,
        ran_log = ran_log.display()
    );
    write_executable(&stand_in.join("cargo"), &cargo);
    write_executable(
        &stand_in.join("pnpm"),
        &format!(
            "#!/bin/sh\necho vitest >>\"{}\"\nexit 0\n",
            ran_log.display()
        ),
    );
    write_executable(
        &stand_in.join("uv"),
        &format!(
            "#!/bin/sh\necho pytest >>\"{}\"\nexit 0\n",
            ran_log.display()
        ),
    );
    (workspace, head)
}

#[test]
fn standalone_journeys_smoke_executes_all_selected_runners_unconditionally() {
    let (workspace, _) = smoke_recipe_workspace();
    let vitest_args_log = workspace.path().join("vitest-args.log");
    let stand_in = workspace.path().join("stand-in");
    write_executable(
        &stand_in.join("pnpm"),
        &format!(
            "#!/bin/sh\necho vitest >>\"{}\"\nprintf '%s\\n' \"$@\" >\"{}\"\nexit 0\n",
            workspace.path().join("ran.log").display(),
            vitest_args_log.display(),
        ),
    );

    let outcome = journeys(&workspace, &["--smoke", "--junit", "reports"]);

    assert_eq!(outcome.code, 0, "{}{}", outcome.stdout, outcome.stderr);
    let ran = workspace.read_text("ran.log");
    let mut runners: Vec<&str> = ran.lines().collect();
    runners.sort_unstable();
    assert_eq!(
        runners,
        vec!["nextest", "pytest", "vitest"],
        "standalone `just journeys --smoke` must run all runners:\nstdout:{}\nstderr:{}",
        outcome.stdout,
        outcome.stderr
    );
    let vitest_args = workspace.read_text("vitest-args.log");
    assert!(
        vitest_args
            .lines()
            .any(|line| line == "sdks/typescript/collie/tests/journeys/J-001.test.ts"),
        "vitest must receive exact carrying file path:\n{vitest_args}"
    );
}

fn install_parallel_smoke_stand_ins(workspace: &Workspace) -> std::path::PathBuf {
    let stand_in = workspace.path().join("stand-in");
    let barrier = workspace.path().join("barrier");
    std::fs::create_dir_all(&barrier).unwrap();
    let xtask_bin = env!("CARGO_BIN_EXE_xtask");
    let barrier_wait = format!(
        r#"wait_all() {{
  : >"{barrier}/$1"
  i=0
  while [ $i -lt 50 ]; do
    if [ -f "{barrier}/nextest" ] && [ -f "{barrier}/vitest" ] && [ -f "{barrier}/pytest" ]; then
      return 0
    fi
    sleep 0.1
    i=$((i + 1))
  done
  echo "error: parallel barrier timed out for $1" >&2
  return 1
}}"#,
        barrier = barrier.display(),
    );
    let cargo = format!(
        r#"#!/bin/sh
{barrier_wait}
case "$*" in
  *" journeys listings "*)
    out=""
    prev=""
    for arg in "$@"; do
      if [ "$prev" = "--out" ]; then out="$arg"; fi
      prev="$arg"
    done
    mkdir -p "$out"
    cat >"$out/nextest.json" <<'EOF'
{{ "rust-suites": {{ "goodfetch-collie::it": {{ "package-name": "goodfetch-collie", "kind": "test", "binary-name": "it", "testcases": {{ "journeys::j001::cli": {{}} }} }} }} }}
EOF
    cat >"$out/vitest.json" <<'EOF'
[{{ "file": "sdks/typescript/collie/tests/journeys/J-001.test.ts", "name": "J-001@sdk-typescript", "tags": ["J-001", "sdk-typescript"] }}]
EOF
    cat >"$out/pytest.json" <<'EOF'
{{ "tests": [{{ "id": "sdks/python/collie/tests/journeys/test_j001.py::test_j001_sdk_python", "journey": [{{ "id": "J-001", "surface": "sdk-python" }}] }}] }}
EOF
    exit 0 ;;
  *" journeys select "*)
    while [ "$1" != "journeys" ]; do shift; done
    exec "{xtask_bin}" "$@" ;;
  *" quarantine exclude"*)
    echo '{{"nextest": [], "vitest": [], "playwright": [], "pytest": []}}'
    exit 0 ;;
  "nextest run "*)
    wait_all nextest || exit 1
    mkdir -p target/nextest/ci
    printf '<testsuites><testsuite name="goodfetch-collie::it"><testcase classname="goodfetch-collie::it" name="journeys::j001::cli"/></testsuite></testsuites>\n' > target/nextest/ci/junit.xml
    exit 0 ;;
esac
"#
    );
    write_executable(&stand_in.join("cargo"), &cargo);
    write_executable(
        &stand_in.join("pnpm"),
        &format!(
            r#"#!/bin/sh
{barrier_wait}
wait_all vitest || exit 1
mkdir -p target/junit
printf '<testsuites><testsuite name="vitest"><testcase classname="sdks/typescript/collie/tests/journeys/J-001.test.ts" name="J-001@sdk-typescript"/></testsuite></testsuites>\n' > target/junit/vitest.xml
exit 0
"#
        ),
    );
    write_executable(
        &stand_in.join("uv"),
        &format!(
            r#"#!/bin/sh
{barrier_wait}
wait_all pytest || exit 1
mkdir -p target/junit
printf '<testsuites><testsuite name="pytest"><testcase classname="sdks.python.collie.tests.journeys.test_j001" name="test_j001_sdk_python"/></testsuite></testsuites>\n' > target/junit/pytest.xml
exit 0
"#
        ),
    );
    stand_in
}

#[test]
fn journeys_smoke_runs_runners_in_parallel_with_isolated_evidence_manifest() {
    let (workspace, _) = smoke_recipe_workspace();
    let stand_in = install_parallel_smoke_stand_ins(&workspace);

    let output = workspace
        .just(&stand_in)
        .args(["journeys", "--smoke", "--junit", "reports"])
        .env("HOME", workspace.path())
        .env("GOODFETCH_EVIDENCE_DIR", "evidence-out")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();

    assert_eq!(
        output.status.code(),
        Some(0),
        "parallel smoke-journeys barrier must succeed:\nstdout:{stdout}\nstderr:{stderr}"
    );
    let manifest: serde_json::Value =
        serde_json::from_str(&workspace.read_text("evidence-out/manifest.json"))
            .expect("valid manifest.json");
    let mut recorded: Vec<&str> = manifest["runners"]
        .as_array()
        .expect("runners array")
        .iter()
        .filter_map(|r| r["runner"].as_str())
        .collect();
    recorded.sort_unstable();
    assert_eq!(recorded, vec!["nextest", "pytest", "vitest"]);
    assert!(workspace.read("reports/nextest.xml").is_some());
    assert!(workspace.read("reports/vitest.xml").is_some());
    assert!(workspace.read("reports/pytest.xml").is_some());
}

#[test]
fn journeys_smoke_with_verified_t2_evidence_env_skips_vitest_and_pytest() {
    let (workspace, head) = smoke_recipe_workspace();
    workspace.write(
        "evidence/provenance.json",
        format!(
            r#"{{"head":"{head}","step":"t2-suite","status":"pass","waived":false,"inventory_fault":false}}"#
        )
        .as_bytes(),
    );
    workspace.write(
        "evidence/vitest.xml",
        br#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="vitest"><testcase classname="sdks/typescript/collie/tests/journeys/J-001.test.ts" name="J-001@sdk-typescript" time="0.1"/></testsuite></testsuites>"#,
    );
    workspace.write(
        "evidence/pytest.xml",
        br#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="pytest"><testcase classname="sdks.python.collie.tests.journeys.test_j001" name="test_j001_sdk_python" time="0.1"/></testsuite></testsuites>"#,
    );

    let output = workspace
        .just(&workspace.path().join("stand-in"))
        .args(["journeys", "--smoke", "--junit", "reports"])
        .env("HOME", workspace.path())
        .env("GOODFETCH_T2_SMOKE_EVIDENCE", "evidence")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();

    assert_eq!(output.status.code(), Some(0), "{stdout}{stderr}");
    let ran = workspace.read_text("ran.log");
    let runners: Vec<&str> = ran.lines().collect();
    assert_eq!(
        runners,
        vec!["nextest"],
        "verified t2-suite evidence should skip vitest and pytest:\nstdout:{stdout}\nstderr:{stderr}"
    );
    assert!(
        stderr.contains("note[smoke-dedup] vitest:")
            && stderr.contains("note[smoke-dedup] pytest:"),
        "expected dedup provenance notes in stderr:\n{stderr}"
    );
}
