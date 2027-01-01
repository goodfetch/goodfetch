//! A cold Stagehand failure can explain a missing reply without becoming one.

use rstest::rstest;

use super::{
    AdapterTrialExecution, LifecycleKind, PageCacheMode, RunTermination, TempDir, native_backend,
    python_controller, run_cold_trial, scripted_competitor, trial_spec,
};

const MISSING: &str =
    "cold adapter did not write `--out` file (termination=Exited { code: Some(1) })";
const LAUNCH: &str = r#"{"phase":"launch","reason":"sdk_init_timeout","spawn_observed":false,"cleanup_failed":false}"#;

fn cold(arm: &str, data: &str, action: &str, status: i32) -> AdapterTrialExecution {
    let tmp = TempDir::new().unwrap();
    let (mut driver, profile) = scripted_competitor(
        tmp.path(),
        &format!(
            r"import json
import os
import sys
from pathlib import Path
out = Path(sys.argv[sys.argv.index('--out') + 1])
note = Path(str(out) + '.failure.json')
spec = Path(sys.argv[sys.argv.index('--spec') + 1])
data = json.loads(spec.read_bytes())['extra']['data'].encode()
{action}
Path(__file__).with_name('ready').touch()
raise SystemExit({status})
"
        ),
    );
    arm.clone_into(&mut driver.manifest.name);
    let mut spec = trial_spec(10_000);
    spec.extra.insert("data".into(), serde_json::json!(data));
    let execution = run_cold_trial(
        native_backend().as_ref(),
        &driver,
        &profile,
        &spec,
        PageCacheMode::Unchanged,
        &[],
    )
    .expect("a missing reply alone is an ordinary failed job");
    // A broken fixture can also exit 1 and leave no reply.
    assert!(driver.dir.join("ready").is_file());
    execution
}

fn assert_failed_job(execution: &AdapterTrialExecution, diagnostic: &str) {
    assert_eq!(execution.lifecycle, LifecycleKind::Cold);
    assert_eq!(
        execution.termination,
        RunTermination::Exited { code: Some(1) }
    );
    assert_eq!(execution.surviving_children, 0);
    assert!(execution.output.is_none());
    assert_eq!(execution.diagnostic.as_deref(), Some(diagnostic));
}

#[rstest]
#[case::launch(
    LAUNCH,
    "phase=launch reason=sdk_init_timeout spawn_observed=false cleanup_failed=false"
)]
#[case::launch_at_limit(
    &format!("{LAUNCH:256}"),
    "phase=launch reason=sdk_init_timeout spawn_observed=false cleanup_failed=false"
)]
#[case::create_then_cleanup_failed(
    r#"{"reason":"sdk_init_timeout","phase":"create","spawn_observed":true,"cleanup_failed":true}"#,
    "phase=create reason=sdk_init_timeout spawn_observed=true cleanup_failed=true"
)]
#[case::setup(
    r#"{"phase":"setup","reason":"exception","spawn_observed":false,"cleanup_failed":false}"#,
    "phase=setup reason=exception spawn_observed=false cleanup_failed=false"
)]
#[case::opening_deadline(
    r#"{"phase":"page","reason":"job_deadline","spawn_observed":true,"cleanup_failed":false}"#,
    "phase=page reason=job_deadline spawn_observed=true cleanup_failed=false"
)]
#[case::navigation_then_cleanup_failed(
    r#"{"phase":"navigation","reason":"exception","spawn_observed":true,"cleanup_failed":true}"#,
    "phase=navigation reason=exception spawn_observed=true cleanup_failed=true"
)]
#[case::close_alone(
    r#"{"phase":"close","reason":"exception","spawn_observed":true,"cleanup_failed":false}"#,
    "phase=close reason=exception spawn_observed=true cleanup_failed=false"
)]
fn stagehand_keeps_the_first_failure_without_claiming_a_reply(
    #[case] data: &str,
    #[case] expected: &str,
) {
    python_controller(|| {
        let execution = cold("stagehand", data, "note.write_bytes(data)", 1);
        assert_failed_job(&execution, &format!("{MISSING}; stagehand {expected}"));
    });
}

#[rstest]
#[case::malformed("{")]
#[case::array(r#"["launch","sdk_init_timeout",false,false]"#)]
#[case::missing_flag(r#"{"phase":"launch","reason":"exception","spawn_observed":true}"#)]
#[case::wrong_flag(&LAUNCH.replace("false", "0"))]
#[case::duplicate(&LAUNCH.replace('{', r#"{"phase":"launch","#))]
#[case::extra(&LAUNCH.replace('{', r#"{"message":"private child detail","#))]
#[case::unknown_reason(&LAUNCH.replace("sdk_init_timeout", "private child detail"))]
#[case::unknown_phase(
    r#"{"phase":"other","reason":"exception","spawn_observed":false,"cleanup_failed":false}"#
)]
#[case::misattributed_timeout(&LAUNCH.replace("launch", "page"))]
fn malformed_failure_preserves_the_original_diagnostic(#[case] data: &str) {
    python_controller(|| {
        let execution = cold("stagehand", data, "note.write_bytes(data)", 1);
        assert_failed_job(&execution, MISSING);
    });
}

#[rstest]
#[case::missing("stagehand", "")]
#[case::oversized("stagehand", "note.write_bytes(data.ljust(257))")]
#[case::invalid_utf8("stagehand", r"note.write_bytes(data + b'\xff')")]
#[case::directory("stagehand", "note.mkdir()")]
#[case::present_nonfile("stagehand", "out.mkdir()\nnote.write_bytes(data)")]
#[case::other_file("stagehand", "out.with_suffix('.failure.json').write_bytes(data)")]
#[case::outside_scratch("stagehand", "Path(__file__).with_name(note.name).write_bytes(data)")]
#[case::shared_puppeteer_launcher("puppeteer-stagehand", "note.write_bytes(data)")]
fn unrelated_or_unusable_companion_preserves_the_failure(#[case] arm: &str, #[case] action: &str) {
    python_controller(|| {
        let execution = cold(arm, LAUNCH, action, 1);
        assert_failed_job(&execution, MISSING);
    });
}

#[cfg(unix)]
#[rstest]
#[case::symlink(
    "out.with_suffix('.other').write_bytes(data)\nnote.symlink_to(out.with_suffix('.other'))"
)]
#[case::hard_link(
    "out.with_suffix('.other').write_bytes(data)\nos.link(out.with_suffix('.other'), note)"
)]
#[case::pipe("os.mkfifo(note)")]
fn stagehand_ignores_links_and_special_files(#[case] action: &str) {
    python_controller(|| {
        let execution = cold("stagehand", LAUNCH, action, 1);
        assert_failed_job(&execution, MISSING);
    });
}

#[test]
fn clean_exit_without_a_reply_does_not_authorize_a_failure_companion() {
    python_controller(|| {
        let execution = cold("stagehand", LAUNCH, "note.write_bytes(data)", 0);
        assert_eq!(
            execution.termination,
            RunTermination::Exited { code: Some(0) }
        );
        assert!(execution.output.is_none());
        assert_eq!(
            execution.diagnostic.as_deref(),
            Some("cold adapter did not write `--out` file (termination=Exited { code: Some(0) })")
        );
    });
}

#[test]
fn a_successful_stagehand_reply_is_the_only_result() {
    python_controller(|| {
        let execution = cold(
            "stagehand",
            LAUNCH,
            r#"note.write_bytes(data)
out.write_bytes(b'{"ok":true,"browser_launched":true,"pages_fetched":1}')"#,
            0,
        );
        assert_eq!(
            execution.termination,
            RunTermination::Exited { code: Some(0) }
        );
        assert!(execution.diagnostic.is_none());
        let output = execution.output.unwrap();
        assert!(output.ok);
        assert!(output.browser_launched);
        assert_eq!(output.pages_fetched, 1);
    });
}
