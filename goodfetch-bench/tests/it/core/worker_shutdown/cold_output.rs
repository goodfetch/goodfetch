//! Exercise the public cold controller, including the driver's exit and scratch lifetime.

use std::fs;

use goodfetch_bench::adapter::{
    AdapterError, AdapterTrialExecution, AdapterTrialOutput, run_cold_trial,
};
use goodfetch_bench::session::native_backend;
use goodfetch_bench::{PageCacheMode, RunTermination};
use goodfetch_test_support::TestEnv;

use crate::common::driver::python_controller;
use crate::common::engine_script::{
    ARTICLE, Exchange, controller_driver, handled, scripted_driver,
};

fn assert_delivery(output: &AdapterTrialOutput) {
    assert_eq!(output.pages_fetched, 1);
    assert_eq!(output.handler_calls, Some(1));
    assert_eq!(output.items.len(), 1);
    assert_eq!(output.items[0].url, ARTICLE);
    assert!(output.delivery_timing.is_some());
    assert_eq!(
        output
            .http_client
            .as_ref()
            .unwrap()
            .settings
            .request_timeout_ms,
        Some(41_500)
    );
}

fn run(
    env: &TestEnv,
    reply: Exchange,
    exit_code: u8,
) -> Result<AdapterTrialExecution, AdapterError> {
    let (driver, mut profile) = controller_driver(env);
    let root = env.folder();
    let (_, spec) = scripted_driver(env, "handled", ARTICLE, &[reply], exit_code);
    profile.env.insert(
        "GOODFETCH_BENCH_HANDLED_SCRIPT".into(),
        root.join("engine").to_str().unwrap().into(),
    );
    run_cold_trial(
        native_backend().as_ref(),
        &driver,
        &profile,
        &spec,
        PageCacheMode::Unchanged,
        &[],
    )
}

// The delimiter counts toward the limit. The consumer pads the JSON in
// chunks so exercising this boundary costs no large copy of the input script.
const MAX_FRAME: usize = 64 * 1024 * 1024;

fn padded(bytes: usize) -> Exchange {
    let mut reply = handled();
    reply.1["frame_bytes"] = serde_json::json!(bytes);
    reply
}

fn wire(bytes: &str) -> Exchange {
    ("read", serde_json::json!(bytes))
}

#[rstest::rstest]
#[case::empty(wire(""))]
#[case::blank(wire(" \n"))]
#[case::malformed(wire("{invalid}\n"))]
#[case::missing_lf(wire(&handled().1.to_string()))]
#[case::partial(wire("{\"ok\":true"))]
#[case::bad_then_good(wire(&format!("{{\n{}\n", handled().1)))]
#[case::too_long(padded(MAX_FRAME + 1))]
fn an_invalid_first_frame_cannot_establish_delivery(#[case] reply: Exchange) {
    python_controller(|| {
        let env = TestEnv::new();
        let execution = run(&env, reply, 0).unwrap();
        assert_eq!(execution.surviving_children, 0);
        let output = execution.output.unwrap();
        assert!(!output.ok);
        assert!(output.error.is_some());
        assert_eq!(output.teardown_error, None);
        assert_eq!(output.pages_fetched, 0);
        assert!(output.items.is_empty());
        assert_eq!(output.handler_calls, None);
        let timing = output.delivery_timing.unwrap();
        assert_eq!(timing.first_result_ms, None);
        assert_eq!(timing.last_consumed_ms, None);
        assert_eq!(
            output.http_client.unwrap().settings.request_timeout_ms,
            None
        );
    });
}

enum Response {
    AtLimit,
    Tail(&'static str),
    AfterPublication,
    Contradiction { first_ok: bool },
}

use Response::{AfterPublication, AtLimit, Contradiction, Tail};

#[rstest::rstest]
#[case::clean(0, Tail(""), None)]
#[case::failed(17, Tail(""), Some("late-failure"))]
#[case::at_limit(0, AtLimit, None)]
#[case::whitespace(0, Tail(" \t\n\r\n"), None)]
#[case::contradiction(0, Contradiction { first_ok: true }, Some("unexpected"))]
#[case::refusal_first(0, Contradiction { first_ok: false }, Some("unexpected"))]
#[case::truncated(0, Tail("{"), Some("unexpected"))]
#[case::second_and_failed(17, Tail(" \n{\"ok\":false}\n"), Some("unexpected"))]
#[case::after_publication(0, AfterPublication, Some("unexpected"))]
fn a_handled_delivery_reaches_the_controller_before_consumer_exit(
    #[case] exit_code: u8,
    #[case] response: Response,
    #[case] failure: Option<&str>,
) {
    python_controller(|| {
        let env = TestEnv::new();
        let root = env.folder();
        let first_ok = !matches!(response, Contradiction { first_ok: false });
        let reply = match response {
            AtLimit => padded(MAX_FRAME),
            Contradiction { first_ok } => {
                let success = handled().1;
                let mut refusal = success.clone();
                refusal["ok"] = serde_json::json!(false);
                refusal["error"] = serde_json::json!("delivery disputed");
                if first_ok {
                    wire(&format!("{success}\n{refusal}\n"))
                } else {
                    wire(&format!("{refusal}\n{success}\n"))
                }
            }
            Tail(extra) => wire(&format!("{}\n{extra}", handled().1)),
            AfterPublication => {
                fs::write(root.join("after-delivery"), "{\"ok\":false}\n").unwrap();
                handled()
            }
        };
        fs::File::create_new(root.join("observe-delivery")).unwrap();
        let result = run(&env, reply, exit_code);

        let received = fs::read(root.join("observed.json")).unwrap_or_else(|_| {
            panic!("worker could not observe its delivery before exit: {result:?}")
        });
        let delivered: AdapterTrialOutput = serde_json::from_slice(&received).unwrap();
        assert_delivery(&delivered);
        assert_eq!(delivered.ok, first_ok);
        assert!(delivered.teardown_error.is_none());
        assert!(!root.join("escaped").exists());
        let execution = if let Some(reason) = failure {
            let AdapterError::Teardown { execution, source } = result.unwrap_err() else {
                panic!("expected failed shutdown");
            };
            let AdapterError::Shutdown {
                surviving_children,
                detail,
            } = *source
            else {
                panic!("missing shutdown source");
            };
            assert_eq!(surviving_children, 0);
            assert!(detail.contains(reason), "{detail}");
            if exit_code != 0 {
                assert!(detail.contains("17"), "{detail}");
                assert!(detail.contains("late-failure"), "{detail}");
            }
            *execution
        } else {
            result.unwrap()
        };
        assert_eq!(
            execution.termination,
            RunTermination::Exited { code: Some(0) }
        );
        assert_eq!(execution.surviving_children, 0);
        assert!(execution.usage.processes_observed > 0);
        let output = execution.output.unwrap();
        assert_delivery(&output);
        if !first_ok {
            assert!(
                output
                    .error
                    .as_deref()
                    .unwrap()
                    .starts_with("delivery disputed")
            );
        }
        assert_eq!(output.ok, failure.is_none());
        assert_eq!(output.teardown_error.is_some(), failure.is_some());
    });
}
