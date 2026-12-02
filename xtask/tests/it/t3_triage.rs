//! Integration tests for automated `T3` red-run triage (`just t3-triage`;
//! ADR 0064 & ADR 0135, spec `#4188` / `#4217`):
//! - A nondeterministic fixture is classified as `flaky` on 5x targeted replay,
//!   skips `git bisect --first-parent`, and files/updates a `flaky-test` issue
//!   with same-day `quarantine.toml` guidance.
//! - A deterministic regression across a synthetic first-parent merge history
//!   is pinpointed via single-test `git bisect --first-parent` to its exact
//!   introducing merge commit and spec PR with the mandatory action.
//!
//! Repository tooling: declares no Feature.
#![cfg(unix)]

use serde_json::Value;

use crate::affected::repository;
use crate::github::GitHub;
use crate::workspace::Workspace;

/// Creates a synthetic repository whose `main` branch has a known-good
/// baseline (`c0`) followed by three true first-parent merge commits:
/// - Merge #101 (keeps `state.txt = ok`)
/// - Merge #102 (introduces deterministic regression: `state.txt = broken`)
/// - Merge #103 (unrelated follow-up, still broken)
///
/// Returns `(workspace, good_sha, culprit_merge_sha)`.
fn synthetic_merge_history() -> (Workspace, String, String) {
    let workspace = repository();
    workspace.git(&["switch", "--quiet", "main"]);
    workspace.write("state.txt", b"ok\n");
    workspace.git(&["add", "state.txt"]);
    workspace.git(&["commit", "--quiet", "-m", "baseline green T3"]);
    let good_sha = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    // Helper: create a side branch with 1 commit, then merge --no-ff onto main.
    let merge_pr = |ws: &Workspace, branch: &str, file: &str, content: &[u8], pr: u64| -> String {
        ws.git(&["switch", "--quiet", "-c", branch]);
        ws.write(file, content);
        ws.git(&["add", file]);
        ws.git(&["commit", "--quiet", "-m", &format!("work on PR {pr}")]);
        ws.git(&["switch", "--quiet", "main"]);
        ws.git(&[
            "merge",
            "--quiet",
            "--no-ff",
            branch,
            "-m",
            &format!("feat(spec): land change (#{pr})"),
        ]);
        ws.git(&["rev-parse", "HEAD"]).trim().to_owned()
    };

    let _merge_101 = merge_pr(&workspace, "pr-101", "unrelated-a.txt", b"a\n", 101);
    let merge_102 = merge_pr(&workspace, "pr-102", "state.txt", b"broken\n", 102);
    let _merge_103 = merge_pr(&workspace, "pr-103", "unrelated-b.txt", b"b\n", 103);

    (workspace, good_sha, merge_102)
}

#[test]
fn nondeterministic_fixture_is_classified_flaky_files_issue_and_skips_bisect() {
    let (workspace, good_sha, _culprit) = synthetic_merge_history();
    let records = workspace.path().join("gate-records");
    std::fs::create_dir_all(&records).unwrap();
    let record_out = workspace.xtask(&[
        "gate",
        "t3",
        "record-green",
        "--records",
        records.to_str().unwrap(),
        "--commit",
        &good_sha,
    ]);
    assert_eq!(record_out.code, 0, "{}", record_out.stderr);

    let github = GitHub::serving(&[
        (
            "/repos/goodfetch/goodfetch/issues?labels=flaky-test&state=all&per_page=100&page=1",
            "[]",
        ),
        (
            "POST /repos/goodfetch/goodfetch/issues",
            r#"{ "number": 4999, "id": 9999 }"#,
        ),
    ]);

    // Fails on odd iterations (1, 3, 5), passes on even iterations (2, 4).
    let flaky_probe = "[ $((GOODFETCH_FLAKE_CHECK_ITERATION % 2)) -eq 0 ]";
    let out = workspace.xtask(&[
        "t3-triage",
        "--runner",
        "nextest",
        "--test",
        "goodfetch-engine::it races::intermittent",
        "--records",
        records.to_str().unwrap(),
        "--test-command",
        flaky_probe,
        "--repository",
        "goodfetch/goodfetch",
        "--api-url",
        github.url(),
        "--json",
    ]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);

    let report: Value = serde_json::from_str(&out.stdout).expect("valid JSON report");
    assert_eq!(report["outcome"], "flaky");
    assert_eq!(report["bisect_skipped"], true);
    assert_eq!(report["passed"], 2);
    assert_eq!(report["failed"], 3);
    assert!(report["culprit_commit"].is_null());
    assert!(
        report["quarantine_command"]
            .as_str()
            .unwrap()
            .contains("just quarantine-triage nextest")
    );
    assert!(
        report["flaky_issue_action"]
            .as_str()
            .is_some_and(|action| action.contains("4999")),
        "expected flaky-test issue creation action: {report}"
    );
}

#[test]
fn deterministic_regression_bisects_to_exact_introducing_first_parent_merge_commit() {
    let (workspace, good_sha, culprit_sha) = synthetic_merge_history();
    let records = workspace.path().join("gate-records");
    std::fs::create_dir_all(&records).unwrap();
    let record_out = workspace.xtask(&[
        "gate",
        "t3",
        "record-green",
        "--records",
        records.to_str().unwrap(),
        "--commit",
        &good_sha,
    ]);
    assert_eq!(record_out.code, 0, "{}", record_out.stderr);

    // Deterministic single-test probe: passes iff `state.txt` equals `ok`.
    let deterministic_probe = "test \"$(cat state.txt)\" = ok";
    let out = workspace.xtask(&[
        "t3-triage",
        "--runner",
        "nextest",
        "--test",
        "goodfetch-engine::it parser::boundary_case",
        "--records",
        records.to_str().unwrap(),
        "--test-command",
        deterministic_probe,
        "--local-only",
        "--json",
    ]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);

    let report: Value = serde_json::from_str(&out.stdout).expect("valid JSON report");
    assert_eq!(report["outcome"], "deterministic-regression");
    assert_eq!(report["bisect_skipped"], false);
    assert_eq!(report["passed"], 0);
    assert_eq!(report["failed"], 5);
    assert_eq!(report["culprit_commit"], culprit_sha);
    assert_eq!(report["introducing_pr"], 102);
    assert_eq!(report["mandatory_action"], "priority-fix-forward");

    // Safety/durability regression recommends full PR revert.
    let safety_out = workspace.xtask(&[
        "t3-triage",
        "--runner",
        "nextest",
        "--test",
        "goodfetch-engine::it audit_chain::tamper_detection",
        "--records",
        records.to_str().unwrap(),
        "--test-command",
        deterministic_probe,
        "--local-only",
        "--json",
    ]);
    assert_eq!(safety_out.code, 0, "stderr: {}", safety_out.stderr);
    let safety_report: Value = serde_json::from_str(&safety_out.stdout).expect("valid JSON report");
    assert_eq!(safety_report["culprit_commit"], culprit_sha);
    assert_eq!(safety_report["mandatory_action"], "full-revert");
}
