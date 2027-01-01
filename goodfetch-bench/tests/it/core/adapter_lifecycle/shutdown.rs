//! A driver's final status and the result of its last protocol operation both matter.

use std::io;

use rstest::rstest;

use super::{
    AdapterError, LifecycleKind, PageCacheMode, RunTermination, TempDir, native_backend,
    python_controller, run_cold_trial, scripted_competitor, start_warm, trial_spec,
};
use crate::common::shutdown::Inspection;
use crate::validate_scaffolds::teardown::{DELIVERED, Reply, check_failed_cleanup};

const UNANSWERED: Reply = (None, None, None);

// Only these locked-profile cases wait for the real driver deadline.
#[rstest]
#[case::warm_timeout("1", &[UNANSWERED])]
#[case::warm_second_timeout("2", &[DELIVERED, UNANSWERED])]
fn failed_cleanup_retains_the_measured_job(#[case] interrupt: &str, #[case] expected: &[Reply]) {
    check_failed_cleanup(LifecycleKind::Warm, interrupt, expected);
}

#[rstest]
#[case::ignored_quit("ignore")]
#[case::remaining_child("child")]
fn warm_driver_shutdown(#[case] exit: &str) {
    crate::validate_scaffolds::shutdown::check_warm_shutdown(exit, false, 1, &[]);
}

#[rstest]
#[case::ignored("ignore", None, false, (2, 1), &["quit"])]
#[case::live_child("child", None, false, (2, 1), &["quit"])]
#[case::combined("error_with_child", Some(Inspection::Failed), true, (1, 0), &["quit", "25", "inspection-failed"])]
fn campaign_shutdown_preserves_measured_work(
    #[case] exit: &str,
    #[case] inspection: Option<Inspection>,
    #[case] host_failed: bool,
    #[case] partial: (usize, u32),
    #[case] causes: &[&str],
) {
    crate::compare_two_axis_pgo::teardown::warm::check_campaign_shutdown(
        exit,
        inspection,
        host_failed,
        1,
        Some(partial),
        causes,
    );
}

#[rstest]
#[case::clean_exit(0)]
#[case::bad_exit(25)]
fn quit_must_reach_the_warm_driver_after_its_last_reply(#[case] status: i32) {
    python_controller(|| {
        let tmp = TempDir::new().unwrap();
        let backend = native_backend();
        let mut session = start_warm(
            backend.as_ref(),
            tmp.path(),
            &format!(
                r"import json
import os
import sys
print(json.dumps(dict(type='ready', protocol=1)), flush=True)
job = json.loads(sys.stdin.readline())
os.close(0)
print('closed-before-done', file=sys.stderr, flush=True)
result = dict(ok=True, browser_launched=False)
print(json.dumps(dict(type='done', id=job['id'], result=result)), flush=True)
sys.exit({status})
"
            ),
        )
        .unwrap();
        let trial = session
            .run_trial(backend.as_ref(), "final", &trial_spec(10_000))
            .unwrap();
        assert!(trial.output.unwrap().ok);

        let failure = session.close().unwrap_err();

        match (status, failure) {
            (0, AdapterError::Io { context, source }) => {
                assert_eq!(source.kind(), io::ErrorKind::BrokenPipe);
                assert!(context.contains("closed-before-done"), "{context}");
            }
            (
                25,
                AdapterError::Shutdown {
                    surviving_children: 0,
                    detail,
                },
            ) => {
                assert!(detail.contains("closed-before-done"), "{detail}");
                assert!(detail.contains("25"), "{detail}");
                assert!(detail.contains("stdin"), "{detail}");
            }
            other => panic!("missing quit failure: {other:?}"),
        }
    });
}

#[rstest]
#[case::positive("exit", Some(true), true, RunTermination::Exited { code: Some(23) })]
#[case::negative("exit", Some(false), true, RunTermination::Exited { code: Some(23) })]
#[case::signal("signal", Some(true), true, RunTermination::Exited { code: None })]
#[case::timeout("timeout", Some(true), true, RunTermination::TimedOut)]
#[case::no_reply("exit", None, false, RunTermination::Exited { code: Some(23) })]
#[case::early_timeout("timeout", None, false, RunTermination::TimedOut)]
#[case::clean_negative("clean", Some(false), false, RunTermination::Exited { code: Some(0) })]
fn cold_shutdown_retains_a_complete_reply(
    #[case] exit: &str,
    #[case] verdict: Option<bool>,
    #[case] teardown_failure: bool,
    #[case] termination: RunTermination,
) {
    python_controller(|| {
        let tmp = TempDir::new().unwrap();
        let backend = native_backend();
        let (driver, profile) = scripted_competitor(
            tmp.path(),
            r"import json
import os
import signal
import sys
with open(sys.argv[sys.argv.index('--spec') + 1], encoding='utf-8') as spec:
    config = json.load(spec)['extra']
if config['verdict'] is not None:
    with open(sys.argv[sys.argv.index('--out') + 1], 'w', encoding='utf-8') as out:
        json.dump(dict(ok=config['verdict'], browser_launched=True, pages_fetched=2), out)
if config['exit'] == 'signal':
    os.kill(os.getpid(), signal.SIGTERM)
if config['exit'] == 'timeout':
    signal.alarm(20)
    signal.pause()
if config['exit'] == 'exit':
    sys.exit(23)
",
        );
        let mut spec = trial_spec(2_000);
        spec.extra.insert("exit".into(), serde_json::json!(exit));
        spec.extra
            .insert("verdict".into(), serde_json::json!(verdict));

        let result = run_cold_trial(
            backend.as_ref(),
            &driver,
            &profile,
            &spec,
            PageCacheMode::Unchanged,
            &[],
        );

        let execution = if teardown_failure {
            let AdapterError::Teardown { execution, source } = result.unwrap_err() else {
                panic!("expected the completed job in a teardown failure");
            };
            assert!(matches!(
                *source,
                AdapterError::Shutdown {
                    surviving_children: 0,
                    ..
                }
            ));
            *execution
        } else {
            result.unwrap()
        };
        assert_eq!(execution.termination, termination);
        assert_eq!(execution.surviving_children, 0);
        assert!(execution.usage.wall_seconds > 0.0);
        assert!(execution.usage.processes_observed > 0);
        assert_eq!(execution.output.as_ref().map(|reply| reply.ok), verdict);
        if let Some(reply) = execution.output {
            assert!(reply.browser_launched);
            assert_eq!(reply.pages_fetched, 2);
        }
    });
}
