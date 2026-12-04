//! Tests for the private fuzzing repository workflows, crash deduplication
//! (private issue vs security advisory draft), and read-only private gates App
//! reader (spec #130, issue 320; ADR 0067).

use std::ffi::OsStr;
use std::path::Path;

use rstest::rstest;

use crate::common::github::GitHub;
use crate::common::workspace::Workspace;

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
}

#[rstest]
#[case::push("fuzz-push.yml", "build-and-fuzz", "report", "--budget-seconds 600")]
#[case::nightly(
    "fuzz-nightly.yml",
    "build-and-fuzz",
    "report",
    "--budget-seconds 3600"
)]
#[case::corpus(
    "fuzz-corpus.yml",
    "build-and-minimize",
    "store",
    "minimize --out target/fuzz-out"
)]
fn private_fuzz_workflows_isolate_zero_permission_untrusted_execution_from_reporting(
    #[case] file: &str,
    #[case] untrusted_job: &str,
    #[case] privileged_job: &str,
    #[case] expected_command: &str,
) {
    let text = std::fs::read_to_string(repo_root().join("ci/private-fuzz/workflows").join(file))
        .expect("read private fuzz workflow");

    assert!(
        text.contains("@sha256:458b145eb2406e832adc9c9536d487c5d264401a4ce63adbeced3fe91292616c"),
        "{file} must pin a real container image by SHA-256 digest"
    );
    assert!(
        !text.contains("0000000000000000000000000000000000000000000000000000000000000001"),
        "{file} must not contain placeholder digests"
    );
    assert!(
        text.contains("--network=none"),
        "{file} must run fuzz targets under ADR 0043 egress deny"
    );
    assert!(
        text.contains("permissions: {}"),
        "{file} must declare empty top-level and untrusted-job permissions"
    );
    assert!(
        text.contains("persist-credentials: false"),
        "{file} must check out without credentials in the untrusted job"
    );
    assert!(
        !text.contains("secrets."),
        "{file} must not pass secrets into untrusted fuzzing"
    );
    assert!(
        text.contains(&format!("  {untrusted_job}:")),
        "{file} must define {untrusted_job}"
    );
    assert!(
        text.contains(&format!("  {privileged_job}:")),
        "{file} must split storage/reporting into {privileged_job}"
    );
    assert!(
        text.contains(expected_command),
        "{file} must invoke supported command `{expected_command}`"
    );
    assert!(
        text.contains("target/fuzz-out/"),
        "{file} must upload from real output path target/fuzz-out/"
    );
}

#[test]
fn fuzz_push_workflow_checks_out_target_commit_and_reports_via_xtask() {
    let text = std::fs::read_to_string(repo_root().join("ci/private-fuzz/workflows/fuzz-push.yml"))
        .expect("read fuzz-push.yml");

    assert!(text.contains("ref: ${{ inputs.commit || github.event.client_payload.commit }}"));
    assert!(text.contains("xtask -- release fuzz-report"));
    assert!(text.contains("goodfetch/goodfetch-fuzzing"));
}

#[test]
fn fuzz_report_opens_private_issue_and_ignores_pull_requests() {
    let workspace = Workspace::from_fixture("empty");
    let github = GitHub::serving(&[
        (
            "GET /repos/goodfetch/goodfetch-fuzzing/issues?state=open&per_page=100&page=1",
            r#"[{"number":9,"title":"PR mentioning [fuzz-sig:sig-abc123]","body":"","pull_request":{}}]"#,
        ),
        (
            "POST /repos/goodfetch/goodfetch-fuzzing/issues",
            r#"{"number":42}"#,
        ),
    ]);

    let outcome = workspace.xtask_with_env(
        &[
            "release",
            "fuzz-report",
            "--api-url",
            github.url(),
            "--repository",
            "goodfetch/goodfetch-fuzzing",
            "--target",
            "protocol_frame",
            "--signature",
            "sig-abc123",
            "--summary",
            "panic at frame.rs:99",
        ],
        &[("GITHUB_TOKEN", OsStr::new("fake-fuzz-token"))],
    );

    assert_eq!(
        outcome.code, 0,
        "stdout: {}\nstderr: {}",
        outcome.stdout, outcome.stderr
    );
    assert!(
        outcome
            .stdout
            .contains("opened private issue goodfetch/goodfetch-fuzzing#42"),
        "{}",
        outcome.stdout
    );
    let writes = github.writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].method, "POST");
    assert_eq!(writes[0].path, "/repos/goodfetch/goodfetch-fuzzing/issues");
    assert!(writes[0].body.contains("[fuzz-sig:sig-abc123]"));
    assert_eq!(
        writes[0].authorization.as_deref(),
        Some("Bearer fake-fuzz-token")
    );
}

#[test]
fn fuzz_report_joins_existing_private_issue_via_comment() {
    let workspace = Workspace::from_fixture("empty");
    let github = GitHub::serving(&[
        (
            "GET /repos/goodfetch/goodfetch-fuzzing/issues?state=open&per_page=100&page=1",
            r#"[{"number":42,"title":"Crash in protocol_frame [fuzz-sig:sig-abc123]","body":""}]"#,
        ),
        (
            "POST /repos/goodfetch/goodfetch-fuzzing/issues/42/comments",
            r#"{"id":7}"#,
        ),
    ]);

    let outcome = workspace.xtask_with_env(
        &[
            "release",
            "fuzz-report",
            "--api-url",
            github.url(),
            "--repository",
            "goodfetch/goodfetch-fuzzing",
            "--target",
            "protocol_frame",
            "--signature",
            "sig-abc123",
            "--summary",
            "reproduced on nightly",
        ],
        &[("GITHUB_TOKEN", OsStr::new("fake-fuzz-token"))],
    );

    assert_eq!(
        outcome.code, 0,
        "stdout: {}\nstderr: {}",
        outcome.stdout, outcome.stderr
    );
    assert!(
        outcome
            .stdout
            .contains("joined private issue goodfetch/goodfetch-fuzzing#42"),
        "{}",
        outcome.stdout
    );
    let writes = github.writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].method, "POST");
    assert_eq!(
        writes[0].path,
        "/repos/goodfetch/goodfetch-fuzzing/issues/42/comments"
    );
}

#[test]
fn fuzz_report_opens_advisory_draft_with_vulnerabilities_after_publication() {
    let workspace = Workspace::from_fixture("empty");
    let github = GitHub::serving(&[
        (
            "GET /repos/goodfetch/goodfetch/security-advisories?state=draft&per_page=100&page=1",
            "[]",
        ),
        (
            "POST /repos/goodfetch/goodfetch/security-advisories",
            r#"{"ghsa_id":"GHSA-1111-2222-3333"}"#,
        ),
    ]);

    let outcome = workspace.xtask_with_env(
        &[
            "release",
            "fuzz-report",
            "--api-url",
            github.url(),
            "--repository",
            "goodfetch/goodfetch",
            "--target",
            "html_clean",
            "--signature",
            "sig-pub999",
            "--summary",
            "OOB read",
            "--published",
        ],
        &[("GITHUB_TOKEN", OsStr::new("fake-fuzz-token"))],
    );

    assert_eq!(
        outcome.code, 0,
        "stdout: {}\nstderr: {}",
        outcome.stdout, outcome.stderr
    );
    assert!(
        outcome
            .stdout
            .contains("opened advisory draft GHSA-1111-2222-3333"),
        "{}",
        outcome.stdout
    );
    let writes = github.writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].method, "POST");
    assert_eq!(
        writes[0].path,
        "/repos/goodfetch/goodfetch/security-advisories"
    );
    let body: serde_json::Value =
        serde_json::from_str(&writes[0].body).expect("parse advisory POST JSON");
    assert!(
        body["vulnerabilities"]
            .as_array()
            .is_some_and(|list| !list.is_empty()),
        "GitHub advisory POST must include required vulnerabilities array: {body}"
    );
}

#[test]
fn fuzz_report_joins_existing_advisory_draft_via_patch() {
    let workspace = Workspace::from_fixture("empty");
    let github = GitHub::serving(&[
        (
            "GET /repos/goodfetch/goodfetch/security-advisories?state=draft&per_page=100&page=1",
            r#"[{"ghsa_id":"GHSA-1111-2222-3333","summary":"Fuzz crash in html_clean [fuzz-sig:sig-pub999]","description":"Initial report"}]"#,
        ),
        (
            "PATCH /repos/goodfetch/goodfetch/security-advisories/GHSA-1111-2222-3333",
            r#"{"ghsa_id":"GHSA-1111-2222-3333"}"#,
        ),
    ]);

    let outcome = workspace.xtask_with_env(
        &[
            "release",
            "fuzz-report",
            "--api-url",
            github.url(),
            "--repository",
            "goodfetch/goodfetch",
            "--target",
            "html_clean",
            "--signature",
            "sig-pub999",
            "--summary",
            "reproduced on 2026-11-29",
            "--published",
        ],
        &[("GITHUB_TOKEN", OsStr::new("fake-fuzz-token"))],
    );

    assert_eq!(
        outcome.code, 0,
        "stdout: {}\nstderr: {}",
        outcome.stdout, outcome.stderr
    );
    assert!(
        outcome
            .stdout
            .contains("joined advisory draft GHSA-1111-2222-3333"),
        "{}",
        outcome.stdout
    );
    let writes = github.writes();
    assert_eq!(
        writes.len(),
        1,
        "must PATCH existing draft, never POST a duplicate"
    );
    assert_eq!(writes[0].method, "PATCH");
    assert_eq!(
        writes[0].path,
        "/repos/goodfetch/goodfetch/security-advisories/GHSA-1111-2222-3333"
    );
    assert!(writes[0].body.contains("Initial report"));
    assert!(writes[0].body.contains("reproduced on 2026-11-29"));
}

#[test]
fn private_gates_passes_candidate_when_private_component_run_succeeded() {
    let workspace = Workspace::from_fixture("empty");
    let github = GitHub::serving(&[(
        "GET /repos/goodfetch/goodfetch-private/actions/runs?head_sha=deadbeef&per_page=100&page=1",
        r#"{"total_count":1,"workflow_runs":[{"status":"completed","conclusion":"success"}]}"#,
    )]);

    let outcome = workspace.xtask_with_env(
        &[
            "release",
            "private-gates",
            "--api-url",
            github.url(),
            "--commit",
            "deadbeef",
            "--stage",
            "candidate",
        ],
        &[("GOODFETCH_PRIVATE_GATES_TOKEN", OsStr::new("app-ro-token"))],
    );

    assert_eq!(
        outcome.code, 0,
        "stdout: {}\nstderr: {}",
        outcome.stdout, outcome.stderr
    );
    assert_eq!(
        outcome.stdout.trim(),
        "PASS: private gates allow commit deadbeef"
    );
    assert!(
        github.writes().is_empty(),
        "private-gates must be strictly read-only"
    );
}

/// Covers: story:4-93
#[test]
fn private_gates_passes_patch_even_when_fuzz_crash_is_open() {
    let workspace = Workspace::from_fixture("empty");
    let github = GitHub::serving(&[(
        "GET /repos/goodfetch/goodfetch-private/actions/runs?head_sha=feedface&per_page=100&page=1",
        r#"{"total_count":1,"workflow_runs":[{"status":"completed","conclusion":"success"}]}"#,
    )]);

    let outcome = workspace.xtask_with_env(
        &[
            "release",
            "private-gates",
            "--api-url",
            github.url(),
            "--commit",
            "feedface",
            "--stage",
            "patch",
        ],
        &[("GOODFETCH_PRIVATE_GATES_TOKEN", OsStr::new("app-ro-token"))],
    );

    assert_eq!(
        outcome.code, 0,
        "patches are not held by open fuzz crashes so fixes can ship:\nstdout: {}\nstderr: {}",
        outcome.stdout, outcome.stderr
    );
    assert_eq!(github.writes(), Vec::new());
}

/// Covers: story:4-93
#[test]
fn private_gates_holds_minor_promotion_on_open_fuzz_crash_without_leaking_reason() {
    let workspace = Workspace::from_fixture("empty");
    let github = GitHub::serving(&[
        (
            "GET /repos/goodfetch/goodfetch-private/actions/runs?head_sha=cafebabe&per_page=100&page=1",
            r#"{"total_count":1,"workflow_runs":[{"status":"completed","conclusion":"success"}]}"#,
        ),
        (
            "GET /repos/goodfetch/goodfetch-fuzzing/issues?state=open&per_page=100&page=1",
            r#"[{"title":"Crash in protocol_frame (open fuzz crash #42)","labels":[{"name":"fuzz-crash"}]}]"#,
        ),
    ]);

    let outcome = workspace.xtask_with_env(
        &[
            "release",
            "private-gates",
            "--api-url",
            github.url(),
            "--commit",
            "cafebabe",
            "--stage",
            "minor-promotion",
        ],
        &[("GOODFETCH_PRIVATE_GATES_TOKEN", OsStr::new("app-ro-token"))],
    );

    assert_ne!(outcome.code, 0, "open fuzz crash must hold minor promotion");
    assert_eq!(
        outcome.stdout.trim(),
        "HOLD: private gates hold commit cafebabe"
    );
    assert!(
        !outcome.stdout.contains("open fuzz crash #42")
            && !outcome.stderr.contains("open fuzz crash #42"),
        "ADR 0067 forbids leaking hold reasons to public logs:\nstdout: {}\nstderr: {}",
        outcome.stdout,
        outcome.stderr
    );
    assert!(
        !outcome.stdout.contains("protocol_frame") && !outcome.stderr.contains("protocol_frame"),
        "ADR 0067 forbids naming the crashing fuzz target in public logs"
    );
    assert!(
        github.writes().is_empty(),
        "private-gates must never post statuses or checks on public commits"
    );
}

#[test]
fn private_gates_holds_minor_promotion_on_open_draft_advisory_without_leaking_id() {
    let workspace = Workspace::from_fixture("empty");
    let github = GitHub::serving(&[
        (
            "GET /repos/goodfetch/goodfetch-private/actions/runs?head_sha=0123abcd&per_page=100&page=1",
            r#"{"total_count":1,"workflow_runs":[{"status":"completed","conclusion":"success"}]}"#,
        ),
        (
            "GET /repos/goodfetch/goodfetch-fuzzing/issues?state=open&per_page=100&page=1",
            "[]",
        ),
        (
            "GET /repos/goodfetch/goodfetch/security-advisories?state=draft&per_page=100&page=1",
            r#"[{"ghsa_id":"GHSA-9999-8888-7777"}]"#,
        ),
    ]);

    let outcome = workspace.xtask_with_env(
        &[
            "release",
            "private-gates",
            "--api-url",
            github.url(),
            "--commit",
            "0123abcd",
            "--stage",
            "minor-promotion",
        ],
        &[("GOODFETCH_PRIVATE_GATES_TOKEN", OsStr::new("app-ro-token"))],
    );

    assert_ne!(
        outcome.code, 0,
        "open draft advisory must hold minor promotion"
    );
    assert_eq!(
        outcome.stdout.trim(),
        "HOLD: private gates hold commit 0123abcd"
    );
    assert!(
        !outcome.stdout.contains("GHSA-9999-8888-7777")
            && !outcome.stderr.contains("GHSA-9999-8888-7777"),
        "public logs must never leak advisory IDs"
    );
    assert_eq!(github.writes(), Vec::new());
}

#[test]
fn private_gates_refuses_missing_token_environment_variable() {
    let workspace = Workspace::from_fixture("empty");

    let outcome = workspace.xtask(&[
        "release",
        "private-gates",
        "--commit",
        "deadbeef",
        "--stage",
        "candidate",
    ]);

    assert_ne!(outcome.code, 0);
    assert!(
        outcome.stderr.contains("GOODFETCH_PRIVATE_GATES_TOKEN"),
        "{}",
        outcome.stderr
    );
}
