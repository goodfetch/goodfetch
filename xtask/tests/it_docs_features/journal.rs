//! Integration tests for Level 2 signed per-test execution journal, 5-runner
//! exact resume filter builders, deterministic JUnit merger, and ADR 0064
//! `FAIL -> PASS` audit + L1 promotion blocking (`xtask gate journal
//! {plan,record,merge-junit}`, spec `#4371` / `#4375`).

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::common::workspace::{Outcome, Workspace};

const HEAD: &str = "1111111111111111111111111111111111111111";
const TREE: &str = "2222222222222222222222222222222222222222";
const HOST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const KEY_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn ckey(ch: char) -> String {
    ch.to_string().repeat(64)
}

struct JournalCli {
    ws: Workspace,
    records: PathBuf,
    records_s: String,
    key_s: String,
}

impl JournalCli {
    fn new() -> Self {
        let ws = Workspace::from_fixture("empty");
        let records = ws.path().join("records");
        let records_s = records.to_string_lossy().into_owned();
        let key_path = ws.path().join("gate.key");
        std::fs::write(&key_path, format!("{KEY_HEX}\n")).unwrap();
        let key_s = key_path.to_string_lossy().into_owned();
        Self {
            ws,
            records,
            records_s,
            key_s,
        }
    }

    fn root(&self) -> &Path {
        self.ws.path()
    }

    fn write(&self, rel: &str, contents: &str) -> PathBuf {
        let path = self.root().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn plan(
        &self,
        subblock: &str,
        runner: &str,
        content_key: &str,
        expected: &Path,
        extra: &[&str],
    ) -> Outcome {
        let exp = expected.to_string_lossy().into_owned();
        let mut args = vec![
            "gate",
            "journal",
            "plan",
            "--records",
            &self.records_s,
            "--key",
            &self.key_s,
            "--head",
            HEAD,
            "--host",
            HOST,
            "--step",
            "t2-suite",
            "--subblock",
            subblock,
            "--runner",
            runner,
            "--content-key",
            content_key,
            "--expected-file",
            &exp,
        ];
        args.extend_from_slice(extra);
        self.ws.xtask(&args)
    }

    fn record(
        &self,
        subblock: &str,
        runner: &str,
        content_key: &str,
        exit_status: &str,
        now: &str,
        extra: &[&str],
    ) -> Outcome {
        let mut args = vec![
            "gate",
            "journal",
            "record",
            "--records",
            &self.records_s,
            "--key",
            &self.key_s,
            "--head",
            HEAD,
            "--tree",
            TREE,
            "--host",
            HOST,
            "--step",
            "t2-suite",
            "--subblock",
            subblock,
            "--runner",
            runner,
            "--content-key",
            content_key,
            "--exit-status",
            exit_status,
            "--now",
            now,
        ];
        args.extend_from_slice(extra);
        self.ws.xtask(&args)
    }

    fn merge_junit(
        &self,
        subblock: &str,
        runner: &str,
        content_key: &str,
        out_dir: &Path,
        extra: &[&str],
    ) -> Outcome {
        let out_s = out_dir.to_string_lossy().into_owned();
        let mut args = vec![
            "gate",
            "journal",
            "merge-junit",
            "--records",
            &self.records_s,
            "--key",
            &self.key_s,
            "--head",
            HEAD,
            "--host",
            HOST,
            "--step",
            "t2-suite",
            "--subblock",
            subblock,
            "--runner",
            runner,
            "--content-key",
            content_key,
            "--out-dir",
            &out_s,
        ];
        args.extend_from_slice(extra);
        self.ws.xtask(&args)
    }
}

#[test]
fn nextest_resume_lifecycle_fail_to_pass_audit_strict_resume_and_inventory_merge() {
    let cli = JournalCli::new();
    let content_key = ckey('1');
    let expected = cli.write(
        "expected.txt",
        "goodfetch-engine::it nav::a\ngoodfetch-engine::it nav::b\ngoodfetch-engine::it nav::c\ngoodfetch-engine::it nav::d\n",
    );
    let a1_xml = cli.write(
        "a1.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="3" failures="1" errors="0" time="0.600">
  <testsuite name="goodfetch-engine::it" tests="3" failures="1" time="0.600">
    <testcase classname="goodfetch-engine::it" name="nav::a" time="0.100"/>
    <testcase classname="goodfetch-engine::it" name="nav::b" time="0.200"/>
    <testcase classname="goodfetch-engine::it" name="nav::c" time="0.300"><failure message="timeout">deadline exceeded</failure></testcase>
  </testsuite>
</testsuites>"#,
    );
    let a1_insta = cli.write(
        "a1-insta.txt",
        "crates/goodfetch-engine/src/snapshots/a.snap\n",
    );
    let a1_r1 = cli.write("a1-records/r1.json", r#"{"id":"r1"}"#);

    let rec1 = cli.record(
        "nextest:goodfetch-engine",
        "nextest",
        &content_key,
        "100",
        "1800000010",
        &[
            "--interrupted",
            "--junit",
            a1_xml.to_str().unwrap(),
            "--insta-refs",
            a1_insta.to_str().unwrap(),
            "--test-records-dir",
            a1_r1.parent().unwrap().to_str().unwrap(),
        ],
    );
    assert_eq!(rec1.code, 0, "stderr: {}", rec1.stderr);
    let rec1_json: Value = serde_json::from_str(&rec1.stdout).unwrap();
    assert_eq!(rec1_json["attempt_n"], 1);
    assert_eq!(rec1_json["l1_promotion_allowed"], false);

    let filter_dir = cli.root().join("filters");
    let plan2 = cli.plan(
        "nextest:goodfetch-engine",
        "nextest",
        &content_key,
        &expected,
        &[
            "--package",
            "goodfetch-engine",
            "--filter-dir",
            filter_dir.to_str().unwrap(),
        ],
    );
    assert_eq!(plan2.code, 0, "stderr: {}", plan2.stderr);
    let plan2_json: Value = serde_json::from_str(&plan2.stdout).unwrap();
    assert_eq!(plan2_json["status"], "partial_resume");
    assert_eq!(plan2_json["mode"], "nextest-include");
    assert_eq!(
        plan2_json["remaining"],
        serde_json::json!(["goodfetch-engine::it nav::c", "goodfetch-engine::it nav::d"])
    );
    assert!(Path::new(plan2_json["batches"][0]["filter_file"].as_str().unwrap()).is_file());

    record_and_check_strict_fail_to_pass(&cli, &content_key);
    verify_merged_evidence_and_inventory(&cli, &content_key, &expected);
}

fn record_and_check_strict_fail_to_pass(cli: &JournalCli, content_key: &str) {
    let a2_xml = cli.write(
        "a2.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="2" failures="0" errors="0" time="0.250">
  <testsuite name="goodfetch-engine::it" tests="2" failures="0" time="0.250">
    <testcase classname="goodfetch-engine::it" name="nav::c" time="0.150"/>
    <testcase classname="goodfetch-engine::it" name="nav::d" time="0.100"/>
  </testsuite>
</testsuites>"#,
    );
    let a2_insta = cli.write(
        "a2-insta.txt",
        "crates/goodfetch-engine/src/snapshots/d.snap\n",
    );
    let a2_r2 = cli.write("a2-records/r2.json", r#"{"id":"r2"}"#);
    let rec2 = cli.record(
        "nextest:goodfetch-engine",
        "nextest",
        content_key,
        "0",
        "1800000020",
        &[
            "--junit",
            a2_xml.to_str().unwrap(),
            "--insta-refs",
            a2_insta.to_str().unwrap(),
            "--test-records-dir",
            a2_r2.parent().unwrap().to_str().unwrap(),
            "--strict-resume",
        ],
    );
    assert_eq!(rec2.code, 1, "expected --strict-resume refusal");
    assert!(rec2.stderr.contains(
        "warning[adr-0064-resume-fail-to-pass] step=t2-suite subblock=nextest:goodfetch-engine runner=nextest test=goodfetch-engine::it nav::c"
    ));
    assert_eq!(
        std::fs::read_to_string(cli.records.join("resume-audit.tsv"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

fn verify_merged_evidence_and_inventory(cli: &JournalCli, content_key: &str, expected: &Path) {
    let plan3: Value = serde_json::from_str(
        &cli.plan(
            "nextest:goodfetch-engine",
            "nextest",
            content_key,
            expected,
            &[],
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(plan3["status"], "already_complete");
    assert_eq!(plan3["l1_promotion_allowed"], false);

    let out_dir = cli.root().join("merged-evidence");
    let merged_insta = cli.root().join("merged-insta.txt");
    let merged_records = cli.root().join("merged-test-records");
    let merge = cli.merge_junit(
        "nextest:goodfetch-engine",
        "nextest",
        content_key,
        &out_dir,
        &[
            "--insta-refs-out",
            merged_insta.to_str().unwrap(),
            "--test-records-out",
            merged_records.to_str().unwrap(),
        ],
    );
    assert_eq!(merge.code, 0, "stderr: {}", merge.stderr);
    let merge_json: Value = serde_json::from_str(&merge.stdout).unwrap();
    assert_eq!(merge_json["total_tests"], 4);
    assert_eq!(merge_json["failures"], 0);
    assert_eq!(merge_json["raw_failure_count"], 1);
    assert_eq!(merge_json["l1_promotion_allowed"], false);

    let raw_a1 =
        std::fs::read_to_string(merge_json["raw_attempt_junits"][0].as_str().unwrap()).unwrap();
    assert!(raw_a1.contains("<failure"), "{raw_a1}");
    let insta_union = std::fs::read_to_string(&merged_insta).unwrap();
    assert!(insta_union.contains("a.snap") && insta_union.contains("d.snap"));
    assert!(merged_records.join("r1.json").is_file() && merged_records.join("r2.json").is_file());

    let val = cli.ws.xtask(&[
        "gate",
        "validate-evidence",
        "--dir",
        out_dir.to_str().unwrap(),
    ]);
    assert_eq!(val.code, 0, "stderr: {}", val.stderr);

    let listing = cli.write(
        "nextest-listing.json",
        r#"{"rust-suites":{"goodfetch-engine::it":{"package-name":"goodfetch-engine","kind":"test","binary-name":"it","testcases":{"nav::a":{"ignored":false},"nav::b":{"ignored":false},"nav::c":{"ignored":false},"nav::d":{"ignored":false}}}}}"#,
    );
    let inv = cli.ws.xtask(&[
        "gate",
        "inventory",
        "--step",
        "t2-suite",
        "--members",
        "goodfetch-engine",
        "--evidence-dir",
        out_dir.to_str().unwrap(),
        "--nextest-listing",
        listing.to_str().unwrap(),
    ]);
    assert_eq!(inv.code, 0, "inventory failed: stderr={}", inv.stderr);
}

#[test]
fn vitest_file_line_anchored_regex_e2big_and_quarantine_safety() {
    let cli = JournalCli::new();
    let content_key = ckey('3');
    let expected = cli.write("vitest-expected.txt", "suite > one\nsuite > two\n");
    let meta = cli.write(
        "vitest-meta.json",
        r#"[
  {"id": "suite > one", "file": "sdks/typescript/collie/src/a.test.ts", "line": 10},
  {"id": "suite > two", "file": "sdks/typescript/collie/src/b.test.ts", "line": 20}
]"#,
    );

    let fl = cli.plan(
        "vitest:sdks/typescript/collie",
        "vitest",
        &content_key,
        &expected,
        &["--vitest-meta", meta.to_str().unwrap()],
    );
    assert_eq!(fl.code, 0, "stderr: {}", fl.stderr);
    let fl_json: Value = serde_json::from_str(&fl.stdout).unwrap();
    assert_eq!(fl_json["mode"], "vitest-file-line");
    assert_eq!(fl_json["omit_quarantine_pattern"], false);

    let regex = cli.plan(
        "vitest:sdks/typescript/collie",
        "vitest",
        &content_key,
        &expected,
        &["--max-arg-bytes", "44", "--max-command-bytes", "96"],
    );
    assert_eq!(regex.code, 0, "stderr: {}", regex.stderr);
    let regex_json: Value = serde_json::from_str(&regex.stdout).unwrap();
    assert_eq!(regex_json["mode"], "vitest-name-pattern");
    assert_eq!(regex_json["omit_quarantine_pattern"], true);
    assert_eq!(regex_json["batches"].as_array().unwrap().len(), 2);

    let quarantine_file = cli.write("vitest-quarantine.txt", "suite > one\n");
    let bad = cli.plan(
        "vitest:sdks/typescript/collie",
        "vitest",
        &content_key,
        &expected,
        &["--quarantined-file", quarantine_file.to_str().unwrap()],
    );
    assert_ne!(bad.code, 0);
    assert!(bad.stderr.contains("quarantined"), "stderr: {}", bad.stderr);
}

#[test]
fn playwright_test_list_and_pytest_argsfile_deselect() {
    let cli = JournalCli::new();
    let content_key = ckey('4');
    let filter_dir = cli.root().join("filters");
    let filter_s = filter_dir.to_str().unwrap();

    let playwright_exp = cli.write(
        "playwright-expected.txt",
        "e2e/home.spec.ts › Home › renders\ne2e/nav.spec.ts › Nav › clicks\n",
    );
    let playwright_plan = cli.plan(
        "playwright:website",
        "playwright",
        &content_key,
        &playwright_exp,
        &["--filter-dir", filter_s],
    );
    assert_eq!(
        playwright_plan.code, 0,
        "stderr: {}",
        playwright_plan.stderr
    );
    let playwright_json: Value = serde_json::from_str(&playwright_plan.stdout).unwrap();
    assert_eq!(playwright_json["mode"], "playwright-test-list");
    let list_text = std::fs::read_to_string(
        playwright_json["batches"][0]["filter_file"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert!(list_text.contains("e2e/home.spec.ts › Home › renders"));

    let pytest_exp = cli.write(
        "pytest-expected.txt",
        "sdks/python/collie/tests/test_a.py::test_1\nsdks/python/collie/tests/test_a.py::test_2\nsdks/python/collie/tests/test_a.py::test_3\n",
    );
    let pytest_a1 = cli.write(
        "pytest-a1.xml",
        r#"<testsuites><testsuite name="pytest" tests="1" failures="0"><testcase classname="sdks.python.collie.tests.test_a" name="test_1" time="0.05"/></testsuite></testsuites>"#,
    );
    assert_eq!(
        cli.record(
            "pytest:sdks/python/collie",
            "pytest",
            &content_key,
            "143",
            "1800000100",
            &["--interrupted", "--junit", pytest_a1.to_str().unwrap()],
        )
        .code,
        0
    );
    let pytest_plan = cli.plan(
        "pytest:sdks/python/collie",
        "pytest",
        &content_key,
        &pytest_exp,
        &[
            "--package-path",
            "sdks/python/collie",
            "--filter-dir",
            filter_s,
        ],
    );
    assert_eq!(pytest_plan.code, 0, "stderr: {}", pytest_plan.stderr);
    let pytest_json: Value = serde_json::from_str(&pytest_plan.stdout).unwrap();
    assert_eq!(pytest_json["mode"], "pytest-args-file");
    let args_text =
        std::fs::read_to_string(pytest_json["batches"][0]["filter_file"].as_str().unwrap())
            .unwrap();
    assert!(args_text.contains("--deselect=sdks/python/collie/tests/test_a.py::test_1"));
}

#[test]
fn rustdoc_explicit_outcomes_and_exact_e2big_batching() {
    let cli = JournalCli::new();
    let content_key = ckey('7');
    let expected = cli.write(
        "rustdoc-expected.txt",
        "src/lib.rs - A::one (line 10)\nsrc/lib.rs - A::two (line 20)\nsrc/lib.rs - A::three (line 30)\n",
    );
    let outcomes = cli.write(
        "rustdoc-a1.tsv",
        "src/lib.rs - A::one (line 10)\tpass\t120\n",
    );

    let rec = cli.record(
        "rustdoc:goodfetch-engine",
        "rustdoc",
        &content_key,
        "143",
        "1800000110",
        &[
            "--interrupted",
            "--outcomes-file",
            outcomes.to_str().unwrap(),
        ],
    );
    assert_eq!(rec.code, 0, "stderr: {}", rec.stderr);

    let plan = cli.plan(
        "rustdoc:goodfetch-engine",
        "rustdoc",
        &content_key,
        &expected,
        &[
            "--package",
            "goodfetch-engine",
            "--max-arg-bytes",
            "64",
            "--max-command-bytes",
            "140",
        ],
    );
    assert_eq!(plan.code, 0, "stderr: {}", plan.stderr);
    let json: Value = serde_json::from_str(&plan.stdout).unwrap();
    assert_eq!(json["status"], "partial_resume");
    assert_eq!(json["mode"], "rustdoc-exact");
    assert_eq!(json["remaining_count"], 2);
    assert_eq!(json["batches"].as_array().unwrap().len(), 2);
    assert_eq!(json["batches"][0]["args"][0], "--exact");
}

#[test]
fn tamper_stale_content_key_no_resume_and_clean_unrun_l1_eligibility() {
    let cli = JournalCli::new();
    let ck1 = ckey('5');
    let ck2 = ckey('6');
    let expected = cli.write(
        "expected.txt",
        "goodfetch-engine::it u::one\ngoodfetch-engine::it u::two\n",
    );
    let a1 = cli.write(
        "u1.xml",
        r#"<testsuites tests="1"><testsuite name="goodfetch-engine::it"><testcase classname="goodfetch-engine::it" name="u::one" time="0.1"/></testsuite></testsuites>"#,
    );
    let a2 = cli.write(
        "u2.xml",
        r#"<testsuites tests="1"><testsuite name="goodfetch-engine::it"><testcase classname="goodfetch-engine::it" name="u::two" time="0.1"/></testsuite></testsuites>"#,
    );

    assert_eq!(
        cli.record(
            "nextest:goodfetch-engine",
            "nextest",
            &ck1,
            "143",
            "1800000200",
            &["--interrupted", "--junit", a1.to_str().unwrap()],
        )
        .code,
        0
    );

    let nr: Value = serde_json::from_str(
        &cli.plan(
            "nextest:goodfetch-engine",
            "nextest",
            &ck1,
            &expected,
            &["--no-resume"],
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(nr["status"], "fresh");
    assert_eq!(nr["remaining_count"], 2);

    let stale: Value = serde_json::from_str(
        &cli.plan("nextest:goodfetch-engine", "nextest", &ck2, &expected, &[])
            .stdout,
    )
    .unwrap();
    assert_eq!(stale["status"], "fresh");
    assert!(
        stale["invalidation_reason"]
            .as_str()
            .unwrap()
            .starts_with("stale:")
    );

    let r2 = cli.record(
        "nextest:goodfetch-engine",
        "nextest",
        &ck1,
        "0",
        "1800000210",
        &["--junit", a2.to_str().unwrap()],
    );
    assert_eq!(r2.code, 0, "stderr: {}", r2.stderr);
    let r2_json: Value = serde_json::from_str(&r2.stdout).unwrap();
    assert_eq!(r2_json["l1_promotion_allowed"], true);
    assert!(!cli.records.join("resume-audit.tsv").exists());

    let journal_path = r2_json["journal_path"].as_str().unwrap();
    let raw = std::fs::read_to_string(journal_path).unwrap();
    std::fs::write(journal_path, format!("{raw}forged\tline\n")).unwrap();

    let tampered: Value = serde_json::from_str(
        &cli.plan("nextest:goodfetch-engine", "nextest", &ck1, &expected, &[])
            .stdout,
    )
    .unwrap();
    assert_eq!(tampered["status"], "fresh");
    assert!(
        tampered["invalidation_reason"]
            .as_str()
            .unwrap()
            .starts_with("invalid:")
    );

    let bad_merge = cli.merge_junit(
        "nextest:goodfetch-engine",
        "nextest",
        &ck1,
        &cli.root().join("should-fail"),
        &[],
    );
    assert_ne!(bad_merge.code, 0);
}
