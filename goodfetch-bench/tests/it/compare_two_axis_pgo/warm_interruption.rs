//! A persistent child is part of the warm session even when the driver stays alive.
//! Runs on Unix with an isolated environment and a scripted process.

use std::io::Write as _;
use std::process::{Command, Stdio};

use goodfetch_bench::adapter::{AdapterTrialSpec, WarmMessageIn, WarmMessageOut};
use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis};
use serde_json::json;

const ATTACHED_WARMUP: &str = r#"
id=0
reply() {
    read -r request || exit 1
    id=$((id + 1))
    printf '{"jsonrpc":"2.0","id":%d,%s}\n' "$id" "$1"
}
success() {
    reply '"result":{}'
    reply '"result":{"lifecycle":"finished","requests":{"succeeded":1}}'
    reply '"result":{"outcomes":[{"position":1,"request":{"id":"a","url":"http://realistic.localhost:8080/sites/1/1","label":"page","depth":0},"attempts":1,"errors":[],"ended_at":"2026-12-13T00:00:00Z","kind":"succeeded","records":[]}],"next":1,"ended":true}'
}
reply '"result":{}'
success
"#;

const HANDLED_WARMUP: &str = r#"
success() {
    read -r request
    echo '{"ok":true,"browser_launched":false,"handled_mode":"read","handler_calls":1,"pages_fetched":1,"items":[{"url":"http://realistic.localhost:8080/sites/1/1","status":200}]}'
}
success
"#;

fn warm_replies(scenario: &str, script: &str) -> Vec<WarmMessageOut> {
    let dir = tempfile::tempdir().expect("trial home");
    let engine = dir.path().join("engine");
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            r#"printf '#!/bin/sh\n%s\n' "$2" > "$1" && chmod +x "$1""#,
            "--",
        ])
        .arg(&engine)
        .arg(script)
        .status()
        .expect("write engine script");
    assert!(status.success());
    let spec = AdapterTrialSpec {
        scenario: scenario.to_owned(),
        seed_url: "http://realistic.localhost:8080/sites/1/1".to_owned(),
        proving_ground_addr: "127.0.0.1:8080".to_owned(),
        expected_pages: 1,
        concurrency: 1,
        compile_axis: CompileAxis::Base,
        guarantee_axis: GuaranteeAxis::Matched,
        profile_name: "base-matched".to_owned(),
        respect_robots: false,
        render_js: false,
        extract_main_content: false,
        timeout_ms: 5000,
        extra: [("shipped_bin".to_owned(), json!(engine))].into(),
    };
    let mut driver = Command::new(crate::bench_bin());
    driver.env_clear();
    if scenario == "handled" {
        // Supply a local, scripted consumer on Node's stdin/stdout boundary.
        std::os::unix::fs::symlink("/bin/sh", dir.path().join("node")).expect("script runner");
        driver
            .env("PATH", dir.path())
            .env("GOODFETCH_BENCH_HANDLED_SCRIPT", &engine);
    }
    let mut driver = driver
        .args(["__competitor-foxhound", "--warm"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start warm driver");
    let mut input = Vec::new();
    for id in ["warmup", "trial", "next"] {
        let run = WarmMessageIn::Run {
            id: id.to_owned(),
            spec: spec.clone(),
        };
        serde_json::to_writer(&mut input, &run).expect("encode run");
        input.push(b'\n');
    }
    driver
        .stdin
        .take()
        .expect("piped driver stdin")
        .write_all(&input)
        .expect("send runs");
    let output = driver.wait_with_output().expect("warm driver stopped");
    String::from_utf8(output.stdout)
        .expect("UTF-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("warm reply"))
        .collect()
}

#[rstest::rstest]
#[case::start("")]
#[case::delivery(
    r#"reply '"result":{}'
reply '"result":{"lifecycle":"finished","requests":{"succeeded":1}}'"#
)]
fn attached_eof_after_warmup_ends_the_session(#[case] before_eof: &str) {
    let replies = warm_replies(
        "raw",
        &format!("{ATTACHED_WARMUP}\n{before_eof}\nread -r request\nexit 22"),
    );
    assert_interrupted(&replies);
}

fn assert_interrupted(replies: &[WarmMessageOut]) {
    assert!(
        matches!(
            replies,
            [
                WarmMessageOut::Ready { .. },
                WarmMessageOut::Done { result, .. },
                WarmMessageOut::Error { id: Some(id), .. },
            ] if result.ok && id == "trial"
        ),
        "{replies:?}"
    );
}

#[rstest::rstest]
#[case::closed("")]
#[case::unterminated(r#"printf '%s' '{"ok":false,"browser_launched":false}'"#)]
fn handled_eof_after_warmup_ends_the_session(#[case] before_eof: &str) {
    let script = format!("{HANDLED_WARMUP}\nread -r request\n{before_eof}\nexit 22");
    let replies = warm_replies("handled", &script);
    assert_interrupted(&replies);
}

#[rstest::rstest]
#[case::product_deadline(
    "raw",
    ATTACHED_WARMUP,
    r#"reply '"error":{"code":-32000,"message":"deadline","data":{"code":"deadline_exceeded"}}'"#
)]
#[case::handler_failure(
    "handled",
    HANDLED_WARMUP,
    r#"read -r request
echo '{"ok":false,"browser_launched":false,"error":"handler failed","handled_mode":"read"}'"#
)]
fn an_ordinary_failure_counts_as_a_trial_and_keeps_the_engine_warm(
    #[case] scenario: &str,
    #[case] warmup: &str,
    #[case] failure: &str,
) {
    // Refuse a replacement process. Only this engine can finish the third request.
    let script = format!(
        r#"
set -C
: > "$0.started"
{warmup}
{failure}
success
"#
    );
    let replies = warm_replies(scenario, &script);

    assert!(
        matches!(
            replies.as_slice(),
            [
                WarmMessageOut::Ready { .. },
                WarmMessageOut::Done { result: warmup, .. },
                WarmMessageOut::Done { result: failed, id },
                WarmMessageOut::Done { result: next, .. },
            ] if warmup.ok && id == "trial" && !failed.ok && failed.error.is_some() && next.ok
        ),
        "{replies:?}"
    );
}
