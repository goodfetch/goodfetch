//! Shared runner for J-167 (`J-167@cli` and `J-167@foxhound-cli`, ADR 0069).

use goodfetch_test_support::JourneyRun;
use serde_json::{Deserializer, Value};

/// Parses `stdout` and asserts that it holds exactly one JSON value with no
/// trailing tokens.
fn parse_single_json(stdout: &str) -> Value {
    let mut stream = Deserializer::from_str(stdout).into_iter::<Value>();
    let first = stream
        .next()
        .expect("stdout contains a JSON value")
        .unwrap_or_else(|error| panic!("stdout is not valid JSON: {error}\nstdout:\n{stdout}"));
    assert!(
        stream.next().is_none(),
        "stdout must contain exactly one JSON value, found extra data:\n{stdout}"
    );
    first
}

/// Runs J-167's steps and expectations on `run`, shared between `J-167@cli`
/// (Collie) and `J-167@foxhound-cli` (Foxhound).
///
/// # Panics
///
/// Panics if any CLI command fails to spawn or any Journey assertion fails.
pub fn run_cli_json_stdout_journey<C>(run: &mut JourneyRun<C>) {
    let mut info_stdout = String::new();
    let mut warn_stdout = String::new();
    let mut warn_stderr = String::new();
    let mut err_code: Option<i32> = None;
    let mut err_stdout = String::new();

    run.step(
        "Run succeeding CLI commands with `--json`, including one that emits a warning",
        |run| {
            let info = run
                .command()
                .args(["engine", "info", "--attached", "--json"])
                .output()
                .expect("engine info runs");
            assert!(info.status.success(), "{info:?}");
            info_stdout = String::from_utf8_lossy(&info.stdout).into_owned();

            let warned = run
                .command()
                .args([
                    "run",
                    "start",
                    "--run-id",
                    "j167-warned",
                    "--attached",
                    "--set",
                    "security.audit_chain=false",
                    "--json",
                ])
                .output()
                .expect("run start with warning runs");
            assert!(warned.status.success(), "{warned:?}");
            warn_stdout = String::from_utf8_lossy(&warned.stdout).into_owned();
            warn_stderr = String::from_utf8_lossy(&warned.stderr).into_owned();
        },
    );
    run.step(
        "Run a failing CLI command with `--json` against a Run ID that does not exist",
        |run| {
            let failed = run
                .command()
                .args(["run", "finish", "j167-no-such-run", "--attached", "--json"])
                .output()
                .expect("failing run finish executes");
            err_code = failed.status.code();
            err_stdout = String::from_utf8_lossy(&failed.stdout).into_owned();
        },
    );

    run.check(
        "Each succeeding `--json` command leaves exactly one `snake_case` JSON value on stdout, and warnings go only to stderr",
        |_| {
            let info_json = parse_single_json(&info_stdout);
            assert!(info_json["product"].is_string(), "{info_json}");
            assert!(
                !info_stdout.contains("TRACE") && !info_stdout.contains("WARN"),
                "diagnostics leaked to stdout: {info_stdout}"
            );

            let started_json = parse_single_json(&warn_stdout);
            assert_eq!(started_json["run_id"], "j167-warned", "{started_json}");
            assert_eq!(started_json["started_as"], "new", "{started_json}");
            assert!(
                warn_stderr.contains("WARN") && warn_stderr.contains("security.audit_chain"),
                "expected warning on stderr, got: {warn_stderr}"
            );
            assert!(
                !warn_stdout.contains("WARN"),
                "warning leaked to stdout: {warn_stdout}"
            );
        },
    );
    run.check(
        "The failing `--json` command exits non-zero and leaves exactly one `{ \"error\": ... }` JSON object with `code`, `group`, `retryable`, `message` and `operation` on stdout",
        |_| {
            assert!(
                err_code.is_some_and(|code| code != 0),
                "expected non-zero exit code, got {err_code:?}"
            );
            let error_doc = parse_single_json(&err_stdout);
            let err = &error_doc["error"];
            assert!(err["code"].is_string(), "{error_doc}");
            assert!(err["group"].is_string(), "{error_doc}");
            assert!(err["retryable"].is_boolean(), "{error_doc}");
            assert!(err["message"].is_string(), "{error_doc}");
            assert!(err["operation"].is_string(), "{error_doc}");
        },
    );
}
