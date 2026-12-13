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

use std::path::Path;
use std::process::Command;

use serde_json::Value;

use crate::affected::repository;
use crate::common::github::GitHub;
use crate::common::workspace::Workspace;

/// Creates a synthetic repository whose `main` branch has a known-good
/// baseline (`c0`) followed by three true first-parent merge commits:
/// - Merge #101 (keeps `state.txt = ok`)
/// - Merge #102 (introduces deterministic regression: `state.txt = broken`)
/// - Merge #103 (unrelated follow-up, still broken)
///
/// Returns `(workspace, records_dir, good_sha, culprit_merge_sha)` where
/// `records_dir` sits outside `workspace` and already holds a canonical
/// `record-green` entry recorded while `HEAD == good_sha` on a clean tree.
fn synthetic_merge_history() -> (Workspace, tempfile::TempDir, String, String) {
    let workspace = repository();
    workspace.git(&["switch", "--quiet", "main"]);
    workspace.write("state.txt", b"ok\n");
    workspace.git(&["add", "state.txt"]);
    workspace.git(&["commit", "--quiet", "-m", "baseline green T3"]);
    let good_sha = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let records_dir = tempfile::tempdir().unwrap();
    let record_out = workspace.xtask(&[
        "gate",
        "t3",
        "record-green",
        "--records",
        records_dir.path().to_str().unwrap(),
        "--commit",
        &good_sha,
    ]);
    assert_eq!(record_out.code, 0, "{}", record_out.stderr);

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

    (workspace, records_dir, good_sha, merge_102)
}

#[test]
fn nondeterministic_fixture_is_classified_flaky_files_issue_and_skips_bisect() {
    let (workspace, records_dir, _good_sha, _culprit) = synthetic_merge_history();
    let records = records_dir.path();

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
fn all_passing_replays_classify_as_not_reproduced_without_quarantine_or_issue() {
    let (workspace, records_dir, _good_sha, _culprit) = synthetic_merge_history();
    let records = records_dir.path();

    // Every replay passes -> must classify as `not-reproduced`, NOT `flaky`,
    // emit no flaky-test issue and leave quarantine.toml untouched, while
    // populating a ready-to-run manual quarantine-triage hint (`X-23`, #4527).
    let phase_env_path = workspace.path().join("phase-env.json");
    std::fs::write(&phase_env_path, r#"{"order_seed": 123456789}"#).unwrap();
    let seed_probe = "test \"$GOODFETCH_FLAKE_CHECK_ITERATION\" != 1 || test \"$GOODFETCH_ORDER_SEED\" = 123456789";
    let out = workspace.xtask(&[
        "t3-triage",
        "--runner",
        "nextest",
        "--test",
        "goodfetch-engine::it env_only::passes_isolated",
        "--records",
        records.to_str().unwrap(),
        "--test-command",
        seed_probe,
        "--phase-env",
        phase_env_path.to_str().unwrap(),
        "--local-only",
        "--json",
    ]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);

    let report: Value = serde_json::from_str(&out.stdout).expect("valid JSON report");
    assert_eq!(report["outcome"], "not-reproduced");
    assert_eq!(report["bisect_skipped"], true);
    assert_eq!(report["passed"], 5);
    assert_eq!(report["failed"], 0);
    assert_eq!(
        report["quarantine_command"],
        "just quarantine-triage nextest \"goodfetch-engine::it env_only::passes_isolated\" <flaky-test-issue-number> --evidence \"failed in T3, 5/5 passed in isolated replay\" --write"
    );
    assert!(report["flaky_issue_action"].is_null());
    assert!(report["mandatory_action"].is_null());
    assert!(
        !workspace.path().join("quarantine.toml").exists(),
        "NotReproduced must never mutate quarantine.toml automatically"
    );
    assert!(
        report["note"]
            .as_str()
            .is_some_and(|note| note.contains("environment mismatch")),
        "expected environment mismatch warning in note: {report}"
    );
}

#[test]
fn not_reproduced_surfaces_mandatory_action_when_results_store_has_same_tree_flake() {
    let (workspace, records_dir, _good_sha, _culprit) = synthetic_merge_history();
    let records = records_dir.path();

    // Seed local results store with both a pass and a fail on the same tree.
    let results_store = workspace.path().join("results-store");
    let junit_pass = workspace.path().join("junit-pass/nextest.xml");
    let junit_fail = workspace.path().join("junit-fail/nextest.xml");
    std::fs::create_dir_all(junit_pass.parent().unwrap()).unwrap();
    std::fs::create_dir_all(junit_fail.parent().unwrap()).unwrap();
    std::fs::write(
        &junit_pass,
        "<testsuites tests=\"1\" failures=\"0\"><testsuite name=\"goodfetch-engine::it\"><testcase name=\"env_only::passes_isolated\" time=\"0.01\"/></testsuite></testsuites>\n",
    )
    .unwrap();
    std::fs::write(
        &junit_fail,
        "<testsuites tests=\"1\" failures=\"1\"><testsuite name=\"goodfetch-engine::it\"><testcase name=\"env_only::passes_isolated\" time=\"0.01\"><failure message=\"boom\"/></testcase></testsuite></testsuites>\n",
    )
    .unwrap();
    for (status, junit) in [("pass", &junit_pass), ("fail", &junit_fail)] {
        let ingest = workspace.xtask(&[
            "results",
            "ingest",
            "--local",
            "--store",
            results_store.to_str().unwrap(),
            "--form",
            "t3",
            "--status",
            status,
            "--junit",
            junit.to_str().unwrap(),
        ]);
        assert_eq!(ingest.code, 0, "ingest {status} failed: {}", ingest.stderr);
    }

    let out = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "t3-triage",
            "--runner",
            "nextest",
            "--test",
            "goodfetch-engine::it env_only::passes_isolated",
            "--records",
            records.to_str().unwrap(),
            "--test-command",
            "true",
            "--local-only",
            "--json",
        ])
        .env("GOODFETCH_RESULTS_DIR", &results_store)
        .current_dir(workspace.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let report: Value =
        serde_json::from_slice(&out.stdout).expect("valid JSON report for historical flake");
    assert_eq!(report["outcome"], "not-reproduced");
    assert_eq!(report["bisect_skipped"], true);
    assert_eq!(report["passed"], 5);
    assert_eq!(report["failed"], 0);
    assert_eq!(
        report["quarantine_command"],
        "just quarantine-triage nextest \"goodfetch-engine::it env_only::passes_isolated\" <flaky-test-issue-number> --evidence \"failed in T3, 5/5 passed in isolated replay\" --write"
    );
    assert_eq!(report["mandatory_action"], "manual-quarantine-triage");
    assert!(report["flaky_issue_action"].is_null());
}

#[test]
fn deterministic_regression_bisects_to_exact_introducing_first_parent_merge_commit() {
    let (workspace, records_dir, _good_sha, culprit_sha) = synthetic_merge_history();
    let records = records_dir.path();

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

const TEST_KEY_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn checkpoint_cli(
    workspace: &Workspace,
    subcmd: &str,
    records: &str,
    key: &str,
    head: &str,
    extra: &[&str],
) -> crate::common::workspace::Outcome {
    let mut args = vec![
        "gate",
        "phase-checkpoint",
        subcmd,
        "--records",
        records,
        "--key",
        key,
        "--head",
        head,
        "--mode",
        "quiet-window",
        "--phase",
        "daemon-soak",
        "--host",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ];
    args.extend_from_slice(extra);
    workspace.xtask(&args)
}

#[test]
fn phase_checkpoint_cli_enforces_same_commit_no_resume_tamper_and_junit_restore() {
    let workspace = repository();
    workspace.git(&["switch", "--quiet", "main"]);
    workspace.write("file.txt", b"v1\n");
    workspace.git(&["add", "file.txt"]);
    workspace.git(&["commit", "--quiet", "-m", "c1"]);
    let c1 = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let external = tempfile::tempdir().unwrap();
    let records = external.path().join("records");
    let records_s = records.to_str().unwrap().to_owned();
    let key_path = external.path().join("gate.key");
    std::fs::write(&key_path, format!("{TEST_KEY_HEX}\n")).unwrap();
    let key_s = key_path.to_str().unwrap().to_owned();

    let junit_src = external.path().join("t3-junit/daemon-soak");
    std::fs::create_dir_all(&junit_src).unwrap();
    let xml = "<testsuites tests=\"1\" failures=\"0\"><testsuite name=\"goodfetch-foxhound::it\"><testcase name=\"soak::stable\" time=\"0.1\"/></testsuite></testsuites>\n";
    std::fs::write(junit_src.join("nextest-t3.xml"), xml).unwrap();
    let junit_src_s = junit_src.to_str().unwrap().to_owned();

    let rec = checkpoint_cli(
        &workspace,
        "record",
        &records_s,
        &key_s,
        &c1,
        &["--now", "1800000000", "--junit-dir", &junit_src_s],
    );
    assert_eq!(rec.code, 0, "stderr: {}", rec.stderr);
    assert!(rec.stdout.contains("recorded=true"), "{}", rec.stdout);

    // Same commit hits and restores JUnit XML.
    let restored = external.path().join("restored/daemon-soak");
    let restored_s = restored.to_str().unwrap().to_owned();
    let hit = checkpoint_cli(
        &workspace,
        "check",
        &records_s,
        &key_s,
        &c1,
        &["--now", "1800000060", "--restore-junit", &restored_s],
    );
    assert_eq!(hit.code, 0, "stderr: {}", hit.stderr);
    assert!(
        hit.stdout.contains("hit=true") && hit.stdout.contains("restored_junit_files=1"),
        "{}",
        hit.stdout
    );
    assert!(restored.join("nextest-t3.xml").is_file());

    // --no-resume bypasses checkpoint hit.
    let bypassed = checkpoint_cli(
        &workspace,
        "check",
        &records_s,
        &key_s,
        &c1,
        &["--now", "1800000060", "--no-resume"],
    );
    assert_eq!(bypassed.code, 0, "stderr: {}", bypassed.stderr);
    assert!(bypassed.stdout.contains("hit=false"), "{}", bypassed.stdout);

    // Tampered checkpoint ledger fails closed with non-zero exit.
    let ledger = records.join(format!("t3-checkpoints/{c1}--aaaaaaaaaaaaaaaa.tsv"));
    let mut raw = std::fs::read_to_string(&ledger).unwrap();
    raw.push_str("checkpoint\tforged\tbadmac\n");
    std::fs::write(&ledger, raw).unwrap();
    let tampered = checkpoint_cli(
        &workspace,
        "check",
        &records_s,
        &key_s,
        &c1,
        &["--now", "1800000060"],
    );
    assert_ne!(tampered.code, 0, "tampered ledger must fail closed");

    // New commit NEVER reuses prior commit's checkpoint.
    workspace.write("unrelated.txt", b"v2\n");
    workspace.git(&["add", "unrelated.txt"]);
    workspace.git(&["commit", "--quiet", "-m", "c2"]);
    let c2 = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let cross = checkpoint_cli(
        &workspace,
        "check",
        &records_s,
        &key_s,
        &c2,
        &["--now", "1800000120"],
    );
    assert_eq!(cross.code, 0, "stderr: {}", cross.stderr);
    assert!(cross.stdout.contains("hit=false"), "{}", cross.stdout);
}

fn synthetic_two_crate_workspace() -> (Workspace, String, String, String) {
    let ws = Workspace::from_fixture("empty");
    ws.write(
        "Cargo.toml",
        b"[workspace]\nmembers = [\"crates/crate-a\", \"crates/crate-b\"]\nresolver = \"2\"\n",
    );
    for (name, val) in [("crate-a", 1_u32), ("crate-b", 2_u32)] {
        ws.write(
            &format!("crates/{name}/Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n")
                .as_bytes(),
        );
        ws.write(
            &format!("crates/{name}/src/lib.rs"),
            format!("pub fn val() -> u32 {{ {val} }}\n").as_bytes(),
        );
    }
    ws.write(".gitignore", b"/target\n/records\n/gate.key\n");
    ws.git(&["init", "-q", "-b", "main"]);
    ws.git(&["config", "user.email", "test@goodfetch.dev"]);
    ws.git(&["config", "user.name", "Test User"]);
    ws.git(&["add", "-A"]);
    ws.git(&["commit", "-q", "-m", "initial workspace"]);
    let head = ws.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let records_s = ws.path().join("records").to_str().unwrap().to_owned();
    let key_path = ws.path().join("gate.key");
    std::fs::write(&key_path, format!("{TEST_KEY_HEX}\n")).unwrap();
    let key_s = key_path.to_str().unwrap().to_owned();
    (ws, head, records_s, key_s)
}

fn t3_phase_cli(
    ws: &Workspace,
    subcmd: &str,
    records: &str,
    key: &str,
    head: &str,
    extra: &[&str],
) -> crate::common::workspace::Outcome {
    let mut args = vec![
        "gate",
        "t3",
        subcmd,
        "--records",
        records,
        "--key",
        key,
        "--head",
        head,
        "--phase",
        "nextest-t3",
        "--host",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    ];
    args.extend_from_slice(extra);
    ws.xtask(&args)
}

#[test]
fn t3_deterministic_phase_plan_and_record_resumes_l1_l2_and_audits_fail_to_pass() {
    let (ws, head, records_s, key_s) = synthetic_two_crate_workspace();
    let run_cli = |subcmd: &str, extra: &[&str]| {
        let out = t3_phase_cli(&ws, subcmd, &records_s, &key_s, &head, extra);
        assert_eq!(out.code, 0, "{subcmd} stderr: {}", out.stderr);
        out
    };

    // Attempt 1: crate-a passes, crate-b has t1 PASS and t2 FAIL.
    let junit_1 = ws.path().join("target/t3-junit-a1/nextest-t3");
    std::fs::create_dir_all(&junit_1).unwrap();
    std::fs::write(
        junit_1.join("nextest-t3.xml"),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites tests=\"3\" failures=\"1\" errors=\"0\">\n  <testsuite name=\"crate-a::it\" tests=\"1\" failures=\"0\" errors=\"0\"><testcase name=\"ok_a\" time=\"0.01\"/></testsuite>\n  <testsuite name=\"crate-b::it\" tests=\"2\" failures=\"1\" errors=\"0\"><testcase name=\"t1\" time=\"0.01\"/><testcase name=\"t2\" time=\"0.02\"><failure message=\"boom\"/></testcase></testsuite>\n</testsuites>\n",
    )
    .unwrap();
    let junit_1_s = junit_1.to_str().unwrap().to_owned();
    let rec1 = run_cli(
        "phase-record",
        &[
            "--exit-status",
            "100",
            "--now",
            "1800000000",
            "--junit-dir",
            &junit_1_s,
        ],
    );
    assert!(rec1.stdout.contains("l1_recorded=1") && rec1.stdout.contains("l2_recorded=2"));

    // Attempt 2 plan: crate-a hits L1, crate-b skips already-passed t1.
    let junit_2 = ws.path().join("target/t3-junit-a2/nextest-t3");
    let junit_2_s = junit_2.to_str().unwrap().to_owned();
    let plan2 = run_cli(
        "phase-plan",
        &["--now", "1800000060", "--restore-junit", &junit_2_s],
    );
    for needle in [
        "action=run",
        "reused=1",
        "missing=1",
        "missing_crates=crate-b",
        "resume_exclude_expr=not ((binary_id(=crate-b::it) & test(=t1)))",
        "restored_junit_files=1",
    ] {
        assert!(
            plan2.stdout.contains(needle),
            "missing {needle}: {}",
            plan2.stdout
        );
    }

    // Attempt 2 passes crate-b::it t2 -> ADR 0064 FAIL -> PASS audit + blocks L1 promotion.
    std::fs::write(
        junit_2.join("nextest-t3.xml"),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites tests=\"1\" failures=\"0\" errors=\"0\"><testsuite name=\"crate-b::it\" tests=\"1\" failures=\"0\" errors=\"0\"><testcase name=\"t2\" time=\"0.01\"/></testsuite></testsuites>\n",
    )
    .unwrap();
    let rec2 = run_cli(
        "phase-record",
        &[
            "--exit-status",
            "0",
            "--crates",
            "crate-b",
            "--now",
            "1800000120",
            "--junit-dir",
            &junit_2_s,
        ],
    );
    assert!(
        rec2.stderr
            .contains("warning[adr-0064-resume-fail-to-pass]")
    );
    assert!(rec2.stdout.contains("fail_to_pass=1") && rec2.stdout.contains("l1_recorded=0"));
    assert!(ws.path().join("records/resume-audit.tsv").is_file());

    // Attempt 3 plan: both crates reuse (L1 + L2) and restore raw audit JUnits for junit-scan.
    let junit_3 = ws.path().join("target/t3-junit-a3/nextest-t3");
    let junit_3_s = junit_3.to_str().unwrap().to_owned();
    let plan3 = run_cli(
        "phase-plan",
        &["--now", "1800000180", "--restore-junit", &junit_3_s],
    );
    assert!(plan3.stdout.contains("action=reuse") && plan3.stdout.contains("reused=2"));
    let raw_attempts_dir = junit_3.join("raw-attempts");
    assert!(
        raw_attempts_dir.is_dir()
            && std::fs::read_dir(&raw_attempts_dir)
                .unwrap()
                .any(|slug_entry| {
                    let slug_path = slug_entry.unwrap().path();
                    slug_path.is_dir()
                        && std::fs::read_dir(&slug_path).unwrap().any(|f| {
                            f.unwrap()
                                .file_name()
                                .to_string_lossy()
                                .starts_with("nextest-attempt-")
                        })
                }),
        "expected raw-attempts/<slug>/nextest-attempt-*.xml under {}",
        junit_3.display()
    );

    // --no-resume forces fresh execution.
    let no_resume = run_cli("phase-plan", &["--now", "1800000180", "--no-resume"]);
    assert!(no_resume.stdout.contains("action=run") && no_resume.stdout.contains("reused=0"));
}

#[test]
fn t3_run_script_dry_run_honors_no_resume_flag_and_env() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let script = repo_root.join("ci/t3-run.sh");
    let dir = tempfile::tempdir().unwrap();
    let records = dir.path().join("records");
    let lock_path = dir.path().join("host.lock");

    let run = |extra_args: &[&str], env_no_resume: Option<&str>| {
        let mut cmd = Command::new(&script);
        cmd.args([
            "--dry-run",
            "--allow-non-main",
            "--stress-base",
            "HEAD~1",
            "--records",
        ])
        .arg(&records)
        .args(extra_args)
        .current_dir(repo_root)
        .env("GOODFETCH_GATE_MIN_FREE_GB", "1")
        .env("GOODFETCH_QUIET_SHARE_LOCK", &lock_path)
        .env_remove("GOODFETCH_QUIET_SHARE_LOCK_HELD")
        .env_remove("GOODFETCH_GATE_NO_RESUME");
        if let Some(val) = env_no_resume {
            cmd.env("GOODFETCH_GATE_NO_RESUME", val);
        }
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            out.status.success(),
            "t3-run dry-run failed:\n{stdout}\n{stderr}"
        );
        stdout
    };

    let enabled = run(&[], None);
    assert!(
        enabled.contains("Resume: enabled"),
        "expected resume enabled by default:\n{enabled}"
    );

    let via_flag = run(&["--no-resume"], None);
    assert!(
        via_flag.contains("Resume: disabled (--no-resume)"),
        "expected --no-resume to disable resume:\n{via_flag}"
    );

    let via_env = run(&[], Some("1"));
    assert!(
        via_env.contains("Resume: disabled (--no-resume)"),
        "expected GOODFETCH_GATE_NO_RESUME=1 to disable resume:\n{via_env}"
    );
}

#[test]
fn t3_run_sources_output_value_and_parses_phase_plan_and_checkpoint_outputs() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let t3_script = std::fs::read_to_string(repo_root.join("ci/t3-run.sh")).unwrap();
    assert!(
        t3_script.contains("source \"$here/output-value.sh\""),
        "ci/t3-run.sh must source ci/output-value.sh instead of executing it"
    );
    assert!(
        !t3_script.contains("\noutput_value() {"),
        "ci/t3-run.sh must not define a shadowing output_value() wrapper"
    );
    for (idx, line) in t3_script.lines().enumerate() {
        assert!(
            !line.contains("output_value \"$"),
            "ci/t3-run.sh:{} passes output before key; ci/output-value.sh takes `output_value <key> <output>`: {line}",
            idx + 1
        );
    }

    let probe = format!(
        concat!(
            "set -euo pipefail\n",
            "source \"{}/ci/output-value.sh\"\n",
            "plan_out=$'action=run\\nreused=1\\nmissing=1\\nrestored_junit_files=1\\nmissing_crates=crate-b\\nresume_exclude_expr=not (test(=t1))\\nreason=1 uncached'\n",
            "test \"$(output_value action \"$plan_out\")\" = \"run\"\n",
            "test \"$(output_value missing_crates \"$plan_out\")\" = \"crate-b\"\n",
            "test \"$(output_value resume_exclude_expr \"$plan_out\")\" = \"not (test(=t1))\"\n",
            "test \"$(output_value reason \"$plan_out\")\" = \"1 uncached\"\n",
            "ck_miss=$'hit=false\\nreason=no checkpoint recorded'\n",
            "ck_hit=$(output_value hit \"$ck_miss\")\n",
            "test \"$ck_hit\" = \"false\"\n",
            "ck_ok=$'hit=true\\nhead=abc\\ntree=def\\nmode=quiet-window\\nphase=counts-deep\\nat=1\\nrestored_junit_files=3'\n",
            "ck_hit=$(output_value hit \"$ck_ok\")\n",
            "test \"$ck_hit\" = \"true\"\n",
            "test \"$(output_value restored_junit_files \"$ck_ok\")\" = \"3\"\n",
        ),
        repo_root.display()
    );
    let out = Command::new("bash").args(["-c", &probe]).output().unwrap();
    assert!(
        out.status.success(),
        "output-value.sh probe failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn seed_conformance_verify_fixture(ws: &Workspace) {
    let listings = ws.path().join("target/t3-listings");
    let p1_junit = ws.path().join("target/t3-junit/nextest-t3");
    let p2_junit = ws.path().join("target/t3-junit/ts-python");
    let case_logs = ws.path().join("target/case-logs");
    for dir in [&listings, &p1_junit, &p2_junit, &case_logs] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let vitest_file = ws.path().join("conformance/mcp/tests/conformance.test.ts");
    let sdk_ts_file = ws.path().join("sdks/typescript/collie/tests/start.test.ts");
    std::fs::write(
        listings.join("vitest.json"),
        serde_json::to_vec(&serde_json::json!([
            {
                "name": "MCP conformance > checks protocol",
                "file": vitest_file,
                "tags": ["hermetic"],
                "mode": "run"
            },
            {
                "name": "Client SDK > starts engine",
                "file": sdk_ts_file,
                "tags": ["hermetic", "client_case/hello"],
                "mode": "run"
            }
        ]))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        listings.join("pytest.json"),
        serde_json::to_vec(&serde_json::json!({
            "tests": [
                {
                    "id": "conformance/mcp/python/tests/test_mcp.py::test_handshake",
                    "client_case": [],
                    "skipped": false
                },
                {
                    "id": "sdks/python/collie/tests/integration/test_start.py::test_hello",
                    "client_case": [{"id": "hello", "mode": "attached"}],
                    "skipped": false
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        p1_junit.join("nextest-t3.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites tests=\"5\" failures=\"0\">\n",
            "  <testsuite name=\"goodfetch-conformance::it\"><testcase name=\"gate::passes\" time=\"0.01\"/></testsuite>\n",
            "  <testsuite name=\"goodfetch-mcp\"><testcase name=\"revisions::ok\" time=\"0.01\"/></testsuite>\n",
            "  <testsuite name=\"goodfetch-collie::it\"><testcase name=\"client_conformance::hello\" time=\"0.01\"/></testsuite>\n",
            "  <testsuite name=\"goodfetch-foxhound::it\"><testcase name=\"client_conformance::crawl\" time=\"0.01\"/></testsuite>\n",
            "  <testsuite name=\"goodfetch-collie-client::it\"><testcase name=\"start::connects\" time=\"0.01\"/></testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();
    std::fs::write(
        p2_junit.join("vitest.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites tests=\"2\" failures=\"0\">\n",
            "  <testsuite name=\"conformance/mcp/tests/conformance.test.ts\">\n",
            "    <testcase classname=\"conformance/mcp/tests/conformance.test.ts\" name=\"MCP conformance &gt; checks protocol\" time=\"0.01\"/>\n",
            "  </testsuite>\n",
            "  <testsuite name=\"sdks/typescript/collie/tests/start.test.ts\">\n",
            "    <testcase classname=\"sdks/typescript/collie/tests/start.test.ts\" name=\"Client SDK &gt; starts engine\" time=\"0.01\"/>\n",
            "  </testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();
    std::fs::write(
        p2_junit.join("pytest.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites tests=\"2\" failures=\"0\">\n",
            "  <testsuite name=\"pytest\">\n",
            "    <testcase classname=\"conformance.mcp.python.tests.test_mcp\" name=\"test_handshake\" time=\"0.01\"/>\n",
            "    <testcase classname=\"sdks.python.collie.tests.integration.test_start\" name=\"test_hello\" time=\"0.01\"/>\n",
            "  </testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();
    let valid_entry = r#"{"case":"hello","capability":"handshake","mode":"attached","platform":{"os":"linux","arch":"x86_64"},"runtime":"rust","checks":[{"name":"the test passed","passed":true}]}"#;
    for file in ["nextest.jsonl", "vitest.jsonl", "pytest.jsonl"] {
        std::fs::write(case_logs.join(file), format!("{valid_entry}\n")).unwrap();
    }
}

#[test]
fn t3_verify_conformance_checks_phases_1_2_junits_and_case_logs() {
    let ws = Workspace::from_fixture("empty");
    seed_conformance_verify_fixture(&ws);

    let verify_args = [
        "gate",
        "t3",
        "verify-conformance",
        "--listings",
        "target/t3-listings",
        "--junit",
        "target/t3-junit/nextest-t3",
        "--junit",
        "target/t3-junit/ts-python",
        "--case-logs",
        "target/case-logs",
        "--require-case-logs",
    ];
    let ok = ws.xtask(&verify_args);
    assert_eq!(
        ok.code, 0,
        "verify-conformance should pass:\nstdout:\n{}\nstderr:\n{}",
        ok.stdout, ok.stderr
    );
    assert!(ok.stdout.contains("verified_conformance_tests=9"));
    assert!(ok.stdout.contains("verified_case_log_entries=3"));

    // A failed check in a case log fails verification.
    let bad_entry = r#"{"case":"hello","capability":"handshake","mode":"attached","platform":{"os":"linux","arch":"x86_64"},"runtime":"rust","checks":[{"name":"the test passed","passed":false}]}"#;
    std::fs::write(
        ws.path().join("target/case-logs/vitest.jsonl"),
        format!("{bad_entry}\n"),
    )
    .unwrap();
    let red = ws.xtask(&verify_args);
    assert_ne!(red.code, 0, "failed case-log check must fail verification");
}

#[test]
fn t3_verify_conformance_rejects_skipped_rust_conformance_tests_and_all_skipped_buckets() {
    let ws = Workspace::from_fixture("empty");
    seed_conformance_verify_fixture(&ws);

    let verify_args = [
        "gate",
        "t3",
        "verify-conformance",
        "--listings",
        "target/t3-listings",
        "--junit",
        "target/t3-junit/nextest-t3",
        "--junit",
        "target/t3-junit/ts-python",
        "--case-logs",
        "target/case-logs",
        "--require-case-logs",
    ];

    // Control #6a (X-08): a Rust conformance bucket containing only Skipped tests
    // must emit `skipped-conformance-test` AND fail bucket satisfaction (`missing-conformance-suite`).
    std::fs::write(
        ws.path().join("target/t3-junit/nextest-t3/nextest-t3.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites tests=\"5\" failures=\"0\">\n",
            "  <testsuite name=\"goodfetch-conformance::it\"><testcase name=\"gate::skipped_only\" time=\"0.01\"><skipped/></testcase></testsuite>\n",
            "  <testsuite name=\"goodfetch-mcp\"><testcase name=\"revisions::ok\" time=\"0.01\"/></testsuite>\n",
            "  <testsuite name=\"goodfetch-collie::it\"><testcase name=\"client_conformance::hello\" time=\"0.01\"/></testsuite>\n",
            "  <testsuite name=\"goodfetch-foxhound::it\"><testcase name=\"client_conformance::crawl\" time=\"0.01\"/></testsuite>\n",
            "  <testsuite name=\"goodfetch-collie-client::it\"><testcase name=\"start::connects\" time=\"0.01\"/></testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();
    let all_skipped = ws.xtask(&verify_args);
    assert_ne!(
        all_skipped.code, 0,
        "all-skipped Rust conformance bucket must fail:\nstdout:\n{}\nstderr:\n{}",
        all_skipped.stdout, all_skipped.stderr
    );
    let combined = format!("{}\n{}", all_skipped.stdout, all_skipped.stderr);
    assert!(
        combined.contains("skipped-conformance-test")
            && combined.contains("goodfetch-conformance::it gate::skipped_only"),
        "expected skipped-conformance-test finding:\n{combined}"
    );
    assert!(
        combined.contains("missing-conformance-suite")
            && combined.contains("goodfetch-conformance::it"),
        "expected missing-conformance-suite finding when zero tests passed:\n{combined}"
    );
    assert!(
        all_skipped.stdout.contains("verified_conformance_tests=8"),
        "skipped test must not count toward verified_conformance_tests:\n{}",
        all_skipped.stdout
    );

    // Even when a bucket also has a passing test, any skipped Rust conformance test
    // still produces a `skipped-conformance-test` finding and fails verification.
    std::fs::write(
        ws.path().join("target/t3-junit/nextest-t3/nextest-t3.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites tests=\"6\" failures=\"0\">\n",
            "  <testsuite name=\"goodfetch-conformance::it\">\n",
            "    <testcase name=\"gate::passes\" time=\"0.01\"/>\n",
            "    <testcase name=\"gate::skipped_sibling\" time=\"0.01\"><skipped/></testcase>\n",
            "  </testsuite>\n",
            "  <testsuite name=\"goodfetch-mcp\"><testcase name=\"revisions::ok\" time=\"0.01\"/></testsuite>\n",
            "  <testsuite name=\"goodfetch-collie::it\"><testcase name=\"client_conformance::hello\" time=\"0.01\"/></testsuite>\n",
            "  <testsuite name=\"goodfetch-foxhound::it\"><testcase name=\"client_conformance::crawl\" time=\"0.01\"/></testsuite>\n",
            "  <testsuite name=\"goodfetch-collie-client::it\"><testcase name=\"start::connects\" time=\"0.01\"/></testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();
    let partial_skipped = ws.xtask(&verify_args);
    assert_ne!(
        partial_skipped.code, 0,
        "skipped Rust conformance test alongside a passing test must fail:\nstdout:\n{}\nstderr:\n{}",
        partial_skipped.stdout, partial_skipped.stderr
    );
    let partial_combined = format!("{}\n{}", partial_skipped.stdout, partial_skipped.stderr);
    assert!(
        partial_combined.contains("skipped-conformance-test")
            && partial_combined.contains("goodfetch-conformance::it gate::skipped_sibling"),
        "expected skipped-conformance-test finding:\n{partial_combined}"
    );
    assert!(
        !partial_combined.contains("missing-conformance-suite"),
        "bucket with a passing test should not emit missing-conformance-suite:\n{partial_combined}"
    );
}

#[test]
fn t3_verify_conformance_requires_exact_vitest_id_and_preserves_quarantine_lookup() {
    let ws = Workspace::from_fixture("empty");
    seed_conformance_verify_fixture(&ws);

    let verify_args = [
        "gate",
        "t3",
        "verify-conformance",
        "--listings",
        "target/t3-listings",
        "--junit",
        "target/t3-junit/nextest-t3",
        "--junit",
        "target/t3-junit/ts-python",
        "--case-logs",
        "target/case-logs",
        "--require-case-logs",
    ];

    // Control #6b (X-08): missing required Vitest conformance test fails with
    // `missing-conformance-test` even when a passing test with the identical
    // bare title exists in another Vitest file, and empty classnames never match.
    std::fs::write(
        ws.path().join("target/t3-junit/ts-python/vitest.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites tests=\"2\" failures=\"0\">\n",
            "  <testsuite name=\"sdks/typescript/other/tests/unrelated.test.ts\">\n",
            "    <testcase classname=\"sdks/typescript/other/tests/unrelated.test.ts\" name=\"MCP conformance &gt; checks protocol\" time=\"0.01\"/>\n",
            "  </testsuite>\n",
            "  <testsuite name=\"sdks/typescript/collie/tests/start.test.ts\">\n",
            "    <testcase classname=\"\" name=\"Client SDK &gt; starts engine\" time=\"0.01\"/>\n",
            "  </testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();
    let red = ws.xtask(&verify_args);
    assert_ne!(
        red.code, 0,
        "bare-name collision and empty classname must fail verify-conformance:\nstdout:\n{}\nstderr:\n{}",
        red.stdout, red.stderr
    );
    let combined = format!("{}\n{}", red.stdout, red.stderr);
    assert!(
        combined.contains("missing-conformance-test")
            && combined.contains(
                "conformance/mcp/tests/conformance.test.ts > MCP conformance > checks protocol"
            ),
        "expected missing-conformance-test for bare-name collision:\n{combined}"
    );
    assert!(
        combined
            .contains("sdks/typescript/collie/tests/start.test.ts > Client SDK > starts engine"),
        "expected missing-conformance-test for empty classname:\n{combined}"
    );

    // Existing quarantine.toml compatibility: bare Vitest title in quarantine.toml
    // still exempts the quarantined conformance test while non-quarantined normalized
    // paths (e.g. leading `./` or Windows backslashes) match cleanly.
    std::fs::write(
        ws.path().join("quarantine.toml"),
        concat!(
            "[[test]]\n",
            "runner = \"vitest\"\n",
            "id = \"MCP conformance > checks protocol\"\n",
            "issue = 9999\n",
            "date = 2026-12-07\n",
        ),
    )
    .unwrap();
    std::fs::write(
        ws.path().join("target/t3-junit/ts-python/vitest.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites tests=\"1\" failures=\"0\">\n",
            "  <testsuite name=\"sdks/typescript/collie/tests/start.test.ts\">\n",
            "    <testcase classname=\"./sdks\\typescript\\collie\\tests\\start.test.ts\" name=\"Client SDK &gt; starts engine\" time=\"0.01\"/>\n",
            "  </testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();
    let ok = ws.xtask(&verify_args);
    assert_eq!(
        ok.code, 0,
        "quarantined bare Vitest title and normalized classname should pass:\nstdout:\n{}\nstderr:\n{}",
        ok.stdout, ok.stderr
    );
}

fn synthetic_multi_binary_xtask_workspace() -> (Workspace, String, String, String) {
    let ws = Workspace::from_fixture("empty");
    ws.write(
        "Cargo.toml",
        b"[workspace]\nmembers = [\"xtask\"]\nresolver = \"2\"\n",
    );
    ws.write(
        "xtask/Cargo.toml",
        b"[package]\nname = \"xtask\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    ws.write("xtask/src/main.rs", b"fn main() {}\n");
    ws.write(
        "xtask/tests/it_gate/main.rs",
        b"#[test]\nfn gate_case() {}\n",
    );
    ws.write(
        "xtask/tests/it_release/main.rs",
        b"#[test]\nfn release_case() {}\n",
    );
    ws.write(".gitignore", b"/target\n/records\n/gate.key\n");
    ws.git(&["init", "-q", "-b", "main"]);
    ws.git(&["config", "user.email", "test@goodfetch.dev"]);
    ws.git(&["config", "user.name", "Test User"]);
    ws.git(&["add", "-A"]);
    ws.git(&["commit", "-q", "-m", "initial multi-binary xtask"]);
    let head1 = ws.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let canonical = std::fs::canonicalize(ws.path()).unwrap();
    let deps_dir = canonical.join("target/debug/deps");
    std::fs::create_dir_all(&deps_dir).unwrap();
    std::fs::write(
        deps_dir.join("xtask-0001.d"),
        format!("xtask: {}\n", canonical.join("xtask/src/main.rs").display()),
    )
    .unwrap();
    std::fs::write(
        deps_dir.join("it_gate-0002.d"),
        format!(
            "it_gate: {}\n",
            canonical.join("xtask/tests/it_gate/main.rs").display()
        ),
    )
    .unwrap();
    std::fs::write(
        deps_dir.join("it_release-0003.d"),
        format!(
            "it_release: {}\n",
            canonical.join("xtask/tests/it_release/main.rs").display()
        ),
    )
    .unwrap();

    let records_s = ws.path().join("records").to_str().unwrap().to_owned();
    let key_path = ws.path().join("gate.key");
    std::fs::write(&key_path, format!("{TEST_KEY_HEX}\n")).unwrap();
    let key_s = key_path.to_str().unwrap().to_owned();
    (ws, head1, records_s, key_s)
}

#[test]
fn t3_phase_plan_and_record_reuse_unaffected_binaries_in_multi_binary_crate() {
    let (ws, head1, records_s, key_s) = synthetic_multi_binary_xtask_workspace();
    let run_cli = |subcmd: &str, head: &str, extra: &[&str]| {
        let out = t3_phase_cli(&ws, subcmd, &records_s, &key_s, head, extra);
        assert_eq!(out.code, 0, "{subcmd} stderr: {}", out.stderr);
        out
    };

    let junit_1 = ws.path().join("target/t3-junit-1/nextest-t3");
    std::fs::create_dir_all(&junit_1).unwrap();
    std::fs::write(
        junit_1.join("nextest-t3.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites tests=\"3\" failures=\"0\" errors=\"0\">\n",
            "  <testsuite name=\"xtask::bin/xtask\" tests=\"1\" failures=\"0\" errors=\"0\"><testcase name=\"unit_ok\" time=\"0.01\"/></testsuite>\n",
            "  <testsuite name=\"xtask::it_gate\" tests=\"1\" failures=\"0\" errors=\"0\"><testcase name=\"gate_case\" time=\"0.01\"/></testsuite>\n",
            "  <testsuite name=\"xtask::it_release\" tests=\"1\" failures=\"0\" errors=\"0\"><testcase name=\"release_case\" time=\"0.01\"/></testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();
    let junit_1_s = junit_1.to_str().unwrap().to_owned();
    let rec1 = run_cli(
        "phase-record",
        &head1,
        &[
            "--exit-status",
            "0",
            "--now",
            "1800000000",
            "--junit-dir",
            &junit_1_s,
        ],
    );
    assert!(rec1.stdout.contains("l1_recorded=3"), "{}", rec1.stdout);

    ws.write(
        "xtask/tests/it_gate/main.rs",
        b"#[test]\nfn gate_case() { assert_eq!(1 + 1, 2); }\n",
    );
    ws.git(&["add", "xtask/tests/it_gate/main.rs"]);
    ws.git(&["commit", "-q", "-m", "edit it_gate only"]);
    let head2 = ws.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let junit_2 = ws.path().join("target/t3-junit-2/nextest-t3");
    let junit_2_s = junit_2.to_str().unwrap().to_owned();
    let plan2 = run_cli(
        "phase-plan",
        &head2,
        &["--now", "1800000060", "--restore-junit", &junit_2_s],
    );
    for needle in [
        "action=run",
        "reused=2",
        "missing=1",
        "restored_junit_files=2",
        "missing_crates=xtask",
        "missing_targets=xtask::it_gate",
    ] {
        assert!(
            plan2.stdout.contains(needle),
            "missing `{needle}`:\n{}",
            plan2.stdout
        );
    }

    std::fs::write(
        junit_2.join("nextest-t3.xml"),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites tests=\"1\" failures=\"0\" errors=\"0\"><testsuite name=\"xtask::it_gate\" tests=\"1\" failures=\"0\" errors=\"0\"><testcase name=\"gate_case\" time=\"0.01\"/></testsuite></testsuites>\n",
    )
    .unwrap();
    let rec2 = run_cli(
        "phase-record",
        &head2,
        &[
            "--exit-status",
            "0",
            "--targets",
            "xtask::it_gate",
            "--now",
            "1800000120",
            "--junit-dir",
            &junit_2_s,
        ],
    );
    assert!(rec2.stdout.contains("l1_recorded=1"), "{}", rec2.stdout);

    let plan3 = run_cli("phase-plan", &head2, &["--now", "1800000180"]);
    assert!(
        plan3.stdout.contains("action=reuse")
            && plan3.stdout.contains("reused=3")
            && plan3.stdout.contains("missing=0"),
        "{}",
        plan3.stdout
    );
}

fn write_proof4_single_failure_fixture(junit_root: &Path) {
    let nextest_dir = junit_root.join("nextest-t3");
    let raw_dir = nextest_dir.join("raw-attempts/goodfetch_engine");
    std::fs::create_dir_all(&raw_dir).unwrap();
    // Merged XML has 1 failing case + 1 passing case that flaked on attempt 1.
    std::fs::write(
        nextest_dir.join("nextest-t3.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites tests=\"2\" failures=\"1\">\n",
            "  <testsuite name=\"goodfetch-engine::it\">\n",
            "    <testcase name=\"seeded::case\" time=\"0.01\">\n",
            "      <failure message=\"assertion failed\">boom</failure>\n",
            "      <system-out>goodfetch-test-seed=42424242\n</system-out>\n",
            "    </testcase>\n",
            "    <testcase name=\"flaked::recovered_on_attempt_2\" time=\"0.01\"/>\n",
            "  </testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();
    // Raw attempt 1 had BOTH failures; manifest + fallback must exclude `raw-attempts/`.
    std::fs::write(
        raw_dir.join("nextest-attempt-1.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites tests=\"2\" failures=\"2\">\n",
            "  <testsuite name=\"goodfetch-engine::it\">\n",
            "    <testcase name=\"seeded::case\" time=\"0.01\">\n",
            "      <failure message=\"attempt 1\">boom</failure>\n",
            "    </testcase>\n",
            "    <testcase name=\"flaked::recovered_on_attempt_2\" time=\"0.01\">\n",
            "      <failure message=\"attempt 1 flake\">flaked</failure>\n",
            "    </testcase>\n",
            "  </testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();
}

fn write_proof4_combined_fixture(junit_root: &Path) {
    let nextest_dir = junit_root.join("nextest-t3");
    let raw_dir = nextest_dir.join("raw-attempts/goodfetch_engine");
    let merged_dir = nextest_dir.join("merged/t3-nextest_goodfetch-engine-deadbeef");
    let ts_dir = junit_root.join("ts-python");
    std::fs::create_dir_all(&raw_dir).unwrap();
    std::fs::create_dir_all(&merged_dir).unwrap();
    std::fs::create_dir_all(&ts_dir).unwrap();

    std::fs::write(
        nextest_dir.join("phase-env.json"),
        r#"{"order_seed": 77777, "detect_async_leaks": true}"#,
    )
    .unwrap();
    std::fs::write(
        nextest_dir.join("nextest-t3.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites tests=\"4\" failures=\"3\">\n",
            "  <testsuite name=\"goodfetch-engine::it\">\n",
            "    <testcase name=\"seeded::case\" time=\"0.01\">\n",
            "      <failure message=\"seeded panic\">boom</failure>\n",
            "      <system-out>goodfetch-test-seed=42424242\n</system-out>\n",
            "    </testcase>\n",
            "    <testcase name=\"extra::one\" time=\"0.01\"><failure message=\"e1\">f1</failure></testcase>\n",
            "    <testcase name=\"extra::two\" time=\"0.01\"><failure message=\"e2\">f2</failure></testcase>\n",
            "    <testcase name=\"flaked::recovered\" time=\"0.01\"/>\n",
            "  </testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();
    std::fs::write(
        raw_dir.join("nextest-attempt-1.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites tests=\"2\" failures=\"2\">\n",
            "  <testsuite name=\"goodfetch-engine::it\">\n",
            "    <testcase name=\"seeded::case\" time=\"0.01\"><failure message=\"attempt1\">a1</failure></testcase>\n",
            "    <testcase name=\"flaked::recovered\" time=\"0.01\"><failure message=\"attempt1\">a1</failure></testcase>\n",
            "  </testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();
    // Per-crate passing duplicate under `<phase>/merged/` must be excluded by
    // canonical manifest.json so `results ingest` never double-counts it (SPEC-1).
    std::fs::write(
        merged_dir.join("nextest.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites tests=\"1\" failures=\"0\">\n",
            "  <testsuite name=\"goodfetch-engine::it\">\n",
            "    <testcase name=\"flaked::recovered\" time=\"0.01\"/>\n",
            "  </testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();
    std::fs::write(
        ts_dir.join("vitest.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites tests=\"1\" failures=\"1\">\n",
            "  <testsuite name=\"vitest unhandled errors\">\n",
            "    <testcase classname=\"vitest unhandled errors\" name=\"Unhandled Rejection\" time=\"0.01\">\n",
            "      <failure message=\"Error: unhandled rejection\">stack</failure>\n",
            "    </testcase>\n",
            "  </testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();
    std::fs::write(
        ts_dir.join("pytest.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites tests=\"1\" failures=\"1\">\n",
            "  <testsuite name=\"pytest\">\n",
            "    <testcase classname=\"tests.test_zero\" name=\"test_vanished\" time=\"0.01\">\n",
            "      <failure message=\"failed\">trace</failure>\n",
            "    </testcase>\n",
            "  </testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();
    std::fs::write(
        ts_dir.join("mystery-custom.xml"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<testsuites tests=\"1\" failures=\"1\">\n",
            "  <testsuite name=\"mystery\">\n",
            "    <testcase classname=\"mystery\" name=\"unknown_case\" time=\"0.01\">\n",
            "      <failure message=\"unknown\">trace</failure>\n",
            "    </testcase>\n",
            "  </testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();
}

fn assert_proof4_single_failure_canonical_count(ws: &Workspace) {
    let single_root = ws.path().join("target/t3-junit-single");
    write_proof4_single_failure_fixture(&single_root);
    let write_single = ws.xtask(&[
        "gate",
        "t3",
        "write-junit-manifest",
        "--junit-dir",
        single_root.to_str().unwrap(),
        "--exit-status",
        "1",
    ]);
    assert_eq!(write_single.code, 0, "stderr: {}", write_single.stderr);
    assert!(single_root.join("manifest.json").is_file());

    let single_probe = r#"cat >"$GOODFETCH_TRIAGE_REPLAY_JUNIT" <<'EOF'
<testsuites tests="1" failures="1"><testsuite name="goodfetch-engine::it"><testcase name="seeded::case" time="0.01"><failure message="boom">fail</failure></testcase></testsuite></testsuites>
EOF
exit 1"#;
    let run_single = || {
        ws.xtask(&[
            "triage-from-junit",
            "--junit",
            single_root.to_str().unwrap(),
            "--no-bisect",
            "--local-only",
            "--require-replay-junit",
            "--test-command",
            single_probe,
        ])
    };
    let manifest_out = run_single();
    assert_eq!(manifest_out.code, 0, "stderr: {}", manifest_out.stderr);
    assert!(
        manifest_out.stdout.contains("1 canonical failing test(s)"),
        "expected exactly 1 canonical failure with manifest.json:\n{}",
        manifest_out.stdout
    );
    assert!(
        !manifest_out
            .stdout
            .contains("flaked::recovered_on_attempt_2"),
        "raw-attempts failure must not leak into triage:\n{}",
        manifest_out.stdout
    );

    // Legacy fallback (manifest removed) must also exclude `raw-attempts/` and count `1`.
    std::fs::remove_file(single_root.join("manifest.json")).unwrap();
    let fallback_out = run_single();
    assert_eq!(fallback_out.code, 0, "stderr: {}", fallback_out.stderr);
    assert!(
        fallback_out.stdout.contains("1 canonical failing test(s)"),
        "expected exactly 1 canonical failure in legacy fallback:\n{}",
        fallback_out.stdout
    );
}

fn assert_proof4_combined_assertions(stdout: &str, stderr: &str, probe_log: &Path) {
    assert!(
        stdout.contains("5 canonical failing test(s)"),
        "expected 5 canonical failures:\n{stdout}"
    );
    assert!(
        stdout.contains("2 omitted of 5"),
        "expected explicit `2 omitted of 5` notice:\n{stdout}"
    );
    assert!(
        stdout.contains("goodfetch-engine::it extra::one")
            && stdout.contains("goodfetch-engine::it extra::two"),
        "expected omitted failures in inventory:\n{stdout}"
    );
    assert!(
        !stdout.contains("flaked::recovered"),
        "raw-attempts-only failure must never enter inventory:\n{stdout}"
    );
    assert!(
        stderr.contains("unknown runner `mystery`"),
        "expected loud stderr warning for unknown runner:\n{stderr}"
    );
    assert!(
        !stdout.contains("unknown_case"),
        "unknown runner test must not be triaged as nextest:\n{stdout}"
    );
    assert!(
        stdout.contains(
            "T3 triage (vitest) Unhandled Rejection: 0/0 passed, 0/0 failed [outcome=NonReplayable]"
        ),
        "expected NonReplayable for vitest unhandled errors:\n{stdout}"
    );
    assert!(
        stdout.contains(
            "T3 triage (pytest) tests/test_zero.py::test_vanished: 0/5 passed, 0/5 failed, 5/5 inconclusive [outcome=Inconclusive]"
        ),
        "expected Inconclusive for zero-match replay:\n{stdout}"
    );
    assert!(
        stdout.contains(
            "T3 triage (nextest) goodfetch-engine::it seeded::case: 0/5 passed, 5/5 failed [outcome=DeterministicRegression]"
        ) && stdout.contains("--no-bisect"),
        "expected DeterministicRegression with --no-bisect:\n{stdout}"
    );

    let log_text = std::fs::read_to_string(probe_log).unwrap();
    assert!(
        !log_text.contains("Unhandled Rejection"),
        "vitest unhandled errors must never invoke replay probe:\n{log_text}"
    );
    let nextest_lines: Vec<&str> = log_text
        .lines()
        .filter(|line| line.starts_with("runner=nextest|test=goodfetch-engine::it seeded::case|"))
        .collect();
    assert_eq!(
        nextest_lines.len(),
        5,
        "expected 5 replay runs:\n{log_text}"
    );
    assert!(
        nextest_lines[0].contains("|iter=1|seed=42424242|order=77777|leaks=1"),
        "iteration 1 must replay exact goodfetch-test-seed=42424242, order_seed=77777, and GOODFETCH_DETECT_ASYNC_LEAKS=1:\n{}",
        nextest_lines[0]
    );
    assert!(
        !nextest_lines[1].contains("|seed=42424242|"),
        "iteration 2 must vary entropy seed after iteration 1:\n{}",
        nextest_lines[1]
    );
}

fn assert_proof4_ingest_and_direct_unhandled(ws: &Workspace, junit_root: &Path) {
    // Canonical `manifest.json` excludes both `<phase>/merged/` and
    // `<phase>/raw-attempts/`, so `results ingest --local` records each
    // canonical testcase exactly once with zero double-counting (SPEC-1).
    let results_store = ws.path().join("results-store");
    let ingest = ws.xtask(&[
        "results",
        "ingest",
        "--local",
        "--store",
        results_store.to_str().unwrap(),
        "--form",
        "t3",
        "--status",
        "fail",
        "--junit",
        junit_root.to_str().unwrap(),
    ]);
    assert_eq!(
        ingest.code, 0,
        "results ingest --local failed:\nstdout:\n{}\nstderr:\n{}",
        ingest.stdout, ingest.stderr
    );
    assert!(
        ingest.stdout.contains("(4 files, 7 test runs)"),
        "expected exactly 4 canonical XML files and 7 test runs (no merged/ or raw-attempts/ duplicates):\n{}",
        ingest.stdout
    );
    let index_raw = std::fs::read_to_string(results_store.join("index.jsonl")).unwrap();
    let mut seen_ids = std::collections::BTreeSet::new();
    let mut row_count = 0_usize;
    for line in index_raw.lines().filter(|l| !l.trim().is_empty()) {
        let row: Value = serde_json::from_str(line).expect("valid index.jsonl row");
        let id = row["test_id"].as_str().expect("test_id string").to_owned();
        assert!(
            seen_ids.insert(id.clone()),
            "duplicate ingested testcase `{id}` in index.jsonl:\n{index_raw}"
        );
        row_count += 1;
    }
    assert_eq!(
        row_count, 7,
        "expected 7 unique ingested testcases:\n{index_raw}"
    );

    // Direct `xtask t3-triage` on a composite Vitest unhandled error test ID
    // must return `NonReplayable` with 0 probe invocations (STD-6 / SPEC-4 Pt 2).
    let direct_probe_log = ws.path().join("direct-unhandled.log");
    let direct_probe = format!("echo invoked >>\"{}\"; exit 1", direct_probe_log.display());
    let direct = ws.xtask(&[
        "t3-triage",
        "--runner",
        "vitest",
        "--test",
        "vitest unhandled errors > Unhandled Rejection",
        "--no-bisect",
        "--local-only",
        "--test-command",
        &direct_probe,
        "--json",
    ]);
    assert_eq!(
        direct.code, 0,
        "direct t3-triage failed:\nstdout:\n{}\nstderr:\n{}",
        direct.stdout, direct.stderr
    );
    let direct_report: Value = serde_json::from_str(&direct.stdout).expect("valid JSON report");
    assert_eq!(direct_report["outcome"], "non-replayable");
    assert_eq!(direct_report["bisect_skipped"], true);
    assert!(
        !direct_probe_log.exists(),
        "direct vitest unhandled error triage must invoke 0 probes"
    );
}

#[test]
fn proof4_triage_from_junit_manifest_seed_unhandled_cap_and_inconclusive_zero_match() {
    let ws = Workspace::from_fixture("empty");
    assert_proof4_single_failure_canonical_count(&ws);

    let junit_root = ws.path().join("target/t3-junit");
    write_proof4_combined_fixture(&junit_root);

    let manifest_cmd = ws.xtask(&[
        "gate",
        "t3",
        "write-junit-manifest",
        "--junit-dir",
        junit_root.to_str().unwrap(),
        "--exit-status",
        "1",
    ]);
    assert_eq!(manifest_cmd.code, 0, "stderr: {}", manifest_cmd.stderr);

    let probe_log = ws.path().join("probe.log");
    let probe_script = format!(
        r#"printf 'runner=%s|test=%s|iter=%s|seed=%s|order=%s|leaks=%s\n' \
  "$GOODFETCH_TRIAGE_RUNNER" "$GOODFETCH_TRIAGE_TEST_ID" "$GOODFETCH_FLAKE_CHECK_ITERATION" \
  "$GOODFETCH_TEST_SEED" "$GOODFETCH_ORDER_SEED" "${{GOODFETCH_DETECT_ASYNC_LEAKS:-}}" >>"{log}"
if [ "$GOODFETCH_TRIAGE_RUNNER" = "pytest" ]; then
  printf '<testsuites tests="0" failures="0"/>\n' >"$GOODFETCH_TRIAGE_REPLAY_JUNIT"
  exit 0
fi
cat >"$GOODFETCH_TRIAGE_REPLAY_JUNIT" <<'EOF'
<testsuites tests="1" failures="1"><testsuite name="goodfetch-engine::it"><testcase name="seeded::case" time="0.01"><failure message="seeded panic">boom</failure></testcase></testsuite></testsuites>
EOF
exit 1"#,
        log = probe_log.display()
    );

    let out = ws.xtask(&[
        "triage-from-junit",
        "--junit",
        junit_root.to_str().unwrap(),
        "--max-failures",
        "3",
        "--no-bisect",
        "--local-only",
        "--require-replay-junit",
        "--test-command",
        &probe_script,
    ]);
    assert_eq!(
        out.code, 0,
        "stdout:\n{}\nstderr:\n{}",
        out.stdout, out.stderr
    );
    assert_proof4_combined_assertions(&out.stdout, &out.stderr, &probe_log);
    assert_proof4_ingest_and_direct_unhandled(&ws, &junit_root);
}

fn write_sample_fuzz_receipt(junit_root: &Path) {
    let fuzz_dir = junit_root.join("fuzz-run");
    std::fs::create_dir_all(&fuzz_dir).unwrap();
    std::fs::write(
        fuzz_dir.join("fuzz-receipt.json"),
        r#"{
  "schema_version": 1,
  "commit": "0123456789abcdef0123456789abcdef01234567",
  "mode": "deep",
  "stage": "run",
  "status": "fail",
  "targets_expected": 33,
  "targets_with_receipt": 33,
  "failures": [
    {
      "target_key": "crates_goodfetch-page_fuzz__stream_differential",
      "crate_dir": "crates/goodfetch-page/fuzz",
      "target_name": "stream_differential",
      "failure_class": "crash",
      "exit_status": 77,
      "artifact_path": "/var/fuzz/crashes/stream_differential/crash-deadbeef",
      "replay_command": "cargo +nightly fuzz run --fuzz-dir crates/goodfetch-page/fuzz stream_differential /var/fuzz/crashes/stream_differential/crash-deadbeef",
      "log_path": "/var/fuzz/logs/stream_differential.log"
    }
  ]
}
"#,
    )
    .unwrap();
}

#[test]
fn triage_from_junit_ingests_fuzz_failure_receipt_alone_and_alongside_junit() {
    let ws = Workspace::from_fixture("empty");
    let junit_root = ws.path().join("target/t3-junit-fuzz");
    write_sample_fuzz_receipt(&junit_root);

    let probe_log = ws.path().join("fuzz-probe.log");
    let probe = format!("echo invoked >>\"{}\"; exit 1", probe_log.display());

    // 1) Fuzz receipt alone (zero JUnit XML files): must surface fuzz failure
    //    in inventory + NonReplayable report without invoking any JUnit replay.
    let alone = ws.xtask(&[
        "triage-from-junit",
        "--junit",
        junit_root.to_str().unwrap(),
        "--no-bisect",
        "--local-only",
        "--test-command",
        &probe,
    ]);
    assert_eq!(alone.code, 0, "stderr: {}", alone.stderr);
    for needle in [
        "0 canonical failing test(s), 1 fuzz failure(s)",
        "crates_goodfetch-page_fuzz__stream_differential",
        "/var/fuzz/crashes/stream_differential/crash-deadbeef",
        "cargo +nightly fuzz run --fuzz-dir crates/goodfetch-page/fuzz stream_differential",
        "T3 triage (fuzz) crates_goodfetch-page_fuzz__stream_differential: 0/0 passed, 0/0 failed [outcome=NonReplayable]",
    ] {
        assert!(
            alone.stdout.contains(needle),
            "missing `{needle}` in fuzz-only triage output:\n{}",
            alone.stdout
        );
    }
    assert!(
        !probe_log.exists(),
        "fuzz failure must never invoke JUnit replay probe"
    );

    // 2) Fuzz receipt alongside a JUnit XML failure: both appear in inventory,
    //    only the JUnit failure invokes replay.
    let nextest_dir = junit_root.join("nextest-t3");
    std::fs::create_dir_all(&nextest_dir).unwrap();
    std::fs::write(
        nextest_dir.join("nextest-t3.xml"),
        "<testsuites tests=\"1\" failures=\"1\"><testsuite name=\"goodfetch-engine::it\"><testcase name=\"parser::regression\" time=\"0.01\"><failure message=\"boom\">trace</failure></testcase></testsuite></testsuites>\n",
    )
    .unwrap();
    let combined = ws.xtask(&[
        "triage-from-junit",
        "--junit",
        junit_root.to_str().unwrap(),
        "--no-bisect",
        "--local-only",
        "--test-command",
        &probe,
    ]);
    assert_eq!(combined.code, 0, "stderr: {}", combined.stderr);
    assert!(
        combined
            .stdout
            .contains("1 canonical failing test(s), 1 fuzz failure(s)")
            && combined
                .stdout
                .contains("goodfetch-engine::it parser::regression")
            && combined
                .stdout
                .contains("crates_goodfetch-page_fuzz__stream_differential"),
        "expected combined JUnit + fuzz inventory:\n{}",
        combined.stdout
    );
    let log_lines: Vec<String> = std::fs::read_to_string(&probe_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        log_lines.len(),
        5,
        "only the 1 JUnit failure should run 5x replay, never the fuzz failure: {log_lines:?}"
    );
}

#[test]
fn bisect_unavailable_and_debt_status_emit_actionable_null_anchor_guidance() {
    let ws = repository();
    let records = ws.path().join("gate-records");
    std::fs::create_dir_all(&records).unwrap();
    let junit_root = ws.path().join("target/t3-junit-null-anchor");
    let nextest_dir = junit_root.join("nextest-t3");
    std::fs::create_dir_all(&nextest_dir).unwrap();
    std::fs::write(
        nextest_dir.join("nextest-t3.xml"),
        concat!(
            "<testsuites tests=\"1\" failures=\"1\">\n",
            "  <testsuite name=\"goodfetch-engine::it\">\n",
            "    <testcase name=\"parser::null_anchor\" time=\"0.01\">\n",
            "      <failure message=\"boom\">trace</failure>\n",
            "    </testcase>\n",
            "  </testsuite>\n",
            "</testsuites>\n",
        ),
    )
    .unwrap();

    // `triage-from-junit` with bisect enabled (no `--no-bisect`) when
    // `last_green_commit` is null must emit explicit `BisectUnavailable`
    // guidance naming `--good <sha>` and `t3-state.json`.
    let out = ws.xtask(&[
        "triage-from-junit",
        "--junit",
        junit_root.to_str().unwrap(),
        "--records",
        records.to_str().unwrap(),
        "--local-only",
        "--test-command",
        "exit 1",
    ]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    assert!(
        out.stdout.contains("[outcome=BisectUnavailable]")
            && out.stdout.contains("--good <sha>")
            && out.stdout.contains("t3-state.json")
            && out.stdout.contains("quiet-window"),
        "expected actionable BisectUnavailable guidance:\n{}",
        out.stdout
    );

    // `xtask gate t3 debt` with null `last_green_commit` prints the same guidance.
    let debt = ws.xtask(&["gate", "t3", "debt", "--records", records.to_str().unwrap()]);
    assert_eq!(debt.code, 0, "stderr: {}", debt.stderr);
    assert!(
        debt.stdout.contains("BisectUnavailable")
            && debt.stdout.contains("--good <sha>")
            && debt.stdout.contains("t3-state.json"),
        "expected actionable null-anchor guidance in debt status:\n{}",
        debt.stdout
    );
}

/// Builds a synthetic 8-merge first-parent history where PR #205 flips
/// `state.txt` from `ok` to `broken`, plus a fake `samply` script that logs its
/// exact argv and writes a synthetic save-only profile file.
fn synthetic_eight_merge_history() -> (Workspace, tempfile::TempDir, String, String) {
    let workspace = repository();
    workspace.git(&["switch", "--quiet", "main"]);
    workspace.write("state.txt", b"ok\n");
    workspace.git(&["add", "state.txt"]);
    workspace.git(&["commit", "--quiet", "-m", "baseline green T3"]);
    let good_sha = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let records_dir = tempfile::tempdir().unwrap();
    let record_out = workspace.xtask(&[
        "gate",
        "t3",
        "record-green",
        "--records",
        records_dir.path().to_str().unwrap(),
        "--commit",
        &good_sha,
    ]);
    assert_eq!(record_out.code, 0, "{}", record_out.stderr);

    let mut culprit_sha = String::new();
    for pr in 201_u64..=208 {
        let branch = format!("pr-{pr}");
        workspace.git(&["switch", "--quiet", "-c", &branch]);
        if pr == 205 {
            workspace.write("state.txt", b"broken\n");
            workspace.git(&["add", "state.txt"]);
        } else {
            let file = format!("unrelated-{pr}.txt");
            workspace.write(&file, format!("{pr}\n").as_bytes());
            workspace.git(&["add", &file]);
        }
        workspace.git(&["commit", "--quiet", "-m", &format!("work on PR {pr}")]);
        workspace.git(&["switch", "--quiet", "main"]);
        workspace.git(&[
            "merge",
            "--quiet",
            "--no-ff",
            &branch,
            "-m",
            &format!("perf(spec): land change (#{pr})"),
        ]);
        if pr == 205 {
            workspace
                .git(&["rev-parse", "HEAD"])
                .trim()
                .clone_into(&mut culprit_sha);
        }
    }
    (workspace, records_dir, good_sha, culprit_sha)
}

fn write_fake_samply(dir: &Path, log_path: &Path, succeed: bool) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let script = dir.join(if succeed {
        "fake-samply-ok.sh"
    } else {
        "fake-samply-denied.sh"
    });
    let body = if succeed {
        format!(
            r#"#!/usr/bin/env sh
set -eu
printf '%s\n' "$@" > "{log}"
printf 'PWD=%s\n' "$PWD" >> "{log}"
printf 'STATE=%s\n' "$(cat state.txt 2>/dev/null || echo missing)" >> "{log}"
out=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --output)
      out="$2"
      shift 2
      ;;
    --)
      shift
      break
      ;;
    *)
      shift
      ;;
  esac
done
# Execute the profiled target command (which may exit non-zero on the culprit commit)
# and still persist the save-only profile artifact.
set +e
"$@"
set -e
printf 'fake-samply-gzip-payload' > "$out"
exit 0
"#,
            log = log_path.display()
        )
    } else {
        format!(
            r#"#!/usr/bin/env sh
printf '%s\n' "$@" > "{log}"
echo "'/proc/sys/kernel/perf_event_paranoid' is currently set to 4." >&2
exit 1
"#,
            log = log_path.display()
        )
    };
    std::fs::write(&script, body).unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();
    script
}

#[test]
fn facf_bisect_isolates_noisy_regression_and_archives_save_only_samply_profile() {
    let (workspace, records_dir, _good_sha, culprit_sha) = synthetic_eight_merge_history();
    let records = records_dir.path();
    let profile_dir = tempfile::tempdir().unwrap();
    let tools_dir = tempfile::tempdir().unwrap();
    let samply_log = tools_dir.path().join("samply-argv.log");
    let fake_samply = write_fake_samply(tools_dir.path(), &samply_log, true);

    // Deterministic noisy probe: flips the verdict on probe #1 and probe #4
    // (1/5 noise pattern) so naive single-probe git bisect would misfire,
    // while FACF recovers and isolates PR #205 (`culprit_sha`).
    let noisy_probe = r#"
state=$(cat state.txt)
iter=${GOODFETCH_FLAKE_CHECK_ITERATION:-1}
if [ "$state" = ok ]; then
  if [ "$iter" = 1 ] || [ "$iter" = 4 ]; then exit 1; else exit 0; fi
else
  if [ "$iter" = 1 ] || [ "$iter" = 4 ]; then exit 0; else exit 1; fi
fi
"#;
    let out = workspace.xtask(&[
        "t3-triage",
        "--runner",
        "nextest",
        "--test",
        "goodfetch-engine::it perf::noisy_step",
        "--records",
        records.to_str().unwrap(),
        "--bisect-mode",
        "facf",
        "--test-command",
        noisy_probe,
        "--profile-dir",
        profile_dir.path().to_str().unwrap(),
        "--samply-bin",
        fake_samply.to_str().unwrap(),
        "--local-only",
        "--json",
    ]);
    assert_eq!(
        out.code, 0,
        "stderr: {}\nstdout: {}",
        out.stderr, out.stdout
    );

    let report: Value = serde_json::from_str(&out.stdout).expect("valid JSON report");
    assert_eq!(report["outcome"], "deterministic-regression");
    assert_eq!(report["bisect_mode"], "facf");
    assert_eq!(report["bisect_skipped"], false);
    assert_eq!(report["culprit_commit"], culprit_sha);
    assert_eq!(report["introducing_pr"], 205);
    assert!(
        report["facf"]["posterior"].as_f64().unwrap_or(0.0) >= 0.95,
        "expected FACF posterior >= 0.95: {report}"
    );
    assert!(
        report["facf"]["probes"].as_u64().unwrap_or(0) >= 4,
        "expected multiple confirming probes: {report}"
    );

    // Verify save-only samply profile capture and sidecar report archival.
    assert_eq!(report["samply_profile"]["status"], "captured");
    let profile_path = Path::new(report["samply_profile"]["path"].as_str().unwrap());
    let report_path = Path::new(report["samply_profile"]["report_path"].as_str().unwrap());
    assert!(
        profile_path.is_file() && std::fs::metadata(profile_path).unwrap().len() > 0,
        "expected non-empty samply profile at {}",
        profile_path.display()
    );
    assert!(
        report_path.is_file(),
        "expected archived sidecar triage report at {}",
        report_path.display()
    );
    let archived: Value =
        serde_json::from_str(&std::fs::read_to_string(report_path).unwrap()).unwrap();
    assert_eq!(archived["culprit_commit"], culprit_sha);

    let logged = std::fs::read_to_string(&samply_log).unwrap();
    assert!(
        logged.contains("record\n")
            && logged.contains("--save-only\n")
            && logged.contains("--output\n")
            && logged.contains("STATE=broken\n"),
        "expected samply record --save-only invoked on checked-out culprit commit:\n{logged}"
    );
}

#[test]
fn facf_bisect_reports_inconclusive_when_stationary_noise_dominates() {
    let (workspace, records_dir, _good_sha, _culprit_sha) = synthetic_eight_merge_history();
    let records = records_dir.path();

    // Pure stationary 50% noise independent of commit state (`iter % 2 == 0`).
    let pure_noise_probe = "[ $((GOODFETCH_FLAKE_CHECK_ITERATION % 2)) -eq 0 ]";
    let out = workspace.xtask(&[
        "t3-triage",
        "--runner",
        "nextest",
        "--test",
        "goodfetch-engine::it perf::pure_noise",
        "--records",
        records.to_str().unwrap(),
        "--bisect-mode",
        "facf",
        "--test-command",
        pure_noise_probe,
        "--no-samply",
        "--local-only",
        "--json",
    ]);
    assert_eq!(
        out.code, 0,
        "stderr: {}\nstdout: {}",
        out.stderr, out.stdout
    );

    let report: Value = serde_json::from_str(&out.stdout).expect("valid JSON report");
    assert_eq!(report["outcome"], "inconclusive");
    assert_eq!(report["bisect_mode"], "facf");
    assert_eq!(report["bisect_skipped"], false);
    assert!(report["culprit_commit"].is_null());
    assert!(
        report["facf"]["inconclusive_reason"].as_str().is_some(),
        "expected explicit FACF inconclusive_reason: {report}"
    );
    assert!(
        report["samply_profile"].is_null(),
        "samply must not run when no culprit commit was isolated: {report}"
    );
}

#[test]
fn samply_unavailable_preserves_culprit_report_and_discloses_reason() {
    let (workspace, records_dir, _good_sha, culprit_sha) = synthetic_merge_history();
    let records = records_dir.path();
    let tools_dir = tempfile::tempdir().unwrap();
    let samply_log = tools_dir.path().join("samply-denied.log");
    let denied_samply = write_fake_samply(tools_dir.path(), &samply_log, false);

    let deterministic_probe = "test \"$(cat state.txt)\" = ok";
    let out = workspace.xtask(&[
        "t3-triage",
        "--runner",
        "nextest",
        "--test",
        "goodfetch-engine::it parser::samply_denied",
        "--records",
        records.to_str().unwrap(),
        "--test-command",
        deterministic_probe,
        "--samply-bin",
        denied_samply.to_str().unwrap(),
        "--local-only",
        "--json",
    ]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);

    let report: Value = serde_json::from_str(&out.stdout).expect("valid JSON report");
    assert_eq!(report["outcome"], "deterministic-regression");
    assert_eq!(report["culprit_commit"], culprit_sha);
    assert_eq!(report["introducing_pr"], 102);
    assert_eq!(report["samply_profile"]["status"], "unavailable");
    assert!(
        report["samply_profile"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("perf_event_paranoid")),
        "expected perf_event_paranoid failure disclosed: {report}"
    );
}
