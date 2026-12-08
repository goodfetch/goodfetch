//! `page.observe` and `locator.observe` through the Rust client (ADR 0091;
//! issue #829): candidate list with `StepReport` and `ModelUsage`, scoped
//! `locator.observe`, empty list as an `Ok` outcome, and `model_not_configured`
//! as a `Program` error carrying typed details.

use std::collections::BTreeMap;
use std::time::Duration;

use goodfetch_collie_client::transport::Network;
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, Error, ErrorCode};
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::connection::HelloParams;
use goodfetch_protocol::model::{ModelNotConfiguredDetails, ModelTokens};
use goodfetch_protocol::page::observe::{ObserveResult, Observed, StepReport, StepSource};
use goodfetch_protocol::page::{Locator, PageId};
use goodfetch_protocol::run::{ModelCounts, ModelUsage};
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use crate::scripted_daemon::{daemon_hello, ws_scripted_daemon};
use crate::start::{code_group_retryable, failure};

const RUN_ID: &str = "01ke6p4ym0j8x3v5wq2rtbn7hc";

fn usage_json(
    calls: u64,
    tokens: u64,
    input: u64,
    cache_read: u64,
    output: u64,
    reasoning: u64,
) -> Value {
    json!({
        "calls": calls,
        "tokens": tokens,
        "input_tokens": input,
        "cache_read_tokens": cache_read,
        "cache_write_tokens": 0,
        "output_tokens": output,
        "reasoning_tokens": reasoning,
        "price": null,
    })
}

fn handshake_and_page_steps(hello: &HelloParams) -> Vec<Value> {
    vec![
        json!({ "expect": { "method": "hello", "params": serde_json::to_value(hello).unwrap() } }),
        json!({
            "reply": {
                "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": "0.0.0",
                    "engine_instance": "0123456789abcdef",
                }
            }
        }),
        json!({ "expect": { "method": "run.start", "params": {} } }),
        json!({
            "reply": {
                "result": {
                    "run_id": RUN_ID,
                    "lifecycle": "running",
                    "needs": "collie",
                    "started_as": "new",
                }
            }
        }),
        json!({ "expect": { "method": "run.new_page", "params": { "run_id": RUN_ID } } }),
        json!({ "reply": { "result": { "page_id": "page-1", "session_id": "session-1" } } }),
    ]
}

fn observe_exchange_steps() -> Vec<Value> {
    let counts = usage_json(1, 120, 100, 20, 20, 5);
    let mut with_by_model = counts.clone();
    with_by_model["by_model"] = json!({ "lab/qwen3": counts });

    vec![
        json!({
            "expect": {
                "method": "page.observe",
                "params": {
                    "page_id": "page-1",
                    "instruction": "find the sign-in button",
                    "model": "lab/qwen3",
                    "timeout": 30000,
                }
            }
        }),
        json!({
            "reply": {
                "result": {
                    "output": [{
                        "locator": { "page_id": "page-1", "selector": "button.sign-in" },
                        "description": "Primary sign-in button",
                        "code": "page.locator('button.sign-in')",
                    }],
                    "step": { "source": "model", "model": "lab/qwen3" },
                    "usage": with_by_model,
                }
            }
        }),
        json!({
            "expect": {
                "method": "locator.observe",
                "params": {
                    "locator": { "page_id": "page-1", "selector": "form.login" },
                    "instruction": "find submit actions",
                }
            }
        }),
        json!({
            "reply": {
                "result": {
                    "output": [{
                        "locator": { "page_id": "page-1", "selector": "form.login button[type='submit']" },
                        "description": "Form submit button",
                        "code": "page.locator(\"form.login button[type='submit']\")",
                    }],
                    "step": { "source": "journal" },
                    "usage": usage_json(0, 0, 0, 0, 0, 0),
                }
            }
        }),
        json!({
            "expect": {
                "method": "page.observe",
                "params": { "page_id": "page-1", "instruction": "find nonexistent banner" }
            }
        }),
        json!({
            "reply": {
                "result": {
                    "output": [],
                    "step": { "source": "model", "model": "lab/qwen3" },
                    "usage": usage_json(1, 45, 40, 0, 5, 0),
                }
            }
        }),
        json!({
            "expect": {
                "method": "page.observe",
                "params": { "page_id": "page-1", "instruction": "find checkout" }
            }
        }),
        json!({
            "reply": {
                "error": {
                    "code": -32001,
                    "message": "page.observe needed a model and none is configured",
                    "data": {
                        "code": "model_not_configured",
                        "retryable": false,
                        "operation": "page.observe",
                        "call_id": "call-observe-4",
                        "run_id": RUN_ID,
                        "fix": "Pass `model` on the call or set `ai.model`.",
                    }
                }
            }
        }),
    ]
}

fn finish_steps() -> Vec<Value> {
    vec![
        json!({ "expect": { "method": "run.finish", "params": { "run_id": RUN_ID } } }),
        json!({
            "reply": {
                "result": {
                    "run_id": RUN_ID,
                    "lifecycle": "finished",
                    "verdict": "verified",
                    "completeness": "complete",
                    "started_at": "2026-01-01T00:00:00Z",
                    "ended_at": "2026-01-01T00:00:00Z",
                    "usage": {
                        "model": usage_json(2, 165, 140, 20, 25, 5),
                        "browser_time": 0,
                        "proxy_bytes": 0,
                        "requests": 0,
                    }
                }
            }
        }),
    ]
}

fn observe_script(hello: &HelloParams) -> Value {
    let mut steps = handshake_and_page_steps(hello);
    steps.extend(observe_exchange_steps());
    steps.extend(finish_steps());
    json!({
        "description": "page.observe and locator.observe outcomes, usage, and model_not_configured (issue #829).",
        "steps": steps,
    })
}

fn assert_observe_outcomes(
    page_result: &ObserveResult,
    locator_result: &ObserveResult,
    empty_result: &ObserveResult,
    unconfigured: &Error,
) {
    let expected_counts = ModelCounts {
        calls: 1,
        tokens: 120,
        parts: ModelTokens {
            input_tokens: 100,
            cache_read_tokens: 20,
            cache_write_tokens: 0,
            output_tokens: 20,
            reasoning_tokens: 5,
        },
        price: None,
    };
    assert_eq!(
        *page_result,
        ObserveResult {
            output: vec![Observed {
                locator: Locator::new(PageId("page-1".to_owned()), "button.sign-in"),
                description: "Primary sign-in button".to_owned(),
                code: "page.locator('button.sign-in')".to_owned(),
            }],
            step: StepReport {
                source: StepSource::Model,
                model: Some("lab/qwen3".to_owned()),
            },
            usage: ModelUsage {
                counts: expected_counts.clone(),
                by_model: BTreeMap::from([("lab/qwen3".to_owned(), expected_counts)]),
            },
        }
    );

    assert_eq!(
        *locator_result,
        ObserveResult {
            output: vec![Observed {
                locator: Locator::new(
                    PageId("page-1".to_owned()),
                    "form.login button[type='submit']",
                ),
                description: "Form submit button".to_owned(),
                code: "page.locator(\"form.login button[type='submit']\")".to_owned(),
            }],
            step: StepReport {
                source: StepSource::Journal,
                model: None,
            },
            usage: ModelUsage::default(),
        }
    );

    assert!(
        empty_result.output.is_empty(),
        "empty observe result is an Ok outcome, not an error"
    );
    assert_eq!(
        empty_result.step,
        StepReport {
            source: StepSource::Model,
            model: Some("lab/qwen3".to_owned()),
        }
    );
    assert_eq!(
        (
            empty_result.usage.counts.calls,
            empty_result.usage.counts.tokens
        ),
        (1, 45)
    );

    assert_eq!(
        code_group_retryable(unconfigured),
        (ErrorCode::MODEL_NOT_CONFIGURED, ErrorGroup::Program, false)
    );
    assert_eq!(unconfigured.operation(), Some("page.observe"));
    assert_eq!(
        unconfigured.fix(),
        Some("Pass `model` on the call or set `ai.model`.")
    );
    assert_eq!(
        unconfigured.details::<ModelNotConfiguredDetails>().unwrap(),
        ModelNotConfiguredDetails {
            fix: "Pass `model` on the call or set `ai.model`.".to_owned(),
        }
    );
}

#[test]
fn page_and_locator_observe_return_candidates_empty_list_and_model_not_configured() {
    let env = TestEnv::new();
    let runtime = goodfetch_test_support::real_time_runtime();
    let hello = daemon_hello();
    let (process, endpoint, _url) =
        ws_scripted_daemon(&env, "observe.json", &observe_script(&hello));

    let (page_result, locator_result, empty_result, unconfigured) = runtime.block_on(async {
        let (connection, _said) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &endpoint,
            hello,
        )
        .await
        .unwrap();
        let run = connection.start().await.unwrap();
        let page = run.new_page().await.unwrap();

        let page_result = page
            .observe("find the sign-in button")
            .model("lab/qwen3")
            .timeout(Duration::from_secs(30))
            .await
            .unwrap()
            .into_inner();
        let locator_result = page
            .locator("form.login")
            .observe("find submit actions")
            .await
            .unwrap()
            .into_inner();
        let empty_result = page
            .observe("find nonexistent banner")
            .await
            .unwrap()
            .into_inner();
        let unconfigured = failure(page.observe("find checkout").await);

        run.finish().await.unwrap();
        connection.close().await.unwrap();
        (page_result, locator_result, empty_result, unconfigured)
    });
    let status = process.child().wait().unwrap();

    assert_observe_outcomes(&page_result, &locator_result, &empty_result, &unconfigured);
    assert!(
        status.success(),
        "the Scripted engine played the observe script whole"
    );
}
