//! Shared runner for J-027 (`J-027@cli` and `J-027@foxhound-cli`, ADRs 0014,
//! 0016, 0063, 0075 and 0092).
#![expect(
    clippy::disallowed_methods,
    reason = "the person's steps write the exported Audit log to a file"
)]

use goodfetch_test_support::{Canaries, JourneyRun, Output, SecretKind};
use serde_json::{Value, json};

/// The variable the engine reads the runs' key-encryption key from.
const KEY_VARIABLE: &str = "GF_TEST_RUN_KEY";

/// The run started with the Audit log's hash chain off.
const UNPROTECTED: &str = "unprotected";

/// The run started with every control on.
const PROTECTED: &str = "protected";

/// What a command printed: its stdout and its stderr.
fn printed(output: &std::process::Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// The exported entries of `run_id`, each as its kind and whether it is
/// chained (`chained` is left out when it is).
fn entries_of(exported: &[Value], run_id: &str) -> Vec<Value> {
    exported
        .iter()
        .filter(|entry| entry["run_id"] == json!(run_id))
        .map(|entry| {
            json!([
                entry["kind"],
                entry.get("chained").cloned().unwrap_or(json!(true))
            ])
        })
        .collect()
}

/// Runs J-027's steps and expectations on `run`, shared between `J-027@cli`
/// (Collie) and `J-027@foxhound-cli` (Foxhound).
///
/// # Panics
///
/// Panics if any CLI command fails, any output fails to parse, or any Journey
/// assertion fails.
#[expect(
    clippy::too_many_lines,
    reason = "a Journey variant is one test of its every step and check, in its file's order (TESTING.md, Journeys)"
)]
pub fn run_audit_security_switch_journey<C>(run: &mut JourneyRun<C>) {
    let mut canaries = Canaries::new(run.env().seed());
    let key = canaries.plant(SecretKind::RunDataKey).value().to_owned();
    let mut started_stderr = String::new();
    let mut protected_stderr = String::new();
    let mut finished_stderr = String::new();
    let mut report = Value::Null;
    let mut exported_jsonl = String::new();
    let mut exported: Vec<Value> = Vec::new();
    let mut verified_export = Value::Null;
    let mut verified_log = Value::Null;

    run.step(
        "Name the runs' key-encryption key by a Secret reference in the user configuration, so that each run records its use in the Audit log",
        |run| {
            run.env()
                .user_configuration(&format!("run_state.key_reference = \"env:{KEY_VARIABLE}\"\n"));
        },
    );
    run.step(
        "Start a run with the Audit log's hash chain switched off for that run only",
        |run| {
            let output = run
                .command()
                .env(KEY_VARIABLE, &key)
                .args(["run", "start", "--run-id", UNPROTECTED, "--attached"])
                .args(["--set", "security.audit_chain=false"])
                .output()
                .expect("unprotected run starts");
            assert!(output.status.success(), "{output:?}");
            started_stderr = printed(&output).1;
        },
    );
    run.step("Start a second run with every security control on", |run| {
        let output = run
            .command()
            .env(KEY_VARIABLE, &key)
            .args(["run", "start", "--run-id", PROTECTED, "--attached"])
            .output()
            .expect("protected run starts");
        assert!(output.status.success(), "{output:?}");
        protected_stderr = printed(&output).1;
    });
    run.step("Read the first run's report", |run| {
        let output = run
            .command()
            .env(KEY_VARIABLE, &key)
            .args(["run", "finish", UNPROTECTED, "--attached", "--json"])
            .output()
            .expect("unprotected run finishes");
        let (stdout, stderr) = printed(&output);
        finished_stderr = stderr;
        report = serde_json::from_str(&stdout).expect("run report is valid JSON");
    });
    run.step("Export the Audit log", |run| {
        let output = run
            .command()
            .args(["audit", "export"])
            .output()
            .expect("audit export runs");
        assert!(output.status.success(), "{output:?}");
        exported_jsonl = printed(&output).0;
        std::fs::write(run.env().folder().join("audit.jsonl"), &exported_jsonl)
            .expect("exported audit log writes");
        exported = exported_jsonl
            .lines()
            .map(|line| serde_json::from_str(line).expect("audit log line is valid JSON"))
            .collect();
    });
    run.step("Verify the exported log, and the Audit log itself", |run| {
        let file = run.env().folder().join("audit.jsonl");
        let output = run
            .command()
            .args(["audit", "verify", "--json", "--file"])
            .arg(&file)
            .output()
            .expect("audit verify --file runs");
        verified_export =
            serde_json::from_str(&printed(&output).0).expect("audit verify export is valid JSON");
        let output = run
            .command()
            .args(["audit", "verify", "--json"])
            .output()
            .expect("audit verify runs");
        verified_log =
            serde_json::from_str(&printed(&output).0).expect("audit verify log is valid JSON");
    });

    run.check(
        "The first run's report lists the Audit log's hash chain in `weakened`, and the engine logged one warning naming it",
        |_| {
            let warnings = started_stderr
                .lines()
                .filter(|line| line.contains("WARN") && line.contains("security.audit_chain"))
                .count();
            assert_eq!(
                (&report["weakened"], warnings),
                (
                    &json!([{
                        "key": "security.audit_chain",
                        "value": false,
                        "layer": "run",
                        "origin": "settings",
                    }]),
                    1
                ),
                "{started_stderr}"
            );
        },
    );
    run.check(
        "The Audit log holds one chained entry recording the switch for the first run, and the first run's other entries are marked unchained",
        |_| {
            let switches: Vec<Value> = exported
                .iter()
                .filter(|entry| entry["kind"] == json!("security_switch_turned_off"))
                .map(|entry| json!([entry["run_id"], entry["details"]["setting"], entry["layer"]]))
                .collect();
            assert_eq!(
                (switches, entries_of(&exported, UNPROTECTED)),
                (
                    vec![json!([UNPROTECTED, "security.audit_chain", "run"])],
                    vec![
                        json!(["secret_reference_used", false]),
                        json!(["security_switch_turned_off", true]),
                    ]
                )
            );
        },
    );
    run.check("The second run's entries are chained", |_| {
        assert_eq!(
            entries_of(&exported, PROTECTED),
            vec![json!(["secret_reference_used", true])]
        );
    });
    run.check(
        "`audit verify` reports the exported log and the Audit log itself intact",
        |_| {
            assert_eq!(
                (&verified_export, &verified_log),
                (
                    &json!({ "intact": true, "entries": 3 }),
                    &json!({ "intact": true, "entries": 3 })
                )
            );
        },
    );
    run.check(
        "The resolved key-encryption key never appears in stderr, the Run report, the Audit log or run files on disk",
        |run| {
            let report_json = report.to_string();
            let leaks = canaries
                .leaks(&[
                    Output::Bytes {
                        name: "start-unprotected-stderr",
                        bytes: started_stderr.as_bytes(),
                    },
                    Output::Bytes {
                        name: "start-protected-stderr",
                        bytes: protected_stderr.as_bytes(),
                    },
                    Output::Bytes {
                        name: "finish-unprotected-stderr",
                        bytes: finished_stderr.as_bytes(),
                    },
                    Output::Bytes {
                        name: "report",
                        bytes: report_json.as_bytes(),
                    },
                    Output::Bytes {
                        name: "audit",
                        bytes: exported_jsonl.as_bytes(),
                    },
                    Output::Path(run.env().home()),
                ])
                .expect("canary scan completes");
            assert!(leaks.is_empty(), "resolved secret leaked: {leaks:?}");
            let secret_entries: Vec<&Value> = exported
                .iter()
                .filter(|entry| entry["kind"] == json!("secret_reference_used"))
                .collect();
            assert_eq!(secret_entries.len(), 2, "{exported:?}");
            assert!(
                secret_entries
                    .iter()
                    .all(|entry| !entry.to_string().contains(&key)),
                "{secret_entries:?}"
            );
        },
    );
}
