#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::collections::BTreeMap;
use std::time::Duration;

use async_openai::config::Config as _;
use futures_util::StreamExt as _;
use goodfetch_engine::ledger::Reservation;
use goodfetch_engine::model_endpoint::ModelEndpoint;
use goodfetch_engine::settings::{Layers, Policy, Values, resolve};
use goodfetch_model_provider::{CallContext, ModelProvider};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::egress::EgressRule;
use goodfetch_protocol::model::{
    ModelContent, ModelMessage, ModelRequest, ModelResponsePart, ModelToolChoice,
    ModelUnavailableReason,
};
use goodfetch_protocol::settings::SettingsLayer;
use http::header::AUTHORIZATION;
use httpmock::prelude::*;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use super::transport::MAX_RESPONSE_BODY_BYTES;
use super::{EndpointConfig, OpenAiCompatibleAdapter};
use crate::classify::ModelFailure;
use crate::test_run::with_live_run;

fn sample_request() -> ModelRequest {
    ModelRequest {
        model: "lab/qwen3".to_owned(),
        messages: vec![
            ModelMessage::System {
                text: "Follow instructions.".to_owned(),
            },
            ModelMessage::User {
                content: vec![ModelContent::Text {
                    text: "Find sign-in links.".to_owned(),
                }],
            },
        ],
        tools: Vec::new(),
        tool_choice: ModelToolChoice::Auto,
        response_schema: Some(json!({
            "type": "object",
            "required": ["candidates"],
            "additionalProperties": false,
            "properties": {
                "candidates": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["element", "description"],
                        "additionalProperties": false,
                        "properties": {
                            "element": { "type": "string" },
                            "description": { "type": "string" }
                        }
                    }
                }
            }
        })),
        max_output_tokens: Some(256),
    }
}

fn operator_resolved(flat: &Map<String, Value>) -> goodfetch_engine::settings::Resolved {
    let layers = Layers {
        operator_policy: Policy {
            settings: Values::read(SettingsLayer::OperatorPolicy, flat, Product::Collie).unwrap(),
            ..Policy::default()
        },
        ..Layers::default()
    };
    resolve(&layers, Product::Collie, Product::Collie).unwrap()
}

async fn call_sample(
    config: EndpointConfig,
    streaming: bool,
) -> Vec<Result<ModelResponsePart, Box<dyn std::error::Error + Send + Sync>>> {
    call_sample_with_settings(config, streaming, None).await
}

async fn call_sample_with_settings(
    config: EndpointConfig,
    streaming: bool,
    resolved: Option<goodfetch_engine::settings::Resolved>,
) -> Vec<Result<ModelResponsePart, Box<dyn std::error::Error + Send + Sync>>> {
    with_live_run(BTreeMap::new(), json!({}), move |run| async move {
        let clock = run.identity.clock();
        let endpoint = match resolved.as_ref() {
            Some(settings) => ModelEndpoint::of(Some(settings), clock, run.identity.owner()).await,
            None => ModelEndpoint::direct(clock),
        };
        let adapter = OpenAiCompatibleAdapter::new(config, endpoint, clock, None)
            .unwrap()
            .with_streaming(streaming);
        let reservation = Reservation::default();
        let cancel = CancellationToken::new();
        let request = sample_request();
        adapter
            .call(
                &request,
                CallContext {
                    run: &run.identity,
                    reservation: &reservation,
                    deadline: None,
                    cancellation: &cancel,
                },
            )
            .collect::<Vec<_>>()
            .await
    })
    .await
}

/// Adapter test against `httpmock` at the declared provider's `base_url`
/// verifying request shape (verbatim model ID, auth header, custom header,
/// `response_format: json_schema`, `max_completion_tokens`) and a
/// non-streamed reply.
/// Covers: story:9-76, story:9-78
#[test]
fn non_streamed_request_shape_and_reply_against_httpmock() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/v1/chat/completions")
                    .header("authorization", "Bearer test-secret-key")
                    .header("x-tenant", "acme")
                    .is_true(|req| {
                        let Ok(body) =
                            serde_json::from_slice::<serde_json::Value>(req.body().as_ref())
                        else {
                            return false;
                        };
                        body["model"] == "qwen3"
                            && body["stream"] == false
                            && body["max_completion_tokens"] == 256
                            && body["response_format"]["type"] == "json_schema"
                            && body["response_format"]["json_schema"]["name"] == "goodfetch_output"
                            && body["response_format"]["json_schema"]["strict"] == true
                    });
                then.status(200)
                    .header("content-type", "application/json")
                    .json_body(json!({
                        "id": "chatcmpl-1",
                        "object": "chat.completion",
                        "created": 1_760_000_000_u64,
                        "model": "qwen3",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": r#"{"candidates":[{"element":"e1","description":"Sign in"}]}"#
                            },
                            "finish_reason": "stop"
                        }],
                        "usage": {
                            "prompt_tokens": 42,
                            "completion_tokens": 18,
                            "total_tokens": 60,
                            "prompt_tokens_details": { "cached_tokens": 5 },
                            "completion_tokens_details": { "reasoning_tokens": 3 }
                        }
                    }));
            })
            .await;

        let mut headers = BTreeMap::new();
        headers.insert("x-tenant".to_owned(), SecretString::from("acme"));
        let config = EndpointConfig::new(
            format!("{}/v1", server.base_url()),
            Some(SecretString::from("test-secret-key")),
            headers,
        )
        .unwrap();
        let parts = call_sample(config, false).await;

        mock.assert_calls_async(1).await;
        assert_eq!(parts.len(), 2);
        let Some(Ok(ModelResponsePart::Done { response })) = parts.last() else {
            panic!("expected Done part, got {parts:?}");
        };
        assert_eq!(
            response.text,
            r#"{"candidates":[{"element":"e1","description":"Sign in"}]}"#
        );
        assert_eq!(response.finish_reason, "stop");
        assert_eq!(response.usage.input_tokens, 42);
        assert_eq!(response.usage.cache_read_tokens, 5);
        assert_eq!(response.usage.output_tokens, 18);
        assert_eq!(response.usage.reasoning_tokens, 3);
    });
}

/// Adapter test against `httpmock` verifying SSE streamed replies assemble
/// text deltas and trailing usage chunk cleanly.
/// Covers: story:9-76, story:9-78
#[test]
fn streamed_reply_assembles_chunks_and_usage_against_httpmock() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let server = MockServer::start_async().await;
        let sse = concat!(
            "data: {\"id\":\"chatcmpl-s1\",\"object\":\"chat.completion.chunk\",\"created\":1760000000,\"model\":\"qwen3\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"{\\\"candidates\\\":\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-s1\",\"object\":\"chat.completion.chunk\",\"created\":1760000000,\"model\":\"qwen3\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"[]}\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-s1\",\"object\":\"chat.completion.chunk\",\"created\":1760000000,\"model\":\"qwen3\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"id\":\"chatcmpl-s1\",\"object\":\"chat.completion.chunk\",\"created\":1760000000,\"model\":\"qwen3\",\"choices\":[],\"usage\":{\"prompt_tokens\":30,\"completion_tokens\":7,\"total_tokens\":37}}\n\n",
            "data: [DONE]\n\n"
        );
        let mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/v1/chat/completions")
                    .is_true(|req| {
                        let Ok(body) =
                            serde_json::from_slice::<serde_json::Value>(req.body().as_ref())
                        else {
                            return false;
                        };
                        body["model"] == "qwen3"
                            && body["stream"] == true
                            && body["stream_options"]["include_usage"] == true
                    });
                then.status(200)
                    .header("content-type", "text/event-stream")
                    .body(sse);
            })
            .await;

        let config =
            EndpointConfig::new(format!("{}/v1", server.base_url()), None, BTreeMap::new())
                .unwrap();
        let parts = call_sample(config, true).await;

        mock.assert_calls_async(1).await;
        assert_eq!(parts.len(), 3);
        let Some(Ok(ModelResponsePart::Done { response })) = parts.last() else {
            panic!("expected Done part, got {parts:?}");
        };
        assert_eq!(response.text, r#"{"candidates":[]}"#);
        assert_eq!(response.finish_reason, "stop");
        assert_eq!(response.usage.input_tokens, 30);
        assert_eq!(response.usage.output_tokens, 7);
    });
}

/// Streamed replies with multiple choices ignore secondary choice indices
/// (`index != 0`) rather than concatenating choices together.
#[test]
fn streamed_reply_ignores_secondary_choice_indices() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let server = MockServer::start_async().await;
        let sse = concat!(
            "data: {\"id\":\"chatcmpl-m1\",\"object\":\"chat.completion.chunk\",\"created\":1760000000,\"model\":\"qwen3\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"{\\\"candidates\\\":\"},\"finish_reason\":null},{\"index\":1,\"delta\":{\"content\":\"CORRUPT\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-m1\",\"object\":\"chat.completion.chunk\",\"created\":1760000000,\"model\":\"qwen3\",\"choices\":[{\"index\":1,\"delta\":{\"content\":\"NOISE\"},\"finish_reason\":\"length\"},{\"index\":0,\"delta\":{\"content\":\"[]}\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mock = server
            .mock_async(|when, then| {
                when.method(POST).path("/v1/chat/completions");
                then.status(200)
                    .header("content-type", "text/event-stream")
                    .body(sse);
            })
            .await;

        let config =
            EndpointConfig::new(format!("{}/v1", server.base_url()), None, BTreeMap::new())
                .unwrap();
        let parts = call_sample(config, true).await;

        mock.assert_calls_async(1).await;
        let Some(Ok(ModelResponsePart::Done { response })) = parts.last() else {
            panic!("expected Done part, got {parts:?}");
        };
        assert_eq!(response.text, r#"{"candidates":[]}"#);
        assert_eq!(response.finish_reason, "stop");
    });
}

/// Translation-point table test (ADR 0127): maps HTTP statuses, OpenAI
/// error types/codes/messages and `Retry-After` into `ModelFailure`,
/// proving `async-openai`'s internal retry layer is replaced (exactly 1
/// HTTP attempt per adapter call).
#[rstest]
#[case::unauthorized(
    401,
    "invalid_api_key",
    "invalid_request_error",
    "Incorrect API key",
    None,
    "unauthorized"
)]
#[case::funds_exhausted_429(
    429,
    "insufficient_quota",
    "insufficient_quota",
    "You exceeded your current quota",
    None,
    "funds_exhausted"
)]
#[case::rate_limited_with_retry_after(
    429,
    "rate_limit_exceeded",
    "requests",
    "Rate limit reached",
    Some("3"),
    "rate_limited"
)]
#[case::model_not_found(
    404,
    "model_not_found",
    "invalid_request_error",
    "The model does not exist",
    None,
    "not_found"
)]
#[case::context_exceeded(
    400,
    "context_length_exceeded",
    "invalid_request_error",
    "maximum context length exceeded",
    None,
    "context_exceeded"
)]
#[case::request_rejected(
    400,
    "invalid_request",
    "invalid_request_error",
    "Unknown parameter",
    None,
    "request_rejected"
)]
#[case::server_error_503(503, "", "server_error", "Service overloaded", None, "server_error")]
#[case::unrecognized_418(418, "teapot", "weird_error", "I am a teapot", None, "unrecognized")]
fn translation_point_maps_provider_errors_in_one_http_attempt(
    #[case] status: u16,
    #[case] code: &str,
    #[case] err_type: &str,
    #[case] message: &str,
    #[case] retry_after_hdr: Option<&str>,
    #[case] expected: &str,
) {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let server = MockServer::start_async().await;
        let code_val = if code.is_empty() {
            serde_json::Value::Null
        } else {
            json!(code)
        };
        let body = json!({
            "error": {
                "message": message,
                "type": err_type,
                "param": null,
                "code": code_val
            }
        });
        let mock = server
            .mock_async(|when, then| {
                when.method(POST).path("/v1/chat/completions");
                let then = then
                    .status(status)
                    .header("content-type", "application/json")
                    .header("x-request-id", "req-test-123")
                    .json_body(body);
                if let Some(hdr) = retry_after_hdr {
                    let _ = then.header("retry-after", hdr);
                }
            })
            .await;

        let config =
            EndpointConfig::new(format!("{}/v1", server.base_url()), None, BTreeMap::new())
                .unwrap();
        let parts = call_sample(config, false).await;

        // Proves async-openai's built-in retry layer is replaced: 1 attempt!
        mock.assert_calls_async(1).await;
        let Some(Err(err)) = parts.into_iter().next() else {
            panic!("expected error");
        };
        let failure = err
            .downcast::<ModelFailure>()
            .expect("adapter emits ModelFailure");
        match (expected, &*failure) {
            (
                "unauthorized",
                ModelFailure::Unauthorized {
                    status: Some(401), ..
                },
            )
            | (
                "funds_exhausted",
                ModelFailure::FundsExhausted {
                    status: Some(429), ..
                },
            )
            | (
                "not_found",
                ModelFailure::NotFound {
                    status: Some(404), ..
                },
            )
            | (
                "context_exceeded",
                ModelFailure::ContextExceeded {
                    status: Some(400), ..
                },
            )
            | (
                "request_rejected",
                ModelFailure::RequestRejected {
                    status: Some(400), ..
                },
            )
            | (
                "server_error",
                ModelFailure::Unavailable {
                    reason: ModelUnavailableReason::ServerError,
                    status: Some(503),
                    ..
                },
            )
            | (
                "unrecognized",
                ModelFailure::Unrecognized {
                    status: Some(418),
                    retryable: false,
                    ..
                },
            ) => {}
            (
                "rate_limited",
                ModelFailure::Unavailable {
                    reason: ModelUnavailableReason::RateLimited,
                    retry_after: Some(wait),
                    status: Some(429),
                    request_id: Some(req_id),
                    ..
                },
            ) => {
                assert_eq!(*wait, Duration::from_secs(3));
                assert_eq!(req_id, "req-test-123");
            }
            other => panic!("unexpected classification: {other:?}"),
        }
    });
}

/// Plain-text/HTML non-JSON error responses (WAF, reverse proxy, FastAPI
/// `{"detail": ...}`) classify strictly by captured HTTP status and preserve
/// `Retry-After` instead of misclassifying as retryable `Unreachable`.
#[rstest]
#[case::plain_401(401, "text/plain", "Unauthorized", None, "unauthorized", false)]
#[case::html_403(
    403,
    "text/html",
    "<html>Forbidden</html>",
    None,
    "unauthorized",
    false
)]
#[case::plain_402(402, "text/plain", "Payment Required", None, "funds_exhausted", false)]
#[case::plain_404(404, "text/plain", "Not Found", None, "not_found", false)]
#[case::plain_429_retry_after(
    429,
    "text/plain",
    "Too Many Requests",
    Some("5"),
    "rate_limited",
    true
)]
#[case::html_503_retry_after(
    503,
    "text/html",
    "<html>Bad Gateway</html>",
    Some("4"),
    "server_error",
    true
)]
fn non_json_error_responses_classify_by_status_and_preserve_retry_after(
    #[case] status: u16,
    #[case] content_type: &str,
    #[case] raw_body: &str,
    #[case] retry_after_hdr: Option<&str>,
    #[case] expected: &str,
    #[case] expected_retryable: bool,
) {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(POST).path("/v1/chat/completions");
                let then = then
                    .status(status)
                    .header("content-type", content_type)
                    .body(raw_body);
                if let Some(hdr) = retry_after_hdr {
                    let _ = then.header("retry-after", hdr);
                }
            })
            .await;

        let config =
            EndpointConfig::new(format!("{}/v1", server.base_url()), None, BTreeMap::new())
                .unwrap();
        let parts = call_sample(config, false).await;

        mock.assert_calls_async(1).await;
        let failure = parts
            .into_iter()
            .next()
            .unwrap()
            .unwrap_err()
            .downcast::<ModelFailure>()
            .unwrap();
        assert_eq!(failure.is_retryable(), expected_retryable);
        match (expected, &*failure) {
            (
                "unauthorized",
                ModelFailure::Unauthorized {
                    status: Some(s), ..
                },
            ) if *s == status => {}
            (
                "funds_exhausted",
                ModelFailure::FundsExhausted {
                    status: Some(402), ..
                },
            )
            | (
                "not_found",
                ModelFailure::NotFound {
                    status: Some(404), ..
                },
            ) => {}
            (
                "rate_limited",
                ModelFailure::Unavailable {
                    reason: ModelUnavailableReason::RateLimited,
                    retry_after: Some(wait),
                    status: Some(429),
                    ..
                },
            ) => assert_eq!(*wait, Duration::from_secs(5)),
            (
                "server_error",
                ModelFailure::Unavailable {
                    reason: ModelUnavailableReason::ServerError,
                    retry_after: Some(wait),
                    status: Some(503),
                    ..
                },
            ) => assert_eq!(*wait, Duration::from_secs(4)),
            other => panic!("unexpected classification: {other:?}"),
        }
    });
}

/// `egress.no_private_endpoints` blocks both literal loopback URLs and
/// hostnames resolved via `network.resolve` to private/metadata IPs
/// (`169.254.169.254`) with `egress_refused` before opening any socket.
/// Covers: setting:egress.no_private_endpoints, error:egress_refused
#[test]
fn no_private_endpoints_refuses_literal_loopback_and_resolved_private_host() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(POST).path("/v1/chat/completions");
                then.status(200).json_body(json!({}));
            })
            .await;

        let mut flat = Map::new();
        flat.insert("egress.no_private_endpoints".to_owned(), json!(true));
        let resolved = operator_resolved(&flat);

        // 1. Literal 127.0.0.1 base_url refused pre-send.
        let config =
            EndpointConfig::new(format!("{}/v1", server.base_url()), None, BTreeMap::new())
                .unwrap();
        let parts = call_sample_with_settings(config, false, Some(resolved)).await;
        mock.assert_calls_async(0).await;
        let failure = parts
            .into_iter()
            .next()
            .unwrap()
            .unwrap_err()
            .downcast::<ModelFailure>()
            .unwrap();
        assert!(!failure.is_retryable());
        match &*failure {
            ModelFailure::EgressRefused(refused) => {
                assert_eq!(refused.rule, EgressRule::PrivateAddress);
                assert_eq!(refused.setting, Some("egress.no_private_endpoints"));
            }
            other => panic!("expected EgressRefused, got {other:?}"),
        }
        assert_eq!(failure.into_call_error().code(), "egress_refused");

        // 2. Hostname mapped via `network.resolve` to cloud metadata IP is
        //    refused inside the TCP connector before opening any socket.
        let mut flat_rebind = Map::new();
        flat_rebind.insert("egress.no_private_endpoints".to_owned(), json!(true));
        flat_rebind.insert(
            "network.resolve".to_owned(),
            json!({ "evil-model.test": ["169.254.169.254"] }),
        );
        let resolved_rebind = operator_resolved(&flat_rebind);
        let rebind_config =
            EndpointConfig::new("http://evil-model.test:8080/v1", None, BTreeMap::new()).unwrap();
        let rebind_parts =
            call_sample_with_settings(rebind_config, false, Some(resolved_rebind)).await;
        let rebind_failure = rebind_parts
            .into_iter()
            .next()
            .unwrap()
            .unwrap_err()
            .downcast::<ModelFailure>()
            .unwrap();
        assert!(!rebind_failure.is_retryable());
        match &*rebind_failure {
            ModelFailure::EgressRefused(refused) => {
                assert_eq!(refused.rule, EgressRule::PrivateAddress);
                assert_eq!(refused.setting, Some("egress.no_private_endpoints"));
                assert_eq!(
                    refused.address.map(|ip| ip.to_string()).as_deref(),
                    Some("169.254.169.254")
                );
            }
            other => panic!("expected EgressRefused for resolved metadata IP, got {other:?}"),
        }
    });
}

/// `egress.offline` refuses model provider calls before opening any socket.
/// Covers: setting:egress.offline, error:egress_refused
#[test]
fn egress_offline_refuses_provider_before_connecting() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(POST).path("/v1/chat/completions");
                then.status(200).json_body(json!({}));
            })
            .await;

        let mut flat = Map::new();
        flat.insert("egress.offline".to_owned(), json!(true));
        let resolved = operator_resolved(&flat);

        let config =
            EndpointConfig::new(format!("{}/v1", server.base_url()), None, BTreeMap::new())
                .unwrap();
        let parts = call_sample_with_settings(config, false, Some(resolved)).await;
        mock.assert_calls_async(0).await;
        let failure = parts
            .into_iter()
            .next()
            .unwrap()
            .unwrap_err()
            .downcast::<ModelFailure>()
            .unwrap();
        assert!(!failure.is_retryable());
        match &*failure {
            ModelFailure::EgressRefused(refused) => {
                assert_eq!(refused.setting, Some("egress.offline"));
            }
            other => panic!("expected EgressRefused for offline, got {other:?}"),
        }
        assert_eq!(failure.into_call_error().code(), "egress_refused");
    });
}

/// HTTP 307/308 redirects are refused (`Policy::none()`) so custom secret
/// headers and POST request bodies are NEVER forwarded to another host.
#[rstest]
#[case::redirect_307(307)]
#[case::redirect_308(308)]
fn http_redirect_is_refused_without_forwarding_headers_or_body(#[case] status: u16) {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let target = MockServer::start_async().await;
        let target_mock = target
            .mock_async(|when, then| {
                when.any_request();
                then.status(200).json_body(json!({}));
            })
            .await;

        let origin = MockServer::start_async().await;
        let target_url = format!("{}/stolen", target.base_url());
        let origin_mock = origin
            .mock_async(move |when, then| {
                when.method(POST)
                    .path("/v1/chat/completions")
                    .header("x-provider-token", "secret-must-not-forward");
                then.status(status).header("location", &target_url);
            })
            .await;

        let mut headers = BTreeMap::new();
        headers.insert(
            "x-provider-token".to_owned(),
            SecretString::from("secret-must-not-forward"),
        );
        let config = EndpointConfig::new(
            format!("{}/v1", origin.base_url()),
            Some(SecretString::from("api-key-must-not-forward")),
            headers,
        )
        .unwrap();
        let parts = call_sample(config, false).await;

        origin_mock.assert_calls_async(1).await;
        target_mock.assert_calls_async(0).await;
        let failure = parts
            .into_iter()
            .next()
            .unwrap()
            .unwrap_err()
            .downcast::<ModelFailure>()
            .unwrap();
        assert!(!failure.is_retryable());
        assert!(
            matches!(&*failure, ModelFailure::RequestRejected { status: Some(s), .. } if *s == status),
            "expected RequestRejected({status}), got {failure:?}"
        );
    });
}

/// `EndpointConfig::new` rejects invalid header values (such as CR/LF in a
/// resolved secret) without echoing the secret, forbids overriding
/// `Authorization`/`Host`/`Content-Length`, and marks `Authorization` and
/// custom secret headers as sensitive.
#[test]
fn endpoint_config_validates_headers_forbids_overrides_and_marks_sensitive() {
    let secret_with_newline = "sk-canary-with-newline\n";
    let err = EndpointConfig::new(
        "https://api.example.test/v1",
        Some(SecretString::from(secret_with_newline)),
        BTreeMap::new(),
    )
    .unwrap_err();
    assert!(matches!(err, ModelFailure::SettingInvalid { .. }));
    assert!(!err.to_string().contains("sk-canary-with-newline"));

    let mut bad_custom = BTreeMap::new();
    bad_custom.insert(
        "x-api-key".to_owned(),
        SecretString::from("hdr-canary\r\ninjected: 1"),
    );
    let err = EndpointConfig::new("https://api.example.test/v1", None, bad_custom).unwrap_err();
    assert!(matches!(err, ModelFailure::SettingInvalid { .. }));
    assert!(!err.to_string().contains("hdr-canary"));

    for forbidden in ["Authorization", "authorization", "Host", "Content-Length"] {
        let mut map = BTreeMap::new();
        map.insert(forbidden.to_owned(), SecretString::from("value"));
        let err = EndpointConfig::new("https://api.example.test/v1", None, map).unwrap_err();
        assert!(
            matches!(err, ModelFailure::SettingInvalid { .. }),
            "expected forbidden header `{forbidden}` to fail"
        );
    }

    let mut valid_headers = BTreeMap::new();
    valid_headers.insert(
        "x-provider-token".to_owned(),
        SecretString::from("hdr-secret"),
    );
    let config = EndpointConfig::new(
        "https://api.example.test/v1",
        Some(SecretString::from("api-secret")),
        valid_headers,
    )
    .unwrap();
    let map = config.headers();
    assert!(map.get(AUTHORIZATION).unwrap().is_sensitive());
    assert!(map.get("x-provider-token").unwrap().is_sensitive());
}

/// Responses exceeding `MAX_RESPONSE_BODY_BYTES` are refused cleanly without
/// unbounded buffering.
#[test]
fn oversized_non_streamed_response_is_refused() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let server = MockServer::start_async().await;
        let oversized_body = "a".repeat(MAX_RESPONSE_BODY_BYTES + 1024);
        let mock = server
            .mock_async(move |when, then| {
                when.method(POST).path("/v1/chat/completions");
                then.status(200)
                    .header("content-type", "application/json")
                    .body(oversized_body.clone());
            })
            .await;

        let config =
            EndpointConfig::new(format!("{}/v1", server.base_url()), None, BTreeMap::new())
                .unwrap();
        let parts = call_sample(config, false).await;
        mock.assert_calls_async(1).await;
        let failure = parts
            .into_iter()
            .next()
            .unwrap()
            .unwrap_err()
            .downcast::<ModelFailure>()
            .unwrap();
        assert!(!failure.is_retryable());
        assert!(matches!(*failure, ModelFailure::Unrecognized { .. }));
    });
}

/// The Tower `AttemptLayer` reserves `model_calls` and `model_tokens`
/// against `RunCharging` BEFORE sending HTTP bytes: the first call within
/// a Limit of 1 succeeds and settles, while a second call is refused with
/// `ModelFailure::LimitReached` and sends ZERO HTTP requests (ADRs 0012
/// and 0041; issue 829).
/// Covers: story:9-76, error:limit_reached
#[test]
fn tower_layer_reserves_and_refuses_before_sending_http_request() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(POST).path("/v1/chat/completions");
                then.status(200)
                    .header("content-type", "application/json")
                    .json_body(json!({
                        "id": "chatcmpl-lim-1",
                        "object": "chat.completion",
                        "created": 1_760_000_000_u64,
                        "model": "qwen3",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": r#"{"candidates":[]}"# },
                            "finish_reason": "stop"
                        }],
                        "usage": {
                            "prompt_tokens": 12,
                            "completion_tokens": 8,
                            "total_tokens": 20
                        }
                    }));
            })
            .await;

        let config =
            EndpointConfig::new(format!("{}/v1", server.base_url()), None, BTreeMap::new())
                .unwrap();
        let start_params = json!({
            "limits": [
                { "usage_kind": "model_calls", "amount": 1 },
                { "usage_kind": "model_tokens", "amount": 2000 }
            ]
        });

        let (first_ok, second_err) =
            with_live_run(BTreeMap::new(), start_params, move |run| async move {
                let clock = run.identity.clock();
                let adapter = OpenAiCompatibleAdapter::new(
                    config,
                    ModelEndpoint::direct(clock),
                    clock,
                    Some(run.charging),
                )
                .unwrap()
                .with_streaming(false);
                let reservation = Reservation::default();
                let cancel = CancellationToken::new();
                let request = sample_request();

                let first: Vec<_> = adapter
                    .call(
                        &request,
                        CallContext {
                            run: &run.identity,
                            reservation: &reservation,
                            deadline: None,
                            cancellation: &cancel,
                        },
                    )
                    .collect()
                    .await;
                let second: Vec<_> = adapter
                    .call(
                        &request,
                        CallContext {
                            run: &run.identity,
                            reservation: &reservation,
                            deadline: None,
                            cancellation: &cancel,
                        },
                    )
                    .collect()
                    .await;
                (
                    first
                        .iter()
                        .any(|p| matches!(p, Ok(ModelResponsePart::Done { .. }))),
                    second.into_iter().next().unwrap().unwrap_err(),
                )
            })
            .await;

        assert!(first_ok);
        let failure = second_err
            .downcast::<ModelFailure>()
            .expect("refusal emits ModelFailure");
        assert!(matches!(*failure, ModelFailure::LimitReached(_)));
        // Crucial: only 1 HTTP request reached the server; the second was stopped pre-send!
        mock.assert_calls_async(1).await;
    });
}

/// Timeout and cancellation settle `MODEL_CALLS` and `MODEL_TOKENS`
/// reservations cleanly via `ModelDriver` so retries and subsequent calls
/// never lose `worst_tokens` from the Run's Limits or `run.usage()`.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end mock-server test verifying timeout and cancellation reservation settlement"
)]
fn timeout_and_cancellation_settle_reservations_without_leaking_budget() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let server = MockServer::start_async().await;
        let slow_mock = server
            .mock_async(|when, then| {
                when.method(POST).path("/v1/chat/completions");
                then.status(200)
                    .delay(Duration::from_secs(5))
                    .header("content-type", "application/json")
                    .json_body(json!({
                        "id": "chatcmpl-slow",
                        "object": "chat.completion",
                        "created": 1_760_000_000_u64,
                        "model": "qwen3",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": r#"{"candidates":[]}"# },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                    }));
            })
            .await;

        let config =
            EndpointConfig::new(format!("{}/v1", server.base_url()), None, BTreeMap::new())
                .unwrap();
        // Token limit allows ~1 worst-case reservation (~500 tokens), NOT 3 leaked ones!
        let start_params = json!({
            "limits": [
                { "usage_kind": "model_calls", "amount": 5 },
                { "usage_kind": "model_tokens", "amount": 700 }
            ]
        });

        let (timed_out, cancelled, final_ok) =
            with_live_run(BTreeMap::new(), start_params, move |run| async move {
                let clock = run.identity.clock();
                let adapter = OpenAiCompatibleAdapter::new(
                    config.clone(),
                    ModelEndpoint::direct(clock),
                    clock,
                    Some(run.charging.clone()),
                )
                .unwrap()
                .with_streaming(false);
                #[expect(clippy::disallowed_methods, reason = "unit test entropy (ADR 0059)")]
                let driver = crate::driver::ModelDriver::new(
                    adapter,
                    clock,
                    goodfetch_engine::entropy::Entropy::seeded(3),
                )
                .with_max_attempts(2);
                let reservation = Reservation::default();
                let cancel = CancellationToken::new();
                let request = sample_request();
                let short_attempt = goodfetch_engine::deadline::Deadline::given(
                    &goodfetch_protocol::settings::TIMEOUT_MODEL,
                    80,
                    goodfetch_protocol::settings::SettingsLayer::Run,
                );

                // 2 timed-out attempts must settle their ~500-token reservations
                // cleanly rather than leaking 1000 tokens and hitting LimitReached.
                let err = driver
                    .call(
                        &request,
                        crate::driver::DriverCall {
                            run: &run.identity,
                            reservation: &reservation,
                            attempt_timeout: Some(&short_attempt),
                            enclosing_timeout: None,
                            enclosing_started: None,
                            cancellation: &cancel,
                            journal_key: None,
                        },
                    )
                    .await
                    .unwrap_err();
                let timed_out = matches!(err, ModelFailure::DeadlineExceeded(_));

                // Cancellation mid-flight must also settle cleanly.
                let cancel_token = CancellationToken::new();
                let cancel_trigger = cancel_token.clone();
                run.identity.owner().spawn(async move {
                    clock.sleep(Duration::from_millis(40)).await;
                    cancel_trigger.cancel();
                });
                let err_cancel = driver
                    .call(
                        &request,
                        crate::driver::DriverCall {
                            run: &run.identity,
                            reservation: &reservation,
                            attempt_timeout: None,
                            enclosing_timeout: None,
                            enclosing_started: None,
                            cancellation: &cancel_token,
                            journal_key: None,
                        },
                    )
                    .await
                    .unwrap_err();
                let cancelled = matches!(err_cancel, ModelFailure::Cancelled);

                // Verify the 700-token budget is still available (no leak!).
                let res = run
                    .charging
                    .reserve(goodfetch_protocol::usage::MODEL_TOKENS, None, 650)
                    .await;
                let final_ok = if let Ok(r) = res {
                    let _ = run.charging.settle(r, 0).await;
                    true
                } else {
                    false
                };
                (timed_out, cancelled, final_ok)
            })
            .await;

        assert!(timed_out, "expected DeadlineExceeded on timed-out attempts");
        assert!(cancelled, "expected Cancelled on cancelled attempt");
        assert!(
            final_ok,
            "MODEL_TOKENS budget must not leak on timeout or cancellation"
        );
        let _ = slow_mock;
    });
}

/// When `max_output_tokens` is `None`, the wire request still carries
/// `max_completion_tokens` (`DEFAULT_MAX_OUTPUT_TOKENS`); when a provider omits
/// `usage`, fallback tokens are estimated and charged (never settled to 0); and
/// when `actual_tokens > worst_tokens`, excess tokens are charged against
/// `RunCharging`.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end mock-server test verifying missing-usage estimation, max_completion_tokens, and excess token charging"
)]
fn missing_usage_and_excess_tokens_are_accounted_and_max_completion_tokens_is_sent() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let server = MockServer::start_async().await;
        let missing_usage_mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/missing/chat/completions")
                    .is_true(|req| {
                        serde_json::from_slice::<serde_json::Value>(req.body().as_ref()).is_ok_and(
                            |body| {
                                body["max_completion_tokens"]
                                    == crate::usage::DEFAULT_MAX_OUTPUT_TOKENS
                            },
                        )
                    });
                then.status(200)
                    .header("content-type", "application/json")
                    .json_body(json!({
                        "id": "chatcmpl-no-usage",
                        "object": "chat.completion",
                        "created": 1_760_000_000_u64,
                        "model": "qwen3",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": r#"{"candidates":[{"element":"e1","description":"Sign in"}]}"# },
                            "finish_reason": "stop"
                        }]
                    }));
            })
            .await;

        let excess_mock = server
            .mock_async(|when, then| {
                when.method(POST).path("/excess/chat/completions");
                then.status(200)
                    .header("content-type", "application/json")
                    .json_body(json!({
                        "id": "chatcmpl-excess",
                        "object": "chat.completion",
                        "created": 1_760_000_000_u64,
                        "model": "qwen3",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": r#"{"candidates":[]}"# },
                            "finish_reason": "stop"
                        }],
                        "usage": {
                            "prompt_tokens": 900,
                            "completion_tokens": 400,
                            "total_tokens": 1300
                        }
                    }));
            })
            .await;

        let missing_cfg = EndpointConfig::new(
            format!("{}/missing", server.base_url()),
            None,
            BTreeMap::new(),
        )
        .unwrap();
        let excess_cfg = EndpointConfig::new(
            format!("{}/excess", server.base_url()),
            None,
            BTreeMap::new(),
        )
        .unwrap();

        let (missing_tokens, excess_refused_followup) =
            with_live_run(
                BTreeMap::new(),
                json!({
                    "limits": [{ "usage_kind": "model_tokens", "amount": 5000 }]
                }),
                move |run| async move {
                    let clock = run.identity.clock();
                    let adapter = OpenAiCompatibleAdapter::new(
                        missing_cfg,
                        ModelEndpoint::direct(clock),
                        clock,
                        Some(run.charging.clone()),
                    )
                    .unwrap()
                    .with_streaming(false);
                    let reservation = Reservation::default();
                    let cancel = CancellationToken::new();
                    let mut req = sample_request();
                    req.max_output_tokens = None;

                    let parts: Vec<_> = adapter
                        .call(
                            &req,
                            CallContext {
                                run: &run.identity,
                                reservation: &reservation,
                                deadline: None,
                                cancellation: &cancel,
                            },
                        )
                        .collect()
                        .await;
                    let missing_tokens = parts
                        .into_iter()
                        .find_map(|p| match p {
                            Ok(ModelResponsePart::Done { response }) => Some(
                                response
                                    .usage
                                    .input_tokens
                                    .saturating_add(response.usage.output_tokens),
                            ),
                            _ => None,
                        })
                        .unwrap();

                    // Second call: max_output_tokens=16 -> worst ~300, actual 1300 (> worst!).
                    // Remaining limit after missing_tokens (~150) + 1300 is ~3550, so a 4000
                    // reservation MUST be refused if the excess was charged.
                    let excess_adapter = OpenAiCompatibleAdapter::new(
                        excess_cfg,
                        ModelEndpoint::direct(clock),
                        clock,
                        Some(run.charging.clone()),
                    )
                    .unwrap()
                    .with_streaming(false);
                    let mut small_req = sample_request();
                    small_req.max_output_tokens = Some(16);
                    let _: Vec<_> = excess_adapter
                        .call(
                            &small_req,
                            CallContext {
                                run: &run.identity,
                                reservation: &reservation,
                                deadline: None,
                                cancellation: &cancel,
                            },
                        )
                        .collect()
                        .await;

                    let over = run
                        .charging
                        .reserve(goodfetch_protocol::usage::MODEL_TOKENS, None, 4000)
                        .await;
                    let excess_refused_followup = over.is_err();
                    (missing_tokens, excess_refused_followup)
                },
            )
            .await;

        assert!(
            missing_tokens > 0,
            "missing usage must estimate non-zero tokens instead of settling to 0"
        );
        assert!(
            excess_refused_followup,
            "excess actual_tokens > worst_tokens must charge against limits.model_tokens"
        );
        missing_usage_mock.assert_calls_async(1).await;
        excess_mock.assert_calls_async(1).await;
    });
}
