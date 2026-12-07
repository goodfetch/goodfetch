//! The ingest into the results store (ADR 0064): every attempt of every run,
//! pass or fail, becomes one compressed file holding its JUnit files as
//! written, one record per test run and one per job. GitHub's interface is a
//! local stand-in; the artifacts are a downloaded run's folders.
//! Covers: story:1-113

use serde_json::{Value, json};

use crate::common::github::GitHub;
use crate::common::store::{Attempt, STORE, read_store_file, write_store};
use crate::common::workspace::{Outcome, Workspace};

const ATTEMPT: &str = "/repos/goodfetch/goodfetch/actions/runs/42/attempts/2";
const JOBS: &str = "/repos/goodfetch/goodfetch/actions/runs/42/attempts/2/jobs?per_page=100&page=1";
const ARTIFACTS: &str = "/repos/goodfetch/goodfetch/actions/runs/42/artifacts?per_page=100&page=1";

const RUN_ATTEMPT: &str = r#"{
  "id": 42, "run_attempt": 2, "path": ".github/workflows/test-health.yml",
  "event": "schedule", "head_branch": "main", "head_sha": "c1",
  "head_commit": { "id": "c1", "tree_id": "t1" },
  "run_started_at": "2026-10-18T03:00:00Z", "conclusion": "failure"
}"#;

const ATTEMPT_JOBS: &str = r#"{ "total_count": 2, "jobs": [
  { "name": "quarantined", "labels": ["ubuntu-24.04"], "conclusion": "failure",
    "started_at": "2026-10-18T03:00:05Z", "completed_at": "2026-10-18T03:02:10Z" },
  { "name": "rerun (macOS)", "labels": ["self-hosted", "macOS"], "conclusion": "success",
    "started_at": "2026-10-18T03:00:05Z", "completed_at": "2026-10-18T03:00:35Z" }
] }"#;

/// The quick artifact is the first attempt's: it was uploaded before this
/// attempt started.
const RUN_ARTIFACTS: &str = r#"{ "total_count": 3, "artifacts": [
  { "name": "junit-quick-test-health-linux-x64-1", "created_at": "2026-10-17T03:05:00Z", "expired": false },
  { "name": "junit-pre-merge-test-health-linux-x64-1", "created_at": "2026-10-18T03:02:00Z", "expired": false },
  { "name": "visual-differences-test-health", "created_at": "2026-10-18T03:02:00Z", "expired": false }
] }"#;

fn ingest(workspace: &Workspace, github: &GitHub) -> Outcome {
    workspace.xtask(&[
        "results",
        "ingest",
        "--repository",
        "goodfetch/goodfetch",
        "--run-id",
        "42",
        "--attempt",
        "2",
        "--artifacts",
        "artifacts",
        "--store",
        STORE,
        "--api-url",
        github.url(),
    ])
}

fn test_run(test: &str, runner: &str, outcome: &str, duration: f64) -> Value {
    json!({
        "test": test,
        "runner": runner,
        "suite": "pre-merge",
        "tier": "test-health",
        "job": "quarantined",
        "os": "linux",
        "arch": "x64",
        "runtime": null,
        "shard": "1",
        "commit": "c2",
        "tree": "t2",
        "workflow": ".github/workflows/test-health.yml",
        "run": 42,
        "attempt": 2,
        "started_at": "2026-10-18T03:00:00Z",
        "outcome": outcome,
        "duration_seconds": duration,
        "order_seed": "1234",
        "entropy_seed": null,
    })
}

/// A later attempt, 3, of the same run on the same tree, in which
/// `tests::flaky` passed.
fn ingest_a_passing_third_attempt(workspace: &Workspace) {
    let passing = workspace
        .read("artifacts/junit-pre-merge-test-health-linux-x64-1/nextest-ci.xml")
        .unwrap();
    let passing = String::from_utf8(passing)
        .unwrap()
        .replace(r#"failures="1""#, r#"failures="0""#)
        .replace(
            r#"<failure type="test failure">thread 'tests::flaky' panicked</failure>"#,
            "",
        );
    let outcome = ingest_third_attempt(
        workspace,
        "junit-pre-merge-test-health-linux-x64-1",
        &[
            ("nextest-ci.xml", passing.as_bytes()),
            (
                "context.json",
                br#"{ "commit": "c2", "tree": "t2", "job": "quarantined", "order_seed": "99", "entropy_seed": null }"#,
            ),
        ],
    );
    assert_eq!(outcome.code, 0);
}

/// Ingests attempt 3 of the run, started two hours after attempt 2, whose
/// one artifact `name` holds `files`.
fn ingest_third_attempt(workspace: &Workspace, name: &str, files: &[(&str, &[u8])]) -> Outcome {
    for (file, contents) in files {
        workspace.write(&format!("third/{name}/{file}"), contents);
    }
    let artifacts = format!(
        r#"{{ "total_count": 1, "artifacts": [
          {{ "name": "{name}", "created_at": "2026-10-18T05:02:00Z", "expired": false }}
        ] }}"#
    );
    let github = GitHub::serving(&[
        (
            "/repos/goodfetch/goodfetch/actions/runs/42/attempts/3",
            &RUN_ATTEMPT
                .replace(r#""run_attempt": 2"#, r#""run_attempt": 3"#)
                .replace("2026-10-18T03:00:00Z", "2026-10-18T05:00:00Z"),
        ),
        (
            "/repos/goodfetch/goodfetch/actions/runs/42/attempts/3/jobs?per_page=100&page=1",
            ATTEMPT_JOBS,
        ),
        (ARTIFACTS, &artifacts),
    ]);
    workspace.xtask(&[
        "results",
        "ingest",
        "--run-id",
        "42",
        "--attempt",
        "3",
        "--artifacts",
        "third",
        "--store",
        STORE,
        "--api-url",
        github.url(),
    ])
}

/// The daily ingest (ADR 0135) takes every finished run attempt of the past
/// day that the store lacks, such as the pull-request tier's, which no
/// per-run ingest follows.
#[test]
fn daily_ingest_lists_the_finished_attempts_the_store_lacks() {
    let workspace = Workspace::from_fixture("empty");
    write_store(
        &workspace,
        &[
            Attempt::new(50, "2026-10-17T09:00:00Z"),
            Attempt::new(51, "2026-10-17T10:00:00Z"),
        ],
    );
    let github = GitHub::serving(&[(
        "/repos/goodfetch/goodfetch/actions/runs?status=completed&created=%3E%3D2026-10-17&per_page=100&page=1",
        r#"{ "total_count": 3, "workflow_runs": [
          { "id": 50, "run_attempt": 2 },
          { "id": 51, "run_attempt": 1 },
          { "id": 52, "run_attempt": 1 }
        ] }"#,
    )]);

    let outcome = workspace.xtask(&[
        "results",
        "pending",
        "--store",
        STORE,
        "--since",
        "2026-10-17",
        "--api-url",
        github.url(),
    ]);

    assert_eq!(outcome.code, 0);
    assert_eq!(outcome.stdout, "50 2\n52 1\n");
}

/// A missed daily ingest, or a run queued for a day while the runner was
/// offline, loses nothing: with no `--since`, the runs are listed from the
/// day before the first of the store's newest month.
#[test]
fn daily_ingest_lists_from_the_stores_newest_month() {
    let workspace = Workspace::from_fixture("empty");
    write_store(
        &workspace,
        &[
            Attempt::new(50, "2026-09-20T09:00:00Z"),
            Attempt::new(51, "2026-10-17T10:00:00Z"),
        ],
    );
    let github = GitHub::serving(&[(
        "/repos/goodfetch/goodfetch/actions/runs?status=completed&created=%3E%3D2026-09-30&per_page=100&page=1",
        r#"{ "total_count": 2, "workflow_runs": [
          { "id": 51, "run_attempt": 1 },
          { "id": 53, "run_attempt": 1 }
        ] }"#,
    )]);

    let outcome = workspace.xtask(&[
        "results",
        "pending",
        "--store",
        STORE,
        "--api-url",
        github.url(),
    ]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(outcome.stdout, "53 1\n");
}

/// A Release cell runs Vitest on each Node.js line and pytest on each
/// Python version, one JUnit file each (`vitest-node24.xml`): the file's runtime
/// joins the artifact's, so each is a configuration of its own; nextest's
/// file names its cell or profile, which adds nothing.
#[test]
fn runtime_of_a_runners_file_joins_its_artifacts() {
    let workspace = Workspace::from_fixture("results-ingest");
    let vitest = r#"<testsuites name="vitest tests" tests="1" failures="0" errors="0" time="0.1">
  <testsuite name="web/sample.test.ts" tests="1" failures="0" errors="0" skipped="0" time="0.1">
    <testcase classname="web/sample.test.ts" name="sample &gt; flaky" time="0.1"/>
  </testsuite>
</testsuites>"#;
    let nextest = r#"<testsuites name="nextest-run" tests="1" failures="0" errors="0" time="0.1">
  <testsuite name="sample" tests="1" failures="0" errors="0">
    <testcase name="tests::flaky" classname="sample" time="0.1"/>
  </testsuite>
</testsuites>"#;

    let outcome = ingest_third_attempt(
        &workspace,
        "junit-release-dispatch-linux-x64-gnu-1",
        &[
            (
                "context.json",
                br#"{ "commit": "c2", "tree": "t2", "job": "linux-x64-gnu", "order_seed": null, "entropy_seed": null }"#,
            ),
            ("nextest-linux-x64-gnu.xml", nextest.as_bytes()),
            ("vitest-node24.xml", vitest.as_bytes()),
        ],
    );

    assert_eq!(outcome.code, 0);
    let file = read_store_file(&workspace, &format!("{STORE}/runs/2026/10/42-3.tar.gz"));
    let runtimes: Vec<(&str, &str)> = file
        .test_runs
        .iter()
        .map(|run| {
            (
                run["runner"].as_str().unwrap(),
                run["runtime"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(runtimes, vec![("nextest", "gnu"), ("vitest", "gnu-node24")]);
}

#[test]
fn repeated_runs_become_one_record_each() {
    let workspace = Workspace::from_fixture("results-ingest");
    let vitest = r#"<testsuites name="vitest tests" tests="1" failures="1" errors="0" time="0.3">
  <testsuite name="web/sample.test.ts" tests="1" failures="1" errors="0" skipped="0" time="0.3">
    <testcase classname="web/sample.test.ts" name="sample &gt; flaky" time="0.3">
      <failure message="expected 1 to be 2">AssertionError</failure>
    </testcase>
  </testsuite>
</testsuites>"#;
    let pytest = r#"<testsuites name="pytest tests"><testsuite name="pytest" errors="0" failures="1" skipped="0" tests="3" time="0.3">
<testcase classname="tests.test_sample" name="test_flaky[1-3]" time="0.1" />
<testcase classname="tests.test_sample" name="test_flaky[2-3]" time="0.1"><failure message="boom">boom</failure></testcase>
<testcase classname="tests.test_sample" name="test_flaky[3-3]" time="0.1" />
</testsuite></testsuites>"#;

    let outcome = ingest_third_attempt(
        &workspace,
        "junit-pre-merge-diagnostic-linux-x64-1",
        &[
            (
                "context.json",
                br#"{ "commit": "c2", "tree": "t2", "job": "rerun", "order_seed": null, "entropy_seed": null, "repeat": 3 }"#,
            ),
            ("pytest.xml", pytest.as_bytes()),
            ("vitest.xml", vitest.as_bytes()),
        ],
    );

    assert_eq!(outcome.code, 0);
    let file = read_store_file(&workspace, &format!("{STORE}/runs/2026/10/42-3.tar.gz"));
    let runs: Vec<(String, String)> = file
        .test_runs
        .iter()
        .map(|run| {
            (
                run["test"].as_str().unwrap().to_owned(),
                run["outcome"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let run = |test: &str, outcome: &str| (test.to_owned(), outcome.to_owned());
    assert_eq!(
        runs,
        vec![
            run("tests/test_sample.py::test_flaky", "passed"),
            run("tests/test_sample.py::test_flaky", "failed"),
            run("tests/test_sample.py::test_flaky", "passed"),
            run("sample > flaky", "failed"),
            run("sample > flaky", "passed"),
            run("sample > flaky", "passed"),
        ]
    );
}

/// pytest-repeat adds each run's `<run>-<count>` to a parameterized case's
/// parameter ID: the runs are the case's, under the ID it is listed with.
#[test]
fn repeated_runs_of_a_parameterized_pytest_case_are_the_cases() {
    let workspace = Workspace::from_fixture("results-ingest");
    let pytest = r#"<testsuites name="pytest tests"><testsuite name="pytest" errors="0" failures="1" skipped="0" tests="3" time="0.3">
<testcase classname="tests.test_sample" name="test_reads[a.log-1-3]" time="0.1" />
<testcase classname="tests.test_sample" name="test_reads[a.log-2-3]" time="0.1"><failure message="boom">boom</failure></testcase>
<testcase classname="tests.test_sample" name="test_reads[a.log-3-3]" time="0.1" />
</testsuite></testsuites>"#;

    let outcome = ingest_third_attempt(
        &workspace,
        "junit-pre-merge-diagnostic-linux-x64-1",
        &[
            (
                "context.json",
                br#"{ "commit": "c2", "tree": "t2", "job": "rerun", "order_seed": null, "entropy_seed": null, "repeat": 3 }"#,
            ),
            ("pytest.xml", pytest.as_bytes()),
        ],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let file = read_store_file(&workspace, &format!("{STORE}/runs/2026/10/42-3.tar.gz"));
    let runs: Vec<(String, String)> = file
        .test_runs
        .iter()
        .map(|run| {
            (
                run["test"].as_str().unwrap().to_owned(),
                run["outcome"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let run = |outcome: &str| {
        (
            "tests/test_sample.py::test_reads[a.log]".to_owned(),
            outcome.to_owned(),
        )
    };
    assert_eq!(runs, vec![run("passed"), run("failed"), run("passed")]);
}

/// The stress run (`just stress`) repeats its tests 20 times, and those taken
/// off the quarantine list 200 times, in one job: each count's files sit in
/// a `repeat-<count>/` folder beside the job's other JUnit files.
#[test]
fn runs_in_a_repeat_folder_are_repeated_its_count_of_times() {
    let workspace = Workspace::from_fixture("results-ingest");
    let vitest = r#"<testsuites name="vitest tests" tests="1" failures="1" errors="0" time="0.3">
  <testsuite name="web/sample.test.ts" tests="1" failures="1" errors="0" skipped="0" time="0.3">
    <testcase classname="web/sample.test.ts" name="sample &gt; flaky" time="0.3">
      <failure message="expected 1 to be 2">AssertionError</failure>
    </testcase>
  </testsuite>
</testsuites>"#;

    let outcome = ingest_third_attempt(
        &workspace,
        "junit-pre-merge-pull-request-linux-x64-1",
        &[
            (
                "context.json",
                br#"{ "commit": "c2", "tree": "t2", "job": "pre-merge", "order_seed": null, "entropy_seed": null }"#,
            ),
            ("repeat-3/vitest.xml", vitest.as_bytes()),
        ],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let file = read_store_file(&workspace, &format!("{STORE}/runs/2026/10/42-3.tar.gz"));
    let outcomes: Vec<&str> = file
        .test_runs
        .iter()
        .map(|run| run["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, vec!["failed", "passed", "passed"]);
}

#[test]
fn test_that_failed_in_one_attempt_and_passed_in_another_is_found_flaky_after_ingest() {
    let workspace = Workspace::from_fixture("results-ingest");
    let github = GitHub::serving(&[
        (ATTEMPT, RUN_ATTEMPT),
        (JOBS, ATTEMPT_JOBS),
        (ARTIFACTS, RUN_ARTIFACTS),
    ]);
    assert_eq!(ingest(&workspace, &github).code, 0);
    ingest_a_passing_third_attempt(&workspace);
    // The scan reads the history for the commit that added the test.
    workspace.commit_all();
    let issues = GitHub::serving(&[
        (
            "/repos/goodfetch/goodfetch/issues?labels=flaky-test&state=all&per_page=100&page=1",
            "[]",
        ),
        (
            "/repos/goodfetch/goodfetch/issues?labels=live-check&state=all&per_page=100&page=1",
            "[]",
        ),
        (
            "POST /repos/goodfetch/goodfetch/issues",
            r#"{ "number": 1700 }"#,
        ),
    ]);

    let outcome = workspace.xtask(&[
        "results",
        "scan",
        "--all",
        "--store",
        STORE,
        "--api-url",
        issues.url(),
    ]);

    assert_eq!(outcome.code, 0);
    let opened: Vec<Value> = issues
        .writes()
        .into_iter()
        .map(|write| serde_json::from_str::<Value>(&write.body).unwrap()["title"].clone())
        .collect();
    assert_eq!(
        opened,
        vec![json!("Flaky test: sample tests::flaky (nextest)")]
    );
}

/// A run's head is not always what its jobs tested: a Release run tests the
/// commit its `commit` input names, a pull-request run its merge commit. Each
/// test run records the commit and tree its job checked out (`context.json`):
/// here `c2` and `t2`, beside the run's head `c1` and `t1`.
#[test]
fn attempt_becomes_one_store_file_with_a_record_per_test_run_and_job() {
    let workspace = Workspace::from_fixture("results-ingest");
    let github = GitHub::serving(&[
        (ATTEMPT, RUN_ATTEMPT),
        (JOBS, ATTEMPT_JOBS),
        (ARTIFACTS, RUN_ARTIFACTS),
    ]);

    let outcome = ingest(&workspace, &github);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let file = read_store_file(&workspace, &format!("{STORE}/runs/2026/10/42-2.tar.gz"));
    assert_eq!(
        file.paths,
        vec![
            "jobs.jsonl",
            "junit/junit-pre-merge-test-health-linux-x64-1/context.json",
            "junit/junit-pre-merge-test-health-linux-x64-1/nextest-ci.xml",
            "junit/junit-pre-merge-test-health-linux-x64-1/playwright.xml",
            "junit/junit-pre-merge-test-health-linux-x64-1/pytest.xml",
            "junit/junit-pre-merge-test-health-linux-x64-1/vitest.xml",
            "run.json",
            "test-runs.jsonl",
        ]
    );
    assert_eq!(
        file.run,
        json!({
            "repository": "goodfetch/goodfetch",
            "workflow": ".github/workflows/test-health.yml",
            "run": 42,
            "attempt": 2,
            "event": "schedule",
            "branch": "main",
            "commit": "c1",
            "tree": "t1",
            "started_at": "2026-10-18T03:00:00Z",
        })
    );
    assert_eq!(
        file.test_runs,
        vec![
            test_run("sample tests::steady", "nextest", "passed", 0.008),
            test_run("sample tests::flaky", "nextest", "failed", 0.25),
            test_run(
                "e2e/sample.spec.ts › sample › flaky",
                "playwright",
                "skipped",
                0.0
            ),
            test_run("tests/test_sample.py::test_flaky", "pytest", "failed", 1.25),
            test_run("sample > steady (a+b)", "vitest", "passed", 0.5),
        ]
    );
    assert_eq!(
        file.jobs,
        vec![
            json!({
                "job": "quarantined",
                "labels": ["ubuntu-24.04"],
                "runner_os": "linux",
                "self_hosted": false,
                "started_at": "2026-10-18T03:00:05Z",
                "completed_at": "2026-10-18T03:02:10Z",
                "duration_seconds": 125,
                "conclusion": "failure",
            }),
            json!({
                "job": "rerun (macOS)",
                "labels": ["self-hosted", "macOS"],
                "runner_os": "macos",
                "self_hosted": true,
                "started_at": "2026-10-18T03:00:05Z",
                "completed_at": "2026-10-18T03:00:35Z",
                "duration_seconds": 30,
                "conclusion": "success",
            }),
        ]
    );
}

/// Local gate ingestion (`xtask results ingest --local`; spec #4186, #4203):
/// ingests passing and failing JUnit XML across `nextest`, `vitest`,
/// `playwright`, and `pytest` directly into `GOODFETCH_RESULTS_DIR` without
/// touching GitHub Actions, persists durably across runs, and indexes every
/// test outcome by `(test_id, tree_hash, config, order_seed)`.
fn write_multi_runner_local_junits(workspace: &Workspace) {
    workspace.write(
        "target/nextest/ci/junit.xml",
        br#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="2" failures="1">
  <testsuite name="goodfetch-engine::it" tests="2" failures="1">
    <testcase classname="goodfetch-engine::it" name="durable::steady" time="0.012"/>
    <testcase classname="goodfetch-engine::it" name="durable::flaky" time="0.250">
      <failure message="boom">panicked</failure>
    </testcase>
  </testsuite>
</testsuites>
"#,
    );
    workspace.write(
        "target/junit/vitest.xml",
        br#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="1" failures="0">
  <testsuite name="sdk.test.ts" tests="1" failures="0">
    <testcase classname="sdk.test.ts" name="sdk &gt; connects" time="0.4"/>
  </testsuite>
</testsuites>
"#,
    );
    workspace.write(
        "target/junit/playwright.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="1" failures="1">
  <testsuite name="e2e/page.spec.ts" tests="1" failures="1">
    <testcase classname="e2e/page.spec.ts" name="page › loads" time="1.1">
      <failure message="timeout">timed out</failure>
    </testcase>
  </testsuite>
</testsuites>
"#
        .as_bytes(),
    );
    workspace.write(
        "target/junit/pytest.xml",
        br#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="1" failures="0">
  <testsuite name="pytest" tests="1" failures="0">
    <testcase classname="tests.test_client" name="test_ok" time="0.08"/>
  </testsuite>
</testsuites>
"#,
    );
}

#[test]
fn local_gate_ingest_persists_multi_runner_junit_and_indexes_outcomes() {
    let workspace = Workspace::from_fixture("empty");
    let external_store = tempfile::tempdir().expect("external persistent volume");
    let store_arg = external_store.path().as_os_str();
    write_multi_runner_local_junits(&workspace);

    let run1 = workspace.xtask_with_env(
        &[
            "results",
            "ingest",
            "--local",
            "--form",
            "all",
            "--status",
            "fail",
            "--commit",
            "abc1234",
            "--tree",
            "treehash-1",
            "--order-seed",
            "seed-77",
        ],
        &[("GOODFETCH_RESULTS_DIR", store_arg)],
    );
    assert_eq!(run1.code, 0, "{}", run1.stderr);
    assert!(
        run1.stdout.contains("4 files, 5 test runs"),
        "{}",
        run1.stdout
    );

    workspace.write(
        "target/nextest/quick/junit.xml",
        br#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="1" failures="0">
  <testsuite name="goodfetch-engine::it" tests="1" failures="0">
    <testcase classname="goodfetch-engine::it" name="durable::flaky" time="0.015"/>
  </testsuite>
</testsuites>
"#,
    );
    let run2 = workspace.xtask_with_env(
        &[
            "results",
            "ingest",
            "--local",
            "--form",
            "quick",
            "--status",
            "pass",
            "--commit",
            "abc1234",
            "--tree",
            "treehash-1",
            "--order-seed",
            "seed-77",
            "--junit",
            "target/nextest/quick/junit.xml",
        ],
        &[("GOODFETCH_RESULTS_DIR", store_arg)],
    );
    assert_eq!(run2.code, 0, "{}", run2.stderr);

    let indexed = workspace.xtask_with_env(
        &["results", "index", "--tree", "treehash-1"],
        &[("GOODFETCH_RESULTS_DIR", store_arg)],
    );
    assert_eq!(indexed.code, 0, "{}", indexed.stderr);
    let rows: Vec<Value> = indexed
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid index JSON"))
        .collect();
    assert_eq!(rows.len(), 6, "{rows:?}");

    let runners: std::collections::BTreeSet<&str> =
        rows.iter().map(|r| r["runner"].as_str().unwrap()).collect();
    assert_eq!(
        runners,
        std::collections::BTreeSet::from(["nextest", "vitest", "playwright", "pytest"])
    );
    for row in &rows {
        assert_ne!(row["test_id"].as_str().unwrap(), "");
        assert_eq!(row["tree_hash"], "treehash-1");
        assert_ne!(row["config"].as_str().unwrap(), "");
        assert_eq!(row["order_seed"], "seed-77");
    }
    let flaky_outcomes: Vec<&str> = rows
        .iter()
        .filter(|r| r["test_id"] == "goodfetch-engine::it durable::flaky")
        .map(|r| r["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(flaky_outcomes, vec!["failed", "passed"]);
}

#[test]
fn results_index_streams_rotated_archives_and_active_index_skipping_malformed_lines() {
    let workspace = Workspace::from_fixture("empty");
    let store_dir = workspace.path().join("results-store");
    let archive_dir = store_dir.join("index-archive");
    std::fs::create_dir_all(&archive_dir).unwrap();

    let archived_row = json!({
        "test_id": "goodfetch-engine::it archived::test",
        "tree_hash": "tree-archive",
        "config": "linux-x64",
        "order_seed": null,
        "runner": "nextest",
        "suite": "t2",
        "tier": "t2",
        "commit": "1111111111111111111111111111111111111111",
        "outcome": "passed",
        "duration_seconds": 3.5,
        "started_at": "2026-11-20T12:00:00Z",
        "archive": "runs/2026/11/1-1.tar.gz"
    });
    let active_row = json!({
        "test_id": "goodfetch-engine::it active::test",
        "tree_hash": "tree-active",
        "config": "linux-x64",
        "order_seed": null,
        "runner": "nextest",
        "suite": "t2",
        "tier": "t2",
        "commit": "2222222222222222222222222222222222222222",
        "outcome": "failed",
        "duration_seconds": 6.25,
        "started_at": "2026-12-05T12:00:00Z",
        "archive": "runs/2026/12/2-1.tar.gz"
    });

    std::fs::write(
        archive_dir.join("2026-11.jsonl"),
        format!("{archived_row}\n{{not-valid-json\n"),
    )
    .unwrap();
    let mut active_bytes = b"\xff\xfeinvalid-utf8\n".to_vec();
    active_bytes.extend_from_slice(active_row.to_string().as_bytes());
    active_bytes.push(b'\n');
    std::fs::write(store_dir.join("index.jsonl"), active_bytes).unwrap();

    let store_arg = store_dir.to_str().unwrap();
    let all = workspace.xtask(&["results", "index", "--store", store_arg]);
    assert_eq!(all.code, 0, "stderr: {}", all.stderr);
    let rows: Vec<Value> = all
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid index JSON"))
        .collect();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0]["test_id"], "goodfetch-engine::it archived::test");
    assert_eq!(rows[1]["test_id"], "goodfetch-engine::it active::test");

    let filtered = workspace.xtask(&[
        "results",
        "index",
        "--store",
        store_arg,
        "--test",
        "archived::test",
    ]);
    assert_eq!(filtered.code, 0, "stderr: {}", filtered.stderr);
    let filtered_rows: Vec<Value> = filtered
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid index JSON"))
        .collect();
    assert_eq!(filtered_rows.len(), 1, "{filtered_rows:?}");
    assert_eq!(filtered_rows[0]["tree_hash"], "tree-archive");
}
