//! Unit and in-process transport tests for MCP call continuation
//! (ADRs 0028, 0038, 0059, 0060, 0070, 0079, 0080, 0148; spec #4770, #4834).
#![expect(
    clippy::too_many_lines,
    reason = "end-to-end continuation scenarios exercise multi-step request/read/cancel sequences in one test"
)]

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use data_encoding::BASE64URL_NOPAD;
use ed25519_dalek::{Signer as _, SigningKey};
use goodfetch_protocol::catalog::{OperationClass, Product};
use goodfetch_protocol::connection::{CancelledBy, ProductVersion, cancelled_call};
use goodfetch_protocol::jsonrpc::{ErrorObject, Message, Request, RequestId};
use goodfetch_protocol::mcp::ContinuationUnsupportedReason;
use rmcp::model::{CallToolRequestParams, CallToolResult, ProtocolVersion};
use rmcp::service::{RoleClient, ServiceExt as _};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use secrecy::SecretString;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader, DuplexStream};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::continuation::types::{CancellationStateKind, ContinuationStatus, OutcomeReference};
use crate::continuation::{
    AdmissionRequest, CallerIdentity, ContinuationCallRequest, ContinuationCancelParams,
    ContinuationClock, ContinuationConfig, ContinuationLimits, ContinuationReadParams,
    ContinuationStore, InitialWaitOutcome, policy_for_operation,
};
use crate::engine::{
    EngineConnector, EngineLink, EngineLinkConfig, EngineLinkError, ProgressUpdate,
    SharedEngineConnector,
};
use crate::oauth::{
    EpochSecondsClock, OAuthConfig, OAuthMetadataFetcher, OAuthResourceServer,
    SharedOAuthMetadataFetcher, SharedRevocationChecker, TokenRevocationChecker, VerifiedToken,
};
use crate::profiles::{
    CONTINUATION_CANCEL_TOOL_NAME, CONTINUATION_READ_TOOL_NAME, ProfileName, ResolvedProfile,
};
use crate::projection::{tools_list_wire_bytes, verify_zero_inline_base64_in_json};
use crate::resources::ResourceStore;
use crate::server::{McpServer, ServerOptions};
use crate::sync::{AtomicUsize, Mutex, Ordering};
use crate::tests::{BROWSER_CAP, CRAWL_CAP, FULL_CAP, ToolsListCap};
use crate::transports;

fn test_runtime() -> tokio::runtime::Runtime {
    goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn default_limits() -> ContinuationLimits {
    ContinuationLimits {
        retention_ms: Some(60_000),
        max_concurrent_calls: Some(8),
        max_retained_bytes: Some(256 * 1024),
        max_read_bytes: Some(64 * 1024),
        max_wait_ms: Some(5_000),
    }
}

fn step_clock(initial_ms: u64) -> (Arc<Mutex<u64>>, ContinuationClock) {
    let now = Arc::new(Mutex::new(initial_ms));
    let reader = Arc::clone(&now);
    let clock = ContinuationClock::new(move || *reader.lock());
    (now, clock)
}

fn obj(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("expected JSON object, got {other}"),
    }
}

fn structured(result: &CallToolResult) -> &Value {
    result
        .structured_content
        .as_ref()
        .expect("structuredContent present")
}

fn hello_ok(id: &RequestId, timeouts: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocol_version": "0.1",
            "product": "collie",
            "product_version": "0.1.0",
            "engine_instance": "01continuationtestengine00",
            "max_calls_in_flight": 16,
            "timeouts": timeouts,
        }
    })
}

async fn write_line<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) {
    let mut bytes = serde_json::to_vec(value).unwrap();
    bytes.push(b'\n');
    writer.write_all(&bytes).await.unwrap();
    writer.flush().await.unwrap();
}

async fn read_message<R: tokio::io::AsyncRead + Unpin>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
) -> Option<Message> {
    let line = lines.next_line().await.ok()??;
    serde_json::from_str(&line).ok()
}

async fn read_next_tool_request<R: tokio::io::AsyncRead + Unpin>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
) -> Option<Request> {
    loop {
        match read_message(lines).await? {
            Message::Request(req) if req.method == "events.subscribe" => {}
            Message::Notification(notif) if notif.method == "$/credit" => {}
            Message::Request(req) => return Some(req),
            Message::Notification(_) | Message::Response(_) | Message::Error(_) => {}
        }
    }
}

async fn start_in_memory_continuation<F, Fut>(
    profile: ResolvedProfile,
    continuation: Option<ContinuationConfig>,
    engine_fn: F,
) -> (rmcp::service::RunningService<RoleClient, ()>, TaskTracker)
where
    F: FnOnce(DuplexStream) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let tasks = TaskTracker::new();
    let (mcp_engine_side, fake_engine_side) = tokio::io::duplex(64 * 1024);
    tasks.spawn(engine_fn(fake_engine_side));

    let config = EngineLinkConfig {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.1.0").unwrap(),
        token: None,
        live_view_base_url: None,
        redirect_dialer: None,
        connect_timeout: None,
    };
    let (link, _hello) = EngineLink::connect(mcp_engine_side, config)
        .await
        .expect("engine link hello succeeded");

    let server = McpServer::new(
        ServerOptions {
            product: Product::Collie,
            version: "0.1.0".to_owned(),
            profile,
            resources: ResourceStore::default(),
            continuation,
        },
        link,
    );

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    tasks.spawn(async move {
        let _ = transports::serve_io(server, server_read, server_write).await;
    });

    let (client_read, client_write) = tokio::io::split(client_io);
    let client = ().serve((client_read, client_write)).await.expect("rmcp client initialized");

    (client, tasks)
}

#[test]
fn browser_tools_list_with_continuation_stays_within_ceilings() {
    assert_profile_within_caps(&BROWSER_CAP);
}

#[test]
fn crawl_tools_list_with_continuation_stays_within_ceilings() {
    assert_profile_within_caps(&CRAWL_CAP);
}

fn assert_profile_within_caps(cap: &ToolsListCap) {
    let tools = cap.resolve().with_continuation().list_tools();
    cap.check(&tools)
        .expect("continuation fits the profile budget");
    assert!(
        tools
            .iter()
            .any(|tool| tool.name.as_ref() == CONTINUATION_READ_TOOL_NAME),
        "enabled profile must advertise continuation_read"
    );
    assert!(
        tools
            .iter()
            .any(|tool| tool.name.as_ref() == CONTINUATION_CANCEL_TOOL_NAME),
        "enabled profile must advertise continuation_cancel"
    );
}

/// Covers: `setting:mcp.continuation.enabled`, `error:continuation_unsupported`
#[test]
fn disabled_by_default_adds_zero_tools_and_refuses_before_engine() {
    let rt = test_runtime();
    rt.block_on(async {
        let engine_calls = Arc::new(AtomicUsize::new(0));
        let engine_calls_bg = Arc::clone(&engine_calls);

        let profile = ResolvedProfile::for_product(Product::Collie, ProfileName::Browser);
        let (client, tasks) =
            start_in_memory_continuation(profile, None, move |engine_io| async move {
                let (r, mut w) = tokio::io::split(engine_io);
                let mut lines = BufReader::new(r).lines();
                if let Some(Message::Request(hello)) = read_message(&mut lines).await {
                    write_line(&mut w, &hello_ok(&hello.id, &json!([]))).await;
                }
                while let Some(req) = read_next_tool_request(&mut lines).await {
                    engine_calls_bg.fetch_add(1, Ordering::SeqCst);
                    write_line(
                        &mut w,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req.id,
                            "result": { "url": "https://ordinary.test", "status": 200 }
                        }),
                    )
                    .await;
                }
            })
            .await;

        // 1. Discovery omits experimental["goodfetch/continuation"] when disabled.
        let info = client.peer_info().expect("server info");
        let has_experimental = info
            .capabilities
            .experimental
            .as_ref()
            .is_some_and(|exp| exp.contains_key("goodfetch/continuation"));
        assert!(
            !has_experimental,
            "disabled server must not advertise goodfetch/continuation"
        );

        // 2. tools/list omits continuation tools and keeps page_goto schema untouched.
        let tools = client.list_all_tools().await.expect("list tools");
        assert!(
            !tools.iter().any(|t| t.name == CONTINUATION_READ_TOOL_NAME
                || t.name == CONTINUATION_CANCEL_TOOL_NAME)
        );
        let page_goto = tools
            .iter()
            .find(|t| t.name == "page_goto")
            .expect("page_goto present");
        let props = page_goto
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .expect("properties");
        assert!(
            !props.contains_key("continuation"),
            "disabled profile must not add continuation property to page_goto"
        );

        // 3. Passing `continuation` on page_goto or calling continuation_read/cancel fails closed BEFORE engine.
        let refused_call = client
            .call_tool(
                CallToolRequestParams::new("page_goto").with_arguments(obj(json!({
                    "page_id": "p1",
                    "url": "https://example.test",
                    "timeout": 5000,
                    "continuation": { "wait_ms": 50 }
                }))),
            )
            .await
            .expect("refused tool call");
        assert_eq!(refused_call.is_error, Some(true));
        assert_eq!(
            structured(&refused_call)["code"],
            "continuation_unsupported"
        );
        assert_eq!(structured(&refused_call)["reason"], "disabled");

        let refused_read = client
            .call_tool(
                CallToolRequestParams::new(CONTINUATION_READ_TOOL_NAME).with_arguments(obj(
                    json!({
                        "continuation_id": "0000"
                    }),
                )),
            )
            .await
            .expect("refused read");
        assert_eq!(refused_read.is_error, Some(true));
        assert_eq!(
            structured(&refused_read)["code"],
            "continuation_unsupported"
        );

        let refused_cancel = client
            .call_tool(
                CallToolRequestParams::new(CONTINUATION_CANCEL_TOOL_NAME)
                    .with_arguments(obj(json!({ "continuation_id": "0000" }))),
            )
            .await
            .expect("refused cancel");
        assert_eq!(refused_cancel.is_error, Some(true));
        assert_eq!(
            structured(&refused_cancel)["code"],
            "continuation_unsupported"
        );
        assert_eq!(
            engine_calls.load(Ordering::SeqCst),
            0,
            "refused continuation requests must send zero engine calls"
        );

        // 4. Ordinary invocation (without `continuation`) works unchanged.
        let ordinary = client
            .call_tool(
                CallToolRequestParams::new("page_goto").with_arguments(obj(json!({
                    "page_id": "p1",
                    "url": "https://ordinary.test"
                }))),
            )
            .await
            .expect("ordinary page_goto");
        assert_ne!(ordinary.is_error, Some(true));
        assert_eq!(structured(&ordinary)["url"], "https://ordinary.test");
        assert_eq!(engine_calls.load(Ordering::SeqCst), 1);

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

/// Covers: `setting:mcp.continuation.enabled`, `setting:mcp.continuation.retention_ms`, `setting:mcp.continuation.max_concurrent_calls`, `setting:mcp.continuation.max_retained_bytes`, `setting:mcp.continuation.max_read_bytes`, `setting:mcp.continuation.max_wait_ms`
#[test]
fn enabled_discovery_schemas_and_tools_list_caps_stay_within_ceilings() {
    // 1. Enforced wire-byte and o200k_base token ceilings stay respected even with continuation enabled (AV 6).
    assert_profile_within_caps(&FULL_CAP);

    // 2. Profiles with zero eligible operations (`run`, `data`) remain untouched.
    let run_plain = ResolvedProfile::for_product(Product::Collie, ProfileName::Run);
    let run_cont =
        ResolvedProfile::for_product(Product::Collie, ProfileName::Run).with_continuation();
    assert_eq!(
        tools_list_wire_bytes(&run_plain.list_tools()),
        tools_list_wire_bytes(&run_cont.list_tools()),
        "run profile has zero eligible operations and must not add continuation tools"
    );
    assert!(run_cont.continuation_eligible_tools().is_none());

    // 3. Discovery advertises experimental["goodfetch/continuation"] and strips `continuation` before engine (AV 6).
    let rt = test_runtime();
    rt.block_on(async {
        let seen_params = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen_bg = Arc::clone(&seen_params);
        let (_, clock) = step_clock(1_700_000_000_000);
        let config = ContinuationConfig {
            limits: default_limits(),
            clock,
        };
        let profile =
            ResolvedProfile::for_product(Product::Collie, ProfileName::Browser).with_continuation();

        let (client, tasks) =
            start_in_memory_continuation(profile, Some(config), move |engine_io| async move {
                let (r, mut w) = tokio::io::split(engine_io);
                let mut lines = BufReader::new(r).lines();
                if let Some(Message::Request(hello)) = read_message(&mut lines).await {
                    write_line(
                        &mut w,
                        &hello_ok(
                            &hello.id,
                            &json!([{
                                "key": "timeout.navigation",
                                "value": 15000,
                                "layer": "default"
                            }]),
                        ),
                    )
                    .await;
                }
                while let Some(req) = read_next_tool_request(&mut lines).await {
                    seen_bg
                        .lock()
                        .push(req.params.clone().unwrap_or(Value::Null));
                    write_line(
                        &mut w,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req.id,
                            "result": { "url": "https://stripped.test", "status": 200 }
                        }),
                    )
                    .await;
                }
            })
            .await;

        let info = client.peer_info().expect("server info");
        let discovery = info
            .capabilities
            .experimental
            .as_ref()
            .and_then(|exp| exp.get("goodfetch/continuation"))
            .expect("goodfetch/continuation experimental capability present");
        assert_eq!(discovery["read_tool"], CONTINUATION_READ_TOOL_NAME);
        assert_eq!(discovery["cancel_tool"], CONTINUATION_CANCEL_TOOL_NAME);
        assert_eq!(discovery["limits"]["retention_ms"], 60_000);
        assert_eq!(discovery["limits"]["max_concurrent_calls"], 8);
        assert_eq!(discovery["limits"]["max_retained_bytes"], 256 * 1024);
        assert_eq!(discovery["limits"]["max_read_bytes"], 64 * 1024);
        assert_eq!(discovery["limits"]["max_wait_ms"], 5_000);
        assert!(
            discovery["eligible_tools"]
                .as_array()
                .is_some_and(|list| list.iter().any(|v| v == "page_goto"))
        );

        // Call page_goto omitting explicit `timeout` (relying on finite HelloResult.timeouts)
        // and verify `continuation` is stripped before reaching the engine.
        let reply = client
            .call_tool(
                CallToolRequestParams::new("page_goto").with_arguments(obj(json!({
                    "page_id": "p1",
                    "url": "https://stripped.test",
                    "continuation": { "wait_ms": 500 }
                }))),
            )
            .await
            .expect("continued page_goto");
        assert_ne!(reply.is_error, Some(true));
        let recorded = seen_params.lock();
        assert_eq!(recorded.len(), 1);
        assert!(
            recorded[0].get("continuation").is_none(),
            "MCP-only `continuation` key must be stripped before engine dispatch: {}",
            recorded[0]
        );

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

fn assert_admit_reason(
    store: &ContinuationStore,
    req: &AdmissionRequest<'_>,
    expected: ContinuationUnsupportedReason,
) {
    let err = store.admit(req).expect_err("admission must refuse");
    assert_eq!(err.data.code, "continuation_unsupported");
    let expected_str = serde_json::to_value(expected).unwrap();
    assert_eq!(
        err.data.details.get("reason"),
        Some(&expected_str),
        "unexpected refusal details: {:?}",
        err.data.details
    );
}

/// Covers: `error:continuation_unsupported`, `setting:mcp.continuation.retention_ms`, `setting:mcp.continuation.max_concurrent_calls`, `setting:mcp.continuation.max_retained_bytes`, `setting:mcp.continuation.max_read_bytes`, `setting:mcp.continuation.max_wait_ms`
#[test]
fn admission_refuses_unconfigured_limits_run_ids_ineligible_and_unbounded_before_engine() {
    let (_, clock) = step_clock(1_700_000_000_000);

    // 1. Every unset limit fails closed with `unconfigured_limits` (D1: zero invented numeric defaults).
    let missing_configs = [
        ContinuationLimits {
            retention_ms: None,
            ..default_limits()
        },
        ContinuationLimits {
            max_concurrent_calls: None,
            ..default_limits()
        },
        ContinuationLimits {
            max_retained_bytes: None,
            ..default_limits()
        },
        ContinuationLimits {
            max_read_bytes: None,
            ..default_limits()
        },
        ContinuationLimits {
            max_wait_ms: None,
            ..default_limits()
        },
    ];
    let ok_args = obj(json!({ "page_id": "p1", "timeout": 5000 }));
    for limits in missing_configs {
        let store = ContinuationStore::new(ContinuationConfig {
            limits,
            clock: clock.clone(),
        });
        assert_admit_reason(
            &store,
            &AdmissionRequest {
                caller: CallerIdentity::Stdio,
                profile: "browser",
                operation: "page.goto",
                class: OperationClass::Effect,
                policy: policy_for_operation("page.goto", Some("timeout.navigation")),
                arguments: &ok_args,
                resolved_engine_timeout_ms: Some(15_000),
                request: ContinuationCallRequest {
                    wait_ms: 50,
                    max_bytes: None,
                },
            },
            ContinuationUnsupportedReason::UnconfiguredLimits,
        );
        assert!(
            !limits.is_configured(),
            "incomplete limits must not advertise continuation"
        );
    }

    let store = ContinuationStore::new(ContinuationConfig {
        limits: default_limits(),
        clock,
    });

    // 2. Run-ID / #4034 Recipe & Preset operations are suppressed (`use_run_id`).
    let run_ops = [
        "run.start",
        "recipe.start",
        "catalog_run.start",
        "crawl.start",
        "run.records",
        "run.export",
    ];
    for op in run_ops {
        assert_admit_reason(
            &store,
            &AdmissionRequest {
                caller: CallerIdentity::Stdio,
                profile: "full",
                operation: op,
                class: OperationClass::Effect,
                policy: policy_for_operation(op, None),
                arguments: &ok_args,
                resolved_engine_timeout_ms: None,
                request: ContinuationCallRequest {
                    wait_ms: 50,
                    max_bytes: None,
                },
            },
            ContinuationUnsupportedReason::UseRunId,
        );
    }

    // 3. Ineligible operations refused (`operation_not_eligible`).
    assert_admit_reason(
        &store,
        &AdmissionRequest {
            caller: CallerIdentity::Stdio,
            profile: "browser",
            operation: "page.close",
            class: OperationClass::Effect,
            policy: policy_for_operation("page.close", None),
            arguments: &ok_args,
            resolved_engine_timeout_ms: None,
            request: ContinuationCallRequest {
                wait_ms: 50,
                max_bytes: None,
            },
        },
        ContinuationUnsupportedReason::OperationNotEligible,
    );

    // 4. Unisolated transport refused (`transport_not_isolated`).
    assert_admit_reason(
        &store,
        &AdmissionRequest {
            caller: CallerIdentity::Unisolated,
            profile: "browser",
            operation: "page.goto",
            class: OperationClass::Effect,
            policy: policy_for_operation("page.goto", Some("timeout.navigation")),
            arguments: &ok_args,
            resolved_engine_timeout_ms: Some(10_000),
            request: ContinuationCallRequest {
                wait_ms: 50,
                max_bytes: None,
            },
        },
        ContinuationUnsupportedReason::TransportNotIsolated,
    );

    // 5. Unbounded execution (`timeout: null` OR omitted without resolved engine timeout).
    let null_timeout = obj(json!({ "page_id": "p1", "timeout": null }));
    let no_timeout = obj(json!({ "page_id": "p1" }));
    assert_admit_reason(
        &store,
        &AdmissionRequest {
            caller: CallerIdentity::Stdio,
            profile: "browser",
            operation: "page.goto",
            class: OperationClass::Effect,
            policy: policy_for_operation("page.goto", Some("timeout.navigation")),
            arguments: &null_timeout,
            resolved_engine_timeout_ms: Some(10_000),
            request: ContinuationCallRequest {
                wait_ms: 50,
                max_bytes: None,
            },
        },
        ContinuationUnsupportedReason::UnboundedExecution,
    );
    assert_admit_reason(
        &store,
        &AdmissionRequest {
            caller: CallerIdentity::Stdio,
            profile: "browser",
            operation: "page.goto",
            class: OperationClass::Effect,
            policy: policy_for_operation("page.goto", Some("timeout.navigation")),
            arguments: &no_timeout,
            resolved_engine_timeout_ms: None,
            request: ContinuationCallRequest {
                wait_ms: 50,
                max_bytes: None,
            },
        },
        ContinuationUnsupportedReason::UnboundedExecution,
    );

    // 6. Retention window <= execution bound leaves no retrieval margin after completion.
    let too_long = obj(json!({ "page_id": "p1", "timeout": 60_000 }));
    assert_admit_reason(
        &store,
        &AdmissionRequest {
            caller: CallerIdentity::Stdio,
            profile: "browser",
            operation: "page.goto",
            class: OperationClass::Effect,
            policy: policy_for_operation("page.goto", Some("timeout.navigation")),
            arguments: &too_long,
            resolved_engine_timeout_ms: None,
            request: ContinuationCallRequest {
                wait_ms: 50,
                max_bytes: None,
            },
        },
        ContinuationUnsupportedReason::InsufficientRetentionWindow,
    );

    // 7. Out-of-range wait_ms, max_bytes, zero timeout, or unknown fields fail with `invalid_bound`.
    assert_admit_reason(
        &store,
        &AdmissionRequest {
            caller: CallerIdentity::Stdio,
            profile: "browser",
            operation: "page.goto",
            class: OperationClass::Effect,
            policy: policy_for_operation("page.goto", Some("timeout.navigation")),
            arguments: &ok_args,
            resolved_engine_timeout_ms: None,
            request: ContinuationCallRequest {
                wait_ms: 5_001,
                max_bytes: None,
            },
        },
        ContinuationUnsupportedReason::InvalidBound,
    );
    assert_admit_reason(
        &store,
        &AdmissionRequest {
            caller: CallerIdentity::Stdio,
            profile: "browser",
            operation: "page.goto",
            class: OperationClass::Effect,
            policy: policy_for_operation("page.goto", Some("timeout.navigation")),
            arguments: &ok_args,
            resolved_engine_timeout_ms: None,
            request: ContinuationCallRequest {
                wait_ms: 50,
                max_bytes: Some(64 * 1024 + 1),
            },
        },
        ContinuationUnsupportedReason::InvalidBound,
    );
    let zero_timeout = obj(json!({ "page_id": "p1", "timeout": 0 }));
    assert_admit_reason(
        &store,
        &AdmissionRequest {
            caller: CallerIdentity::Stdio,
            profile: "browser",
            operation: "page.goto",
            class: OperationClass::Effect,
            policy: policy_for_operation("page.goto", Some("timeout.navigation")),
            arguments: &zero_timeout,
            resolved_engine_timeout_ms: None,
            request: ContinuationCallRequest {
                wait_ms: 50,
                max_bytes: None,
            },
        },
        ContinuationUnsupportedReason::InvalidBound,
    );
    assert_eq!(
        ContinuationCallRequest::parse(&json!({ "wait_ms": 10, "extra": true }))
            .unwrap_err()
            .data
            .code,
        "continuation_unsupported"
    );
    assert_eq!(
        ContinuationReadParams::parse(&obj(json!({
            "continuation_id": "abc",
            "extra": 1
        })))
        .unwrap_err()
        .data
        .code,
        "continuation_unsupported"
    );
    assert_eq!(
        ContinuationCancelParams::parse(&obj(json!({
            "continuation_id": "abc",
            "extra": 1
        })))
        .unwrap_err()
        .data
        .code,
        "continuation_unsupported"
    );
    // Verify none of the refused admissions consumed any of the 8 concurrent slots.
    for _ in 0..8 {
        let _ = admit_stdio_page_goto(&store);
    }
    let full_err = store
        .admit(&AdmissionRequest {
            caller: CallerIdentity::Stdio,
            profile: "browser",
            operation: "page.goto",
            class: OperationClass::Effect,
            policy: policy_for_operation("page.goto", Some("timeout.navigation")),
            arguments: &ok_args,
            resolved_engine_timeout_ms: None,
            request: ContinuationCallRequest {
                wait_ms: 0,
                max_bytes: None,
            },
        })
        .expect_err("9th call must hit max_concurrent_calls");
    assert_eq!(full_err.data.code, "continuation_capacity_exceeded");
}

/// Covers: `setting:mcp.continuation.retention_ms`, `setting:mcp.continuation.max_read_bytes`, `setting:mcp.continuation.max_wait_ms`
#[test]
fn delayed_call_observes_running_progress_idempotent_cursor_repeat_and_zero_inline_base64() {
    let rt = test_runtime();
    rt.block_on(async {
        let (_, clock) = step_clock(1_700_000_000_000);
        let config = ContinuationConfig {
            limits: default_limits(),
            clock,
        };
        let profile =
            ResolvedProfile::for_product(Product::Collie, ProfileName::Full).with_continuation();

        let goto_invocations = Arc::new(AtomicUsize::new(0));
        let goto_invocations_bg = Arc::clone(&goto_invocations);
        let release_goto = CancellationToken::new();
        let release_goto_bg = release_goto.clone();
        let release_shot = CancellationToken::new();
        let release_shot_bg = release_shot.clone();

        let (client, tasks) =
            start_in_memory_continuation(profile, Some(config), move |engine_io| async move {
                let (r, mut w) = tokio::io::split(engine_io);
                let mut lines = BufReader::new(r).lines();
                if let Some(Message::Request(hello)) = read_message(&mut lines).await {
                    write_line(&mut w, &hello_ok(&hello.id, &json!([]))).await;
                }
                while let Some(req) = read_next_tool_request(&mut lines).await {
                    let req_num = match &req.id {
                        RequestId::Number(n) => *n,
                        RequestId::Text(_) => 0,
                    };
                    if req.method == "page.goto" {
                        goto_invocations_bg.fetch_add(1, Ordering::SeqCst);
                        write_line(
                            &mut w,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "$/progress",
                                "params": {
                                    "call_id": req_num,
                                    "position": 1,
                                    "message": "connecting to origin"
                                }
                            }),
                        )
                        .await;
                        release_goto_bg.cancelled().await;
                        write_line(
                            &mut w,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "$/progress",
                                "params": {
                                    "call_id": req_num,
                                    "position": 2,
                                    "message": "document loaded"
                                }
                            }),
                        )
                        .await;
                        write_line(
                            &mut w,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": req.id,
                                "result": {
                                    "url": "https://delayed.test/done",
                                    "status": 200
                                }
                            }),
                        )
                        .await;
                    } else if req.method == "page.read" {
                        release_shot_bg.cancelled().await;
                        write_line(
                            &mut w,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": req.id,
                                "result": {
                                    "mime_type": "image/png",
                                    "data": "iVBORw0KGgo=",
                                    "resource_uri": "goodfetch://runs/r1/artifacts/shot.png"
                                }
                            }),
                        )
                        .await;
                    }
                }
            })
            .await;

        // 1. Delayed page_goto returns bounded partial progress-only page when wait_ms elapses.
        let initial = client
            .call_tool(
                CallToolRequestParams::new("page_goto").with_arguments(obj(json!({
                    "page_id": "p1",
                    "url": "https://delayed.test/done",
                    "timeout": 10_000,
                    "continuation": { "wait_ms": 30 }
                }))),
            )
            .await
            .expect("initial continued call");
        assert_ne!(initial.is_error, Some(true));
        let page0 = structured(&initial);
        assert_eq!(page0["status"], "running");
        assert_eq!(page0["has_more"], true);
        assert!(
            page0.get("result").is_none(),
            "no result while still running"
        );
        let cont_id = page0["continuation_id"]
            .as_str()
            .expect("256-bit hex handle")
            .to_owned();
        assert_eq!(cont_id.len(), 64);
        let expires_at = page0["expires_at"].as_str().unwrap().to_owned();
        let execution_deadline = page0["execution_deadline"].as_str().unwrap().to_owned();
        assert_ne!(expires_at, execution_deadline);

        // Wait until first progress item is recorded (progress-only while still running).
        let read0 = client
            .call_tool(
                CallToolRequestParams::new(CONTINUATION_READ_TOOL_NAME).with_arguments(obj(
                    json!({
                        "continuation_id": cont_id,
                        "cursor": 0,
                        "wait_ms": 500
                    }),
                )),
            )
            .await
            .expect("read cursor 0");
        let page0_first = structured(&read0).clone();
        assert_eq!(page0_first["status"], "running");
        assert_eq!(page0_first["items"].as_array().unwrap().len(), 1);
        assert_eq!(page0_first["items"][0]["message"], "connecting to origin");
        assert_eq!(page0_first["next_cursor"], 1);
        assert_eq!(page0_first["expires_at"], expires_at);

        // 2. Simulate lost response by repeating cursor 0 -> identical page, zero replay!
        let repeat0 = client
            .call_tool(
                CallToolRequestParams::new(CONTINUATION_READ_TOOL_NAME).with_arguments(obj(
                    json!({
                        "continuation_id": cont_id,
                        "cursor": 0,
                        "wait_ms": 0
                    }),
                )),
            )
            .await
            .expect("repeat cursor 0");
        assert_eq!(
            structured(&repeat0),
            &page0_first,
            "repeating the same cursor must return identical output"
        );
        assert_eq!(goto_invocations.load(Ordering::SeqCst), 1);

        // 3. Complete the delayed operation and read from cursor 1 to terminal output.
        // Because progress item 2 ("document loaded") and the terminal response arrive
        // as two sequential notifications, cursor 1 may wake on the progress item while
        // still "running"; advance cursor until "completed" so scheduling order never races.
        release_goto.cancel();
        let mut cursor = 1u64;
        let mut observed_messages: Vec<String> = Vec::new();
        let final_page = loop {
            let read = client
                .call_tool(
                    CallToolRequestParams::new(CONTINUATION_READ_TOOL_NAME).with_arguments(obj(
                        json!({
                            "continuation_id": cont_id,
                            "cursor": cursor,
                            "wait_ms": 1_000
                        }),
                    )),
                )
                .await
                .expect("read continuation toward completion");
            let page = structured(&read).clone();
            if let Some(items) = page["items"].as_array() {
                for item in items {
                    if let Some(msg) = item["message"].as_str() {
                        observed_messages.push(msg.to_owned());
                    }
                }
            }
            if page["status"] == "completed" {
                break page;
            }
            assert_eq!(page["status"], "running", "unexpected status: {page}");
            let next = page["next_cursor"].as_u64().expect("next_cursor");
            assert!(next > cursor, "cursor did not advance: {page}");
            cursor = next;
        };
        assert_eq!(final_page["status"], "completed");
        assert_eq!(final_page["has_more"], false);
        assert_eq!(observed_messages, vec!["document loaded".to_owned()]);
        assert_eq!(final_page["result"]["url"], "https://delayed.test/done");
        assert_eq!(final_page["result"]["status"], 200);
        assert_eq!(final_page["expires_at"], expires_at);

        // Repeating final cursor stays idempotent and never replays the Effect.
        let final_repeat = client
            .call_tool(
                CallToolRequestParams::new(CONTINUATION_READ_TOOL_NAME).with_arguments(obj(
                    json!({
                        "continuation_id": cont_id,
                        "cursor": cursor,
                        "wait_ms": 0
                    }),
                )),
            )
            .await
            .expect("repeat final cursor");
        assert_eq!(structured(&final_repeat), &final_page);
        assert_eq!(goto_invocations.load(Ordering::SeqCst), 1);

        // 4. Continued screenshot carries image in ContentBlock::image with zero inline base64 in JSON/text.
        let shot_init = client
            .call_tool(
                CallToolRequestParams::new("page_read").with_arguments(obj(json!({
                    "page_id": "p1",
                    "timeout": 5_000,
                    "continuation": { "wait_ms": 10 }
                }))),
            )
            .await
            .expect("continued screenshot start");
        let shot_id = structured(&shot_init)["continuation_id"]
            .as_str()
            .unwrap()
            .to_owned();
        release_shot.cancel();
        let shot_done = client
            .call_tool(
                CallToolRequestParams::new(CONTINUATION_READ_TOOL_NAME).with_arguments(obj(
                    json!({
                        "continuation_id": shot_id,
                        "cursor": 0,
                        "wait_ms": 1_000
                    }),
                )),
            )
            .await
            .expect("continued screenshot read");
        verify_zero_inline_base64_in_json(&shot_done)
            .expect("continued screenshot result must contain zero inline base64 in JSON/text");
        assert!(
            shot_done
                .content
                .iter()
                .any(|block| block.as_image().is_some()),
            "continued screenshot must carry ContentBlock::image"
        );

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

/// Covers: `error:continuation_capacity_exceeded`, `setting:mcp.continuation.max_concurrent_calls`, `setting:mcp.continuation.max_retained_bytes`
#[test]
fn capacity_caps_refuse_and_truncation_preserves_late_failure_and_panic() {
    let rt = test_runtime();
    rt.block_on(async {
        let (_, clock) = step_clock(1_700_000_000_000);
        let tiny_limits = ContinuationLimits {
            retention_ms: Some(60_000),
            max_concurrent_calls: Some(1),
            max_retained_bytes: Some(160),
            max_read_bytes: Some(1024),
            max_wait_ms: Some(5_000),
        };
        let store = ContinuationStore::new(ContinuationConfig {
            limits: tiny_limits,
            clock: clock.clone(),
        });
        let args = obj(json!({ "page_id": "p1", "timeout": 5_000 }));
        let req = AdmissionRequest {
            caller: CallerIdentity::Stdio,
            profile: "browser",
            operation: "page.goto",
            class: OperationClass::Effect,
            policy: policy_for_operation("page.goto", Some("timeout.navigation")),
            arguments: &args,
            resolved_engine_timeout_ms: None,
            request: ContinuationCallRequest {
                wait_ms: 0,
                max_bytes: None,
            },
        };

        // 1. max_concurrent_calls = 1 refuses second admission BEFORE engine.
        let first = store.admit(&req).expect("first admitted");
        let cap_err = store
            .admit(&req)
            .expect_err("second must hit max_concurrent_calls");
        assert_eq!(cap_err.data.code, "continuation_capacity_exceeded");
        assert_eq!(cap_err.data.details["limit"], "max_concurrent_calls");
        assert_eq!(cap_err.data.details["max"], 1);

        // 2. Truncation from progress overflow MUST NOT mask a late failure (AV 2).
        store.record_progress(
            &first.continuation_id,
            ProgressUpdate {
                progress: 1.0,
                total: Some(2.0),
                message: "x".repeat(400),
            },
        );
        store.finish_error(
            &first.continuation_id,
            ErrorObject::from_definition(
                &goodfetch_protocol::page::NAVIGATION_FAILED,
                "origin returned 503".to_owned(),
                Map::new(),
            ),
        );
        let failed_page = store
            .read(
                &CallerIdentity::Stdio,
                "browser",
                &ContinuationReadParams {
                    continuation_id: first.continuation_id.clone(),
                    cursor: 0,
                    wait_ms: 0,
                    max_bytes: None,
                },
                CancellationToken::new(),
            )
            .await
            .expect("read truncated late failure");
        assert_eq!(failed_page.status, ContinuationStatus::Failed);
        assert!(
            failed_page.truncated,
            "progress overflow must set truncated=true"
        );
        let err = failed_page
            .error
            .as_ref()
            .expect("late failure must never be masked by truncation");
        assert_eq!(err.code, "navigation_failed");

        // 3. max_retained_bytes capacity refusal & late engine_panicked preserved after truncation (AC 6 + AV 2).
        let byte_store = ContinuationStore::new(ContinuationConfig {
            limits: ContinuationLimits {
                retention_ms: Some(60_000),
                max_concurrent_calls: Some(4),
                max_retained_bytes: Some(128),
                max_read_bytes: Some(1024),
                max_wait_ms: Some(5_000),
            },
            clock,
        });
        let a = byte_store.admit(&req).expect("a admitted (64 B)");
        let b = byte_store.admit(&req).expect("b admitted (128 B)");
        let bytes_err = byte_store
            .admit(&req)
            .expect_err("c must hit max_retained_bytes");
        assert_eq!(bytes_err.data.code, "continuation_capacity_exceeded");
        assert_eq!(bytes_err.data.details["limit"], "max_retained_bytes");
        assert_eq!(bytes_err.data.details["max"], 128);

        byte_store.record_progress(
            &a.continuation_id,
            ProgressUpdate {
                progress: 1.0,
                total: None,
                message: "overflow-progress-payload".repeat(20),
            },
        );
        let mut panic_details = Map::new();
        panic_details.insert("ended".to_owned(), json!("call"));
        byte_store.finish_error(
            &a.continuation_id,
            ErrorObject::from_definition(
                &goodfetch_protocol::connection::ENGINE_PANICKED,
                "engine panicked on call".to_owned(),
                panic_details,
            ),
        );
        let panic_page = byte_store
            .read(
                &CallerIdentity::Stdio,
                "browser",
                &ContinuationReadParams {
                    continuation_id: a.continuation_id.clone(),
                    cursor: 0,
                    wait_ms: 0,
                    max_bytes: None,
                },
                CancellationToken::new(),
            )
            .await
            .expect("read late panic");
        assert_eq!(panic_page.status, ContinuationStatus::Failed);
        assert!(panic_page.truncated);
        assert_eq!(
            panic_page.error.as_ref().expect("panic error").code,
            "engine_panicked"
        );
        byte_store.release_undispatched(&b.continuation_id);
    });
}

fn admit_stdio_page_goto(store: &ContinuationStore) -> crate::continuation::AdmittedContinuation {
    let args = obj(json!({ "page_id": "p1", "timeout": 5_000 }));
    store
        .admit(&AdmissionRequest {
            caller: CallerIdentity::Stdio,
            profile: "browser",
            operation: "page.goto",
            class: OperationClass::Effect,
            policy: policy_for_operation("page.goto", Some("timeout.navigation")),
            arguments: &args,
            resolved_engine_timeout_ms: None,
            request: ContinuationCallRequest {
                wait_ms: 0,
                max_bytes: None,
            },
        })
        .expect("admitted")
}

/// Covers: `error:continuation_expired`, `error:continuation_read_cancelled`, `setting:mcp.continuation.retention_ms`
#[test]
fn expiry_evicts_without_extension_and_read_cancel_preserves_running_call() {
    let rt = test_runtime();
    rt.block_on(async {
        let (now_ms, clock) = step_clock(1_700_000_000_000);
        let store = Arc::new(ContinuationStore::new(ContinuationConfig {
            limits: ContinuationLimits {
                retention_ms: Some(10_000),
                max_concurrent_calls: Some(1),
                max_retained_bytes: Some(64 * 1024),
                max_read_bytes: Some(16 * 1024),
                max_wait_ms: Some(5_000),
            },
            clock,
        }));
        let admitted = admit_stdio_page_goto(&store);

        // 1. Cancelling a blocking `continuation_read` returns `continuation_read_cancelled`,
        // keeps the underlying call running, and never extends `expires_at` (AV 4).
        let tasks = TaskTracker::new();
        let read_ct = CancellationToken::new();
        let cancel_trigger = read_ct.clone();
        let store_reader = Arc::clone(&store);
        let id_reader = admitted.continuation_id.clone();
        let read_task = tasks.spawn(async move {
            store_reader
                .read(
                    &CallerIdentity::Stdio,
                    "browser",
                    &ContinuationReadParams {
                        continuation_id: id_reader,
                        cursor: 0,
                        wait_ms: 4_000,
                        max_bytes: None,
                    },
                    read_ct,
                )
                .await
        });
        tokio::task::yield_now().await;
        cancel_trigger.cancel();
        let read_err = read_task
            .await
            .expect("join read task")
            .expect_err("cancelled read returns error");
        tasks.close();
        tasks.wait().await;
        assert_eq!(read_err.data.code, "continuation_read_cancelled");
        assert_eq!(
            read_err.data.details["continuation_id"],
            admitted.continuation_id
        );
        assert_eq!(read_err.data.details["expires_at"], admitted.expires_at);

        // Underlying call completes afterwards and keeps the exact fixed `expires_at`.
        *now_ms.lock() += 4_000;
        store.finish_success(&admitted.continuation_id, json!({ "status": 200 }));
        let completed = store
            .read(
                &CallerIdentity::Stdio,
                "browser",
                &ContinuationReadParams {
                    continuation_id: admitted.continuation_id.clone(),
                    cursor: 0,
                    wait_ms: 0,
                    max_bytes: None,
                },
                CancellationToken::new(),
            )
            .await
            .expect("read after cancelled wait succeeds");
        assert_eq!(completed.status, ContinuationStatus::Completed);
        assert_eq!(
            completed.expires_at, admitted.expires_at,
            "rereads must never extend fixed expires_at"
        );

        // 2. Crossing fixed `expires_at` evicts entry: owner gets `continuation_expired`,
        // while a different caller still gets `continuation_not_found`.
        *now_ms.lock() = 1_700_000_010_000;
        let expired_err = store
            .read(
                &CallerIdentity::Stdio,
                "browser",
                &ContinuationReadParams {
                    continuation_id: admitted.continuation_id.clone(),
                    cursor: 0,
                    wait_ms: 0,
                    max_bytes: None,
                },
                CancellationToken::new(),
            )
            .await
            .expect_err("owner read after expiry must fail");
        assert_eq!(expired_err.data.code, "continuation_expired");
        assert_eq!(expired_err.data.details["expires_at"], admitted.expires_at);
        // Proves eviction freed the single `max_concurrent_calls = 1` slot via the public boundary.
        let replacement = admit_stdio_page_goto(&store);
        store.release_undispatched(&replacement.continuation_id);

        let foreign_err = store
            .read(
                &CallerIdentity::HttpSession {
                    session_id: "other-session".to_owned(),
                    principal: None,
                },
                "browser",
                &ContinuationReadParams {
                    continuation_id: admitted.continuation_id,
                    cursor: 0,
                    wait_ms: 0,
                    max_bytes: None,
                },
                CancellationToken::new(),
            )
            .await
            .expect_err("non-owner after expiry must still get continuation_not_found");
        assert_eq!(foreign_err.data.code, "continuation_not_found");
    });
}

/// Covers: `error:continuation_owner_lost`, `error:continuation_not_found`
#[test]
fn cancel_distinguishes_confirmed_cancelled_completed_before_cancel_and_owner_lost() {
    let rt = test_runtime();
    rt.block_on(async {
        let (_, clock) = step_clock(1_700_000_000_000);
        let config = ContinuationConfig {
            limits: default_limits(),
            clock,
        };
        let profile =
            ResolvedProfile::for_product(Product::Collie, ProfileName::Browser).with_continuation();

        // Case A & B & C over in-memory engine:
        // 1st call: engine confirms `$/cancel` with `call_cancelled` (-32006 Unavailable).
        // 2nd call: engine answers normal completion when `$/cancel` arrives (AV 1 cancel-vs-delivery race!).
        // 3rd call: engine drops connection mid-call -> `continuation_owner_lost` with `uncertain_effect: true`.
        let (client, tasks) =
            start_in_memory_continuation(profile, Some(config), move |engine_io| async move {
                let (r, mut w) = tokio::io::split(engine_io);
                let mut lines = BufReader::new(r).lines();
                if let Some(Message::Request(hello)) = read_message(&mut lines).await {
                    write_line(&mut w, &hello_ok(&hello.id, &json!([]))).await;
                }

                // Call 1: wait for $/cancel, reply with canonical call_cancelled (-32006 Unavailable).
                let req1 = read_next_tool_request(&mut lines).await.expect("req 1");
                loop {
                    if let Some(Message::Notification(n)) = read_message(&mut lines).await
                        && n.method == "$/cancel"
                    {
                        let err = cancelled_call(CancelledBy::Client, "cancelled by caller");
                        write_line(
                            &mut w,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": req1.id,
                                "error": err
                            }),
                        )
                        .await;
                        break;
                    }
                }

                // Call 2 (AV 1): wait for $/cancel, deliver normal completion instead (winning race).
                let req2 = read_next_tool_request(&mut lines).await.expect("req 2");
                loop {
                    if let Some(Message::Notification(n)) = read_message(&mut lines).await
                        && n.method == "$/cancel"
                    {
                        write_line(
                            &mut w,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": req2.id,
                                "result": { "url": "https://effect-won-race.test", "status": 200 }
                            }),
                        )
                        .await;
                        break;
                    }
                }

                // Call 3: accept request and immediately drop stream (owner / engine connection lost).
                let _req3 = read_next_tool_request(&mut lines).await.expect("req 3");
                drop(w);
                drop(lines);
            })
            .await;

        // 1. Confirmed cancellation -> `call_cancelled` (`Unavailable`, `-32006`).
        let init1 = client
            .call_tool(
                CallToolRequestParams::new("page_goto").with_arguments(obj(json!({
                    "page_id": "p1",
                    "url": "https://cancel-me.test",
                    "timeout": 10_000,
                    "continuation": { "wait_ms": 0 }
                }))),
            )
            .await
            .expect("start call 1");
        let id1 = structured(&init1)["continuation_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let cancelled = client
            .call_tool(
                CallToolRequestParams::new(CONTINUATION_CANCEL_TOOL_NAME).with_arguments(obj(
                    json!({
                        "continuation_id": id1,
                        "wait_ms": 1_000
                    }),
                )),
            )
            .await
            .expect("cancel call 1");
        let page1 = structured(&cancelled);
        assert_eq!(page1["status"], "cancelled");
        assert_eq!(page1["cancellation"]["state"], "confirmed_cancelled");
        assert_eq!(page1["cancellation"]["uncertain_effect"], false);
        assert_eq!(page1["error"]["code"], "call_cancelled");
        assert_eq!(page1["error"]["group"], "unavailable");

        // 2. Cancel-vs-delivery race on an Effect -> normal completion wins atomically (AV 1)!
        let init2 = client
            .call_tool(
                CallToolRequestParams::new("page_goto").with_arguments(obj(json!({
                    "page_id": "p1",
                    "url": "https://effect-won-race.test",
                    "timeout": 10_000,
                    "continuation": { "wait_ms": 0 }
                }))),
            )
            .await
            .expect("start call 2");
        let id2 = structured(&init2)["continuation_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let raced = client
            .call_tool(
                CallToolRequestParams::new(CONTINUATION_CANCEL_TOOL_NAME).with_arguments(obj(
                    json!({
                        "continuation_id": id2,
                        "wait_ms": 1_000
                    }),
                )),
            )
            .await
            .expect("cancel call 2");
        let page2 = structured(&raced);
        assert_eq!(page2["status"], "completed");
        assert_eq!(page2["cancellation"]["state"], "completed_before_cancel");
        assert_eq!(page2["result"]["url"], "https://effect-won-race.test");

        // 3. Engine connection lost -> `continuation_owner_lost` with `uncertain_effect: true`.
        let init3 = client
            .call_tool(
                CallToolRequestParams::new("page_goto").with_arguments(obj(json!({
                    "page_id": "p1",
                    "url": "https://owner-lost.test",
                    "timeout": 10_000,
                    "continuation": { "wait_ms": 0 }
                }))),
            )
            .await
            .expect("start call 3");
        let id3 = structured(&init3)["continuation_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let lost = client
            .call_tool(
                CallToolRequestParams::new(CONTINUATION_READ_TOOL_NAME).with_arguments(obj(
                    json!({
                        "continuation_id": id3,
                        "cursor": 0,
                        "wait_ms": 1_000
                    }),
                )),
            )
            .await
            .expect("read lost call 3");
        let page3 = structured(&lost);
        assert_eq!(page3["status"], "lost");
        assert_eq!(page3["error"]["code"], "continuation_owner_lost");
        assert_eq!(page3["cancellation"]["uncertain_effect"], true);

        // 4. Unconfirmed cancel on an Effect (`wait_ms: 0`) preserves `uncertain_effect: true`.
        let (_, clock2) = step_clock(1_700_000_000_000);
        let store = ContinuationStore::new(ContinuationConfig {
            limits: default_limits(),
            clock: clock2,
        });
        let admitted = admit_stdio_page_goto(&store);
        let unconfirmed = store
            .cancel(
                &CallerIdentity::Stdio,
                "browser",
                &ContinuationCancelParams {
                    continuation_id: admitted.continuation_id.clone(),
                    wait_ms: 0,
                },
                CancellationToken::new(),
            )
            .await
            .expect("unconfirmed cancel");
        assert_eq!(unconfirmed.status, ContinuationStatus::Running);
        assert_eq!(
            unconfirmed.cancellation.state,
            CancellationStateKind::CancelRequested
        );
        assert!(unconfirmed.cancellation.uncertain_effect);

        // Unknown handle returns `continuation_not_found`.
        let unknown = store
            .read(
                &CallerIdentity::Stdio,
                "browser",
                &ContinuationReadParams {
                    continuation_id: "nonexistent".to_owned(),
                    cursor: 0,
                    wait_ms: 0,
                    max_bytes: None,
                },
                CancellationToken::new(),
            )
            .await
            .expect_err("unknown handle");
        assert_eq!(unknown.data.code, "continuation_not_found");

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

struct StaticJwksFetcher {
    issuer: String,
    jwks: Value,
}

impl OAuthMetadataFetcher for StaticJwksFetcher {
    fn fetch_json(
        &self,
        url: String,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + '_>> {
        Box::pin(async move {
            if url.contains("jwks") {
                Ok(self.jwks.clone())
            } else {
                Ok(json!({
                    "issuer": self.issuer,
                    "jwks_uri": format!("{}/jwks.json", self.issuer),
                }))
            }
        })
    }
}

#[derive(Default)]
struct InMemoryRevocationSet {
    revoked_jtis: Mutex<BTreeSet<String>>,
}

impl InMemoryRevocationSet {
    fn revoke(&self, jti: &str) {
        self.revoked_jtis.lock().insert(jti.to_owned());
    }
}

impl TokenRevocationChecker for Arc<InMemoryRevocationSet> {
    fn is_revoked(&self, token: &VerifiedToken) -> bool {
        token
            .jti
            .as_deref()
            .is_some_and(|jti| self.revoked_jtis.lock().contains(jti))
    }
}

fn sign_ed25519_jwt(key: &SigningKey, kid: &str, claims: &Value) -> String {
    let header = json!({ "alg": "EdDSA", "typ": "JWT", "kid": kid });
    let input = format!(
        "{}.{}",
        BASE64URL_NOPAD.encode(header.to_string().as_bytes()),
        BASE64URL_NOPAD.encode(claims.to_string().as_bytes()),
    );
    let sig = key.sign(input.as_bytes());
    format!("{input}.{}", BASE64URL_NOPAD.encode(&sig.to_bytes()))
}

/// Scripted connector for Streamable HTTP continuation isolation tests:
/// holds `page.goto` calls until `release` notifies, emits per-call progress
/// plus an untargeted `$/log` warning (testing AV 3 shared-link isolation!).
struct DelayedHttpConnector {
    tasks: TaskTracker,
    release: CancellationToken,
    engine_calls: Arc<AtomicUsize>,
}

impl EngineConnector for DelayedHttpConnector {
    fn connect(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<EngineLink, EngineLinkError>> + Send + '_>> {
        let tasks = self.tasks.clone();
        let release = self.release.clone();
        let engine_calls = Arc::clone(&self.engine_calls);
        Box::pin(async move {
            let (mcp_side, engine_side) = tokio::io::duplex(64 * 1024);
            tasks.spawn(async move {
                let (r, mut w) = tokio::io::split(engine_side);
                let mut lines = BufReader::new(r).lines();
                if let Some(Message::Request(hello)) = read_message(&mut lines).await {
                    write_line(&mut w, &hello_ok(&hello.id, &json!([]))).await;
                }
                let mut pending_replies = Vec::<(RequestId, Value)>::new();
                while let Some(req) = read_next_tool_request(&mut lines).await {
                    engine_calls.fetch_add(1, Ordering::SeqCst);
                    let req_num = match &req.id {
                        RequestId::Number(n) => *n,
                        RequestId::Text(_) => 0,
                    };
                    let url = req
                        .params
                        .as_ref()
                        .and_then(|p| p.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or("https://unknown.test")
                        .to_owned();
                    // Targeted progress for this invocation ONLY.
                    write_line(
                        &mut w,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "$/progress",
                            "params": {
                                "call_id": req_num,
                                "position": 1,
                                "message": format!("progress-for-{url}")
                            }
                        }),
                    )
                    .await;
                    // Untargeted warning (no run_id/call_id) — MUST NOT leak on shared links (AV 3)!
                    write_line(
                        &mut w,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "$/log",
                            "params": {
                                "level": "warn",
                                "message": "untargeted-shared-warning"
                            }
                        }),
                    )
                    .await;
                    pending_replies.push((req.id, json!({ "url": url, "status": 200 })));
                    if pending_replies.len() >= 2 {
                        release.cancelled().await;
                        for (id, result) in pending_replies.drain(..) {
                            write_line(
                                &mut w,
                                &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                            )
                            .await;
                        }
                    }
                }
            });

            let config = EngineLinkConfig {
                product: Product::Collie,
                product_version: ProductVersion::parse("0.1.0").unwrap(),
                token: None,
                live_view_base_url: None,
                redirect_dialer: None,
                connect_timeout: None,
            };
            let (link, _) = EngineLink::connect(mcp_side, config).await?;
            Ok(link)
        })
    }
}

async fn post_stateless_tool_call(
    http: &reqwest::Client,
    url: &str,
    bearer: &str,
    name: &str,
    arguments: Value,
) -> (reqwest::StatusCode, Value) {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments,
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": ProtocolVersion::V_2026_07_28.as_str(),
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": { "name": "stateless-cont-test", "version": "1.0.0" }
            }
        }
    });
    let resp = http
        .post(url)
        .header("Authorization", format!("Bearer {bearer}"))
        .header("Accept", "application/json, text/event-stream")
        .header(
            "MCP-Protocol-Version",
            ProtocolVersion::V_2026_07_28.as_str(),
        )
        .header("Mcp-Method", "tools/call")
        .header("Mcp-Name", name)
        .json(&body)
        .send()
        .await
        .expect("HTTP POST stateless MCP");
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    let parsed = parse_json_or_sse(&text);
    (status, parsed)
}

fn parse_json_or_sse(text: &str) -> Value {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        return v;
    }
    for line in text.lines() {
        if let Some(data) = line.strip_prefix("data:")
            && let Ok(v) = serde_json::from_str::<Value>(data.trim())
        {
            return v;
        }
    }
    Value::String(text.to_owned())
}

/// Covers: `error:continuation_not_found`, `error:continuation_unsupported`
#[test]
fn http_two_sessions_isolation_stateless_oauth_revocation_and_shared_link_progress() {
    let rt = test_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let cancellation = CancellationToken::new();
        let (_, clock) = step_clock(1_700_000_000_000);
        let cont_cfg = ContinuationConfig {
            limits: default_limits(),
            clock,
        };
        let profile =
            ResolvedProfile::for_product(Product::Collie, ProfileName::Browser).with_continuation();

        // --- Part 1: Loopback LaunchToken HTTP (2 stateful sessions + stateless refusal) ---
        let launch_token = "loopback-continuation-test-token".to_owned();
        let release_launch = CancellationToken::new();
        let launch_calls = Arc::new(AtomicUsize::new(0));
        let launch_connector = SharedEngineConnector::new(DelayedHttpConnector {
            tasks: tasks.clone(),
            release: release_launch.clone(),
            engine_calls: Arc::clone(&launch_calls),
        });
        let bound_launch = transports::BoundHttpServer::bind(
            transports::HttpServerConfig {
                bind: transports::DEFAULT_HTTP_BIND.parse().unwrap(),
                auth: transports::HttpAuth::LaunchToken(SecretString::from(launch_token.clone())),
                tls: transports::HttpTls::Plain,
                refusals: None,
                cancellation: cancellation.clone(),
            },
            ServerOptions {
                product: Product::Collie,
                version: "0.1.0".to_owned(),
                profile: profile.clone(),
                resources: ResourceStore::default(),
                continuation: Some(cont_cfg.clone()),
            },
            launch_connector,
        )
        .await
        .expect("bind loopback HTTP");
        let launch_url = bound_launch.url().to_owned();
        tasks.spawn(async move {
            let _ = bound_launch.serve().await;
        });

        let _ = crate::oauth::ring_provider().install_default();
        #[expect(
            clippy::disallowed_methods,
            reason = "in-process HTTP transport test uses reqwest client against loopback BoundHttpServer"
        )]
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();

        // 1a. Stateless 2026-07-28 + LaunchToken MUST be refused BEFORE engine (`transport_not_isolated`).
        let (st_status, st_body) = post_stateless_tool_call(
            &http,
            &launch_url,
            &launch_token,
            "page_goto",
            json!({
                "page_id": "p1",
                "url": "https://unisolated.test",
                "timeout": 5_000,
                "continuation": { "wait_ms": 0 }
            }),
        )
        .await;
        assert_eq!(st_status, 200, "stateless body: {st_body}");
        assert_eq!(st_body["result"]["isError"], true);
        assert_eq!(
            st_body["result"]["structuredContent"]["code"],
            "continuation_unsupported"
        );
        assert_eq!(
            st_body["result"]["structuredContent"]["reason"],
            "transport_not_isolated"
        );
        assert_eq!(
            launch_calls.load(Ordering::SeqCst),
            0,
            "unisolated stateless LaunchToken must never reach engine"
        );

        // 1b. Two stateful rmcp sessions: Session B presenting Session A's handle gets `continuation_not_found`.
        let client_a = ()
            .serve(StreamableHttpClientTransport::with_client(
                http.clone(),
                StreamableHttpClientTransportConfig::with_uri(launch_url.clone())
                    .auth_header(launch_token.clone()),
            ))
            .await
            .expect("client A init");
        let client_b = ()
            .serve(StreamableHttpClientTransport::with_client(
                http.clone(),
                StreamableHttpClientTransportConfig::with_uri(launch_url)
                    .auth_header(launch_token),
            ))
            .await
            .expect("client B init");

        let a_init = client_a
            .call_tool(CallToolRequestParams::new("page_goto").with_arguments(obj(json!({
                "page_id": "p1",
                "run_id": "run-auth-ref-1",
                "url": "https://session-a.test",
                "timeout": 10_000,
                "continuation": { "wait_ms": 0 }
            }))))
            .await
            .expect("session A start");
        let a_page = structured(&a_init);
        let a_handle = a_page["continuation_id"].as_str().unwrap().to_owned();
        // Authorized RunId outcome reference is preserved on the page.
        assert_eq!(
            serde_json::from_value::<OutcomeReference>(a_page["outcome_reference"].clone())
                .unwrap(),
            OutcomeReference::RunId {
                run_id: "run-auth-ref-1".to_owned()
            }
        );

        let b_probe = client_b
            .call_tool(
                CallToolRequestParams::new(CONTINUATION_READ_TOOL_NAME).with_arguments(obj(json!({
                    "continuation_id": a_handle,
                    "cursor": 0
                }))),
            )
            .await
            .expect("session B probe");
        let b_nonexistent = client_b
            .call_tool(
                CallToolRequestParams::new(CONTINUATION_READ_TOOL_NAME).with_arguments(obj(json!({
                    "continuation_id": "deadbeef",
                    "cursor": 0
                }))),
            )
            .await
            .expect("session B nonexistent");
        assert_eq!(b_probe.is_error, Some(true));
        assert_eq!(
            structured(&b_probe)["code"],
            "continuation_not_found",
            "cross-session read must fail with continuation_not_found"
        );
        assert_eq!(
            structured(&b_probe),
            structured(&b_nonexistent),
            "wrong-caller and unknown handle must be indistinguishable (AV 5)"
        );

        let _ = client_a.cancel().await;
        let _ = client_b.cancel().await;

        // --- Part 2: Stateless 2026-07-28 + OAuth 2.1 (2 callers on shared link + revocation) ---
        let issuer = "https://cont-oauth.issuer.test";
        let audience = "https://cont-mcp.local/mcp";
        let key = SigningKey::from_bytes(&[0x33; 32]);
        let kid = "ed25519-k1";
        let revocations = Arc::new(InMemoryRevocationSet::default());
        let oauth = Arc::new(
            OAuthResourceServer::new(
                OAuthConfig::new(issuer, audience).unwrap(),
                SharedOAuthMetadataFetcher::new(StaticJwksFetcher {
                    issuer: issuer.to_owned(),
                    jwks: json!({
                        "keys": [{
                            "kty": "OKP",
                            "crv": "Ed25519",
                            "kid": kid,
                            "x": BASE64URL_NOPAD.encode(key.verifying_key().as_bytes()),
                        }]
                    }),
                }),
                EpochSecondsClock::new(|| 1_700_000_000),
            )
            .with_revocation_checker(SharedRevocationChecker::new(Arc::clone(&revocations))),
        );

        let release_oauth = CancellationToken::new();
        let oauth_calls = Arc::new(AtomicUsize::new(0));
        let oauth_connector = SharedEngineConnector::new(DelayedHttpConnector {
            tasks: tasks.clone(),
            release: release_oauth.clone(),
            engine_calls: Arc::clone(&oauth_calls),
        });
        let bound_oauth = transports::BoundHttpServer::bind(
            transports::HttpServerConfig {
                bind: "127.0.0.1:0".parse().unwrap(),
                auth: transports::HttpAuth::OAuth(oauth),
                tls: transports::HttpTls::Plain,
                refusals: None,
                cancellation: cancellation.clone(),
            },
            ServerOptions {
                product: Product::Collie,
                version: "0.1.0".to_owned(),
                profile,
                resources: ResourceStore::default(),
                continuation: Some(cont_cfg),
            },
            oauth_connector,
        )
        .await
        .expect("bind OAuth HTTP");
        let oauth_url = bound_oauth.url().to_owned();
        tasks.spawn(async move {
            let _ = bound_oauth.serve().await;
        });

        let token_no_sub = sign_ed25519_jwt(
            &key,
            kid,
            &json!({ "iss": issuer, "aud": audience, "exp": 1_700_000_600, "jti": "jti-nosub" }),
        );
        let token_alice = sign_ed25519_jwt(
            &key,
            kid,
            &json!({ "iss": issuer, "aud": audience, "exp": 1_700_000_600, "sub": "alice", "jti": "jti-alice" }),
        );
        let token_bob = sign_ed25519_jwt(
            &key,
            kid,
            &json!({ "iss": issuer, "aud": audience, "exp": 1_700_000_600, "sub": "bob", "jti": "jti-bob" }),
        );

        // 2a. OAuth token without `sub` is refused BEFORE engine.
        let (ns_status, ns_body) = post_stateless_tool_call(
            &http,
            &oauth_url,
            &token_no_sub,
            "page_goto",
            json!({
                "page_id": "p1",
                "url": "https://nosub.test",
                "timeout": 5_000,
                "continuation": { "wait_ms": 0 }
            }),
        )
        .await;
        assert_eq!(ns_status, 200);
        assert_eq!(
            ns_body["result"]["structuredContent"]["reason"],
            "transport_not_isolated"
        );
        assert_eq!(oauth_calls.load(Ordering::SeqCst), 0);

        // 2b. Alice and Bob both start delayed calls on the SAME shared `stateless_link` (AV 3).
        let (a_st, a_body) = post_stateless_tool_call(
            &http,
            &oauth_url,
            &token_alice,
            "page_goto",
            json!({
                "page_id": "p1",
                "url": "https://alice.test",
                "timeout": 10_000,
                "continuation": { "wait_ms": 0 }
            }),
        )
        .await;
        assert_eq!(a_st, 200);
        let alice_id = a_body["result"]["structuredContent"]["continuation_id"]
            .as_str()
            .expect("alice handle")
            .to_owned();

        let (b_st, b_body) = post_stateless_tool_call(
            &http,
            &oauth_url,
            &token_bob,
            "page_goto",
            json!({
                "page_id": "p2",
                "url": "https://bob.test",
                "timeout": 10_000,
                "continuation": { "wait_ms": 0 }
            }),
        )
        .await;
        assert_eq!(b_st, 200);
        let bob_id = b_body["result"]["structuredContent"]["continuation_id"]
            .as_str()
            .expect("bob handle")
            .to_owned();
        assert_ne!(alice_id, bob_id);

        // Alice reads her own progress: sees ONLY `progress-for-https://alice.test`,
        // NEVER Bob's progress and NEVER `untargeted-shared-warning` (AV 3)!
        let (alice_read_status, alice_read_body) = post_stateless_tool_call(
            &http,
            &oauth_url,
            &token_alice,
            CONTINUATION_READ_TOOL_NAME,
            json!({ "continuation_id": alice_id, "cursor": 0, "wait_ms": 500 }),
        )
        .await;
        assert_eq!(alice_read_status, 200);
        let alice_items = alice_read_body["result"]["structuredContent"]["items"]
            .as_array()
            .expect("alice items");
        assert_eq!(alice_items.len(), 1);
        assert_eq!(alice_items[0]["message"], "progress-for-https://alice.test");

        // Bob cannot read Alice's handle -> `continuation_not_found`.
        let (bob_read_status, bob_read_body) = post_stateless_tool_call(
            &http,
            &oauth_url,
            &token_bob,
            CONTINUATION_READ_TOOL_NAME,
            json!({ "continuation_id": alice_id, "cursor": 0 }),
        )
        .await;
        assert_eq!(bob_read_status, 200);
        assert_eq!(bob_read_body["result"]["isError"], true);
        assert_eq!(
            bob_read_body["result"]["structuredContent"]["code"],
            "continuation_not_found"
        );

        // 2c. Revoking Alice's token BEFORE exp and BEFORE continuation expires_at
        // immediately rejects subsequent read/cancel with 401 Unauthorized (AV 5)!
        revocations.revoke("jti-alice");
        let (revoked_read_st, _) = post_stateless_tool_call(
            &http,
            &oauth_url,
            &token_alice,
            CONTINUATION_READ_TOOL_NAME,
            json!({ "continuation_id": alice_id, "cursor": 0 }),
        )
        .await;
        assert_eq!(
            revoked_read_st, 401,
            "revoked OAuth token must be rejected on continuation_read before expires_at"
        );
        let (revoked_cancel_st, _) = post_stateless_tool_call(
            &http,
            &oauth_url,
            &token_alice,
            CONTINUATION_CANCEL_TOOL_NAME,
            json!({ "continuation_id": alice_id }),
        )
        .await;
        assert_eq!(
            revoked_cancel_st, 401,
            "revoked OAuth token must be rejected on continuation_cancel before expires_at"
        );

        // Bob's call still completes cleanly on the shared link!
        // Because Bob's call already emitted progress at cursor 0, a read at
        // cursor 0 can return immediately while `status` is still `"running"`;
        // advance `cursor` to `next_cursor` until `"completed"` so scheduling
        // order between `release_oauth` and the HTTP read never races.
        release_oauth.cancel();
        let mut bob_cursor = 0u64;
        let mut bob_messages: Vec<String> = Vec::new();
        let bob_done = loop {
            let (bob_st, bob_body) = post_stateless_tool_call(
                &http,
                &oauth_url,
                &token_bob,
                CONTINUATION_READ_TOOL_NAME,
                json!({ "continuation_id": bob_id, "cursor": bob_cursor, "wait_ms": 5_000 }),
            )
            .await;
            assert_eq!(bob_st, 200);
            let page = bob_body["result"]["structuredContent"].clone();
            if let Some(items) = page["items"].as_array() {
                for item in items {
                    if let Some(msg) = item["message"].as_str() {
                        bob_messages.push(msg.to_owned());
                    }
                }
            }
            if page["status"] == "completed" {
                break page;
            }
            assert_eq!(page["status"], "running", "unexpected bob status: {page}");
            let next = page["next_cursor"].as_u64().expect("bob next_cursor");
            assert!(next > bob_cursor, "bob cursor did not advance: {page}");
            bob_cursor = next;
        };
        assert_eq!(bob_done["status"], "completed");
        assert_eq!(bob_done["has_more"], false);
        assert_eq!(
            bob_messages,
            vec!["progress-for-https://bob.test".to_owned()]
        );
        assert_eq!(bob_done["result"]["url"], "https://bob.test");

        cancellation.cancel();
        tasks.close();
        tasks.wait().await;
    });
}

/// Covers: `setting:mcp.continuation.max_retained_bytes`, `setting:mcp.continuation.max_read_bytes`
#[test]
fn screenshot_retention_bound_and_read_byte_caps_enforced_with_explicit_truncation() {
    let rt = test_runtime();
    rt.block_on(async {
        let (_, clock) = step_clock(1_700_000_000_000);

        // 1. Oversized screenshot (> max_retained_bytes) drops extracted_screenshot,
        // sets truncated=true, and keeps total_retained_bytes <= max_retained_bytes (B1).
        let shot_store = ContinuationStore::new(ContinuationConfig {
            limits: ContinuationLimits {
                retention_ms: Some(60_000),
                max_concurrent_calls: Some(4),
                max_retained_bytes: Some(320),
                max_read_bytes: Some(1024),
                max_wait_ms: Some(5_000),
            },
            clock: clock.clone(),
        });
        let shot_args = obj(json!({ "page_id": "p1", "timeout": 5_000 }));
        let shot_req = AdmissionRequest {
            caller: CallerIdentity::Stdio,
            profile: "browser",
            operation: "page.screenshot",
            class: OperationClass::Read,
            policy: policy_for_operation("page.screenshot", Some("timeout.action")),
            arguments: &shot_args,
            resolved_engine_timeout_ms: None,
            request: ContinuationCallRequest {
                wait_ms: 0,
                max_bytes: None,
            },
        };
        let oversized = shot_store.admit(&shot_req).expect("admit oversized shot");
        shot_store.finish_success(
            &oversized.continuation_id,
            json!({
                "mime_type": "image/png",
                "data": "A".repeat(10_000),
                "resource_uri": "goodfetch://runs/r1/artifacts/huge.png"
            }),
        );
        let oversized_page = shot_store
            .read(
                &CallerIdentity::Stdio,
                "browser",
                &ContinuationReadParams {
                    continuation_id: oversized.continuation_id.clone(),
                    cursor: 0,
                    wait_ms: 0,
                    max_bytes: None,
                },
                CancellationToken::new(),
            )
            .await
            .expect("read oversized shot");
        assert_eq!(oversized_page.status, ContinuationStatus::Completed);
        assert!(
            oversized_page.truncated,
            "oversized screenshot must set truncated=true"
        );
        assert!(
            oversized_page.extracted_screenshot.is_none(),
            "oversized screenshot must not retain uncounted image bytes"
        );
        // Proves total_retained_bytes remained <= max_retained_bytes (another 64 B admission fits).
        let sibling = shot_store
            .admit(&shot_req)
            .expect("retained bytes stayed within max_retained_bytes after dropping screenshot");
        shot_store.release_undispatched(&sibling.continuation_id);

        // 1b. Screenshot that FITS within max_retained_bytes IS charged against total_retained_bytes.
        let tight_shot_store = ContinuationStore::new(ContinuationConfig {
            limits: ContinuationLimits {
                retention_ms: Some(60_000),
                max_concurrent_calls: Some(4),
                max_retained_bytes: Some(260),
                max_read_bytes: Some(1024),
                max_wait_ms: Some(5_000),
            },
            clock: clock.clone(),
        });
        let fits = tight_shot_store.admit(&shot_req).expect("admit small shot");
        tight_shot_store.finish_success(
            &fits.continuation_id,
            json!({
                "mime_type": "image/png",
                "data": "B".repeat(120)
            }),
        );
        let fits_page = tight_shot_store
            .read(
                &CallerIdentity::Stdio,
                "browser",
                &ContinuationReadParams {
                    continuation_id: fits.continuation_id.clone(),
                    cursor: 0,
                    wait_ms: 0,
                    max_bytes: None,
                },
                CancellationToken::new(),
            )
            .await
            .expect("read fitted shot");
        assert!(!fits_page.truncated);
        assert!(fits_page.extracted_screenshot.is_some());
        let cap_err = tight_shot_store
            .admit(&shot_req)
            .expect_err("screenshot bytes must be charged against max_retained_bytes");
        assert_eq!(cap_err.data.code, "continuation_capacity_exceeded");
        assert_eq!(cap_err.data.details["limit"], "max_retained_bytes");

        // 2. max_read_bytes < result_bytes <= max_retained_bytes enforces bounded page &
        // explicit truncated=true in BOTH wait_initial fast-path AND continuation_read (B2).
        let read_cap_store = ContinuationStore::new(ContinuationConfig {
            limits: ContinuationLimits {
                retention_ms: Some(60_000),
                max_concurrent_calls: Some(4),
                max_retained_bytes: Some(64 * 1024),
                max_read_bytes: Some(256),
                max_wait_ms: Some(5_000),
            },
            clock: clock.clone(),
        });
        let content_args = obj(json!({ "page_id": "p1", "timeout": 5_000 }));
        let admitted_large = read_cap_store
            .admit(&AdmissionRequest {
                caller: CallerIdentity::Stdio,
                profile: "browser",
                operation: "page.content",
                class: OperationClass::Read,
                policy: policy_for_operation("page.content", Some("timeout.action")),
                arguments: &content_args,
                resolved_engine_timeout_ms: None,
                request: ContinuationCallRequest {
                    wait_ms: 0,
                    max_bytes: None,
                },
            })
            .expect("admit page.content");
        let large_value = json!({ "html": "Z".repeat(2_048) });
        let large_bytes = serde_json::to_vec(&large_value).unwrap().len();
        read_cap_store.finish_success(&admitted_large.continuation_id, large_value);

        // wait_initial MUST NOT bypass max_read_bytes via CompletedImmediately!
        let initial_outcome = read_cap_store
            .wait_initial(
                &CallerIdentity::Stdio,
                "browser",
                &admitted_large,
                CancellationToken::new(),
            )
            .await
            .expect("wait_initial bounded");
        let InitialWaitOutcome::Continued(initial_page) = initial_outcome else {
            panic!("wait_initial must not return oversized payload via CompletedImmediately");
        };
        assert_eq!(initial_page.status, ContinuationStatus::Completed);
        assert!(initial_page.truncated);
        assert!(!initial_page.has_more);
        let initial_result = initial_page.result.as_ref().expect("truncated summary");
        assert_eq!(initial_result["truncated"], true);
        assert_eq!(initial_result["omitted_bytes"], large_bytes);
        assert!(serde_json::to_vec(initial_result).unwrap().len() <= 256);

        // 2a. Screenshot whose stripped metadata fits max_read_bytes while base64 exceeds
        // max_read_bytes omits extracted_screenshot and marks truncated=true.
        let admitted_read_shot = read_cap_store
            .admit(&shot_req)
            .expect("admit screenshot larger than max_read_bytes");
        read_cap_store.finish_success(
            &admitted_read_shot.continuation_id,
            json!({
                "mime_type": "image/png",
                "data": "C".repeat(1_024),
                "resource_uri": "goodfetch://runs/r1/artifacts/read-cap.png"
            }),
        );
        let shot_read_page = read_cap_store
            .read(
                &CallerIdentity::Stdio,
                "browser",
                &ContinuationReadParams {
                    continuation_id: admitted_read_shot.continuation_id,
                    cursor: 0,
                    wait_ms: 0,
                    max_bytes: None,
                },
                CancellationToken::new(),
            )
            .await
            .expect("read screenshot under max_read_bytes");
        assert!(shot_read_page.truncated);
        assert!(
            shot_read_page.extracted_screenshot.is_none(),
            "screenshot exceeding max_read_bytes must be omitted on read"
        );
        assert_eq!(
            shot_read_page.result.as_ref().unwrap()["resource_uri"],
            "goodfetch://runs/r1/artifacts/read-cap.png"
        );

        // 2b. Per-call max_bytes smaller than result_bytes <= max_read_bytes bounds the
        // small read with truncated=true, while a follow-up read with larger max_bytes gets full output.
        let flex_store = ContinuationStore::new(ContinuationConfig {
            limits: ContinuationLimits {
                retention_ms: Some(60_000),
                max_concurrent_calls: Some(4),
                max_retained_bytes: Some(64 * 1024),
                max_read_bytes: Some(4_096),
                max_wait_ms: Some(5_000),
            },
            clock: clock.clone(),
        });
        let admitted_flex = flex_store
            .admit(&AdmissionRequest {
                caller: CallerIdentity::Stdio,
                profile: "browser",
                operation: "page.content",
                class: OperationClass::Read,
                policy: policy_for_operation("page.content", Some("timeout.action")),
                arguments: &content_args,
                resolved_engine_timeout_ms: None,
                request: ContinuationCallRequest {
                    wait_ms: 0,
                    max_bytes: Some(128),
                },
            })
            .expect("admit flex");
        flex_store.finish_success(
            &admitted_flex.continuation_id,
            json!({ "html": "Q".repeat(600) }),
        );
        let small_initial = flex_store
            .wait_initial(
                &CallerIdentity::Stdio,
                "browser",
                &admitted_flex,
                CancellationToken::new(),
            )
            .await
            .expect("wait_initial with small max_bytes");
        let InitialWaitOutcome::Continued(small_page) = small_initial else {
            panic!("per-call max_bytes must prevent CompletedImmediately");
        };
        assert!(small_page.truncated);
        assert_eq!(small_page.result.as_ref().unwrap()["truncated"], true);

        let full_read = flex_store
            .read(
                &CallerIdentity::Stdio,
                "browser",
                &ContinuationReadParams {
                    continuation_id: admitted_flex.continuation_id.clone(),
                    cursor: 0,
                    wait_ms: 0,
                    max_bytes: Some(4_096),
                },
                CancellationToken::new(),
            )
            .await
            .expect("follow-up read with larger max_bytes");
        assert!(!full_read.truncated);
        assert_eq!(full_read.result.as_ref().unwrap()["html"], "Q".repeat(600));

        // 2c. Progress items filling max_bytes defer terminal result to the next cursor page.
        let deferred = admit_stdio_page_goto(&flex_store);
        flex_store.record_progress(
            &deferred.continuation_id,
            ProgressUpdate {
                progress: 1.0,
                total: Some(1.0),
                message: "M".repeat(80),
            },
        );
        flex_store.finish_success(
            &deferred.continuation_id,
            json!({ "url": "https://deferred.test", "status": 200 }),
        );
        let page_items_only = flex_store
            .read(
                &CallerIdentity::Stdio,
                "browser",
                &ContinuationReadParams {
                    continuation_id: deferred.continuation_id.clone(),
                    cursor: 0,
                    wait_ms: 0,
                    max_bytes: Some(140),
                },
                CancellationToken::new(),
            )
            .await
            .expect("read deferred progress page");
        assert_eq!(page_items_only.items.len(), 1);
        assert_eq!(page_items_only.next_cursor, 1);
        assert!(page_items_only.has_more);
        assert!(page_items_only.result.is_none());

        let page_terminal = flex_store
            .read(
                &CallerIdentity::Stdio,
                "browser",
                &ContinuationReadParams {
                    continuation_id: deferred.continuation_id.clone(),
                    cursor: page_items_only.next_cursor,
                    wait_ms: 0,
                    max_bytes: Some(140),
                },
                CancellationToken::new(),
            )
            .await
            .expect("read deferred terminal page");
        assert_eq!(page_terminal.items.len(), 0);
        assert!(!page_terminal.has_more);
        assert!(!page_terminal.truncated);
        assert_eq!(
            page_terminal.result.as_ref().unwrap()["url"],
            "https://deferred.test"
        );

        // 3. Out-of-bounds cursor > next_position fails explicitly with `invalid_params`.
        let oob_err = flex_store
            .read(
                &CallerIdentity::Stdio,
                "browser",
                &ContinuationReadParams {
                    continuation_id: deferred.continuation_id.clone(),
                    cursor: u64::MAX,
                    wait_ms: 0,
                    max_bytes: None,
                },
                CancellationToken::new(),
            )
            .await
            .expect_err("cursor > next_position must fail with invalid_params");
        assert_eq!(oob_err.code, -32602);
        assert_eq!(oob_err.data.code, "invalid_params");

        // 4. cancel() observing an already-completed call reports `completed_before_cancel`.
        let late_cancel = flex_store
            .cancel(
                &CallerIdentity::Stdio,
                "browser",
                &ContinuationCancelParams {
                    continuation_id: deferred.continuation_id,
                    wait_ms: 0,
                },
                CancellationToken::new(),
            )
            .await
            .expect("cancel after completion");
        assert_eq!(late_cancel.status, ContinuationStatus::Completed);
        assert_eq!(
            late_cancel.cancellation.state,
            CancellationStateKind::CompletedBeforeCancel
        );

        // 5. Discovery omits `goodfetch/continuation` when enabled with unset limits.
        let unconfigured = ContinuationConfig {
            limits: ContinuationLimits {
                retention_ms: None,
                ..default_limits()
            },
            clock,
        };
        let profile = ResolvedProfile::for_product(Product::Collie, ProfileName::Browser);
        let (client, tasks) = start_in_memory_continuation(
            profile,
            Some(unconfigured),
            move |engine_io| async move {
                let (r, mut w) = tokio::io::split(engine_io);
                let mut lines = BufReader::new(r).lines();
                if let Some(Message::Request(hello)) = read_message(&mut lines).await {
                    write_line(&mut w, &hello_ok(&hello.id, &json!([]))).await;
                }
                while read_next_tool_request(&mut lines).await.is_some() {}
            },
        )
        .await;
        let info = client.peer_info().expect("server info");
        assert!(
            info.capabilities
                .experimental
                .as_ref()
                .is_none_or(|exp| !exp.contains_key("goodfetch/continuation")),
            "unconfigured limits must not advertise goodfetch/continuation"
        );
        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

enum ReconnectStep {
    DropOnFirstCall { drop_gate: CancellationToken },
    AnswerImmediately { tag: &'static str },
    Fail(EngineLinkError),
}

struct ReconnectContinuationConnector {
    tasks: TaskTracker,
    steps: Mutex<std::collections::VecDeque<ReconnectStep>>,
    connects: Arc<AtomicUsize>,
    calls_per_connect: Arc<Mutex<Vec<Vec<String>>>>,
}

impl EngineConnector for ReconnectContinuationConnector {
    fn connect(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<EngineLink, EngineLinkError>> + Send + '_>> {
        let tasks = self.tasks.clone();
        let step = self
            .steps
            .lock()
            .pop_front()
            .expect("scripted continuation reconnect step");
        let connects = Arc::clone(&self.connects);
        let calls_per_connect = Arc::clone(&self.calls_per_connect);
        Box::pin(async move {
            let conn_idx = connects.fetch_add(1, Ordering::SeqCst);
            if let ReconnectStep::Fail(err) = step {
                return Err(err);
            }
            let call_slot = {
                let mut calls = calls_per_connect.lock();
                let slot = calls.len();
                calls.push(Vec::new());
                slot
            };
            let _ = conn_idx;
            let (mcp_side, engine_side) = tokio::io::duplex(64 * 1024);
            tasks.spawn(async move {
                let (r, mut w) = tokio::io::split(engine_side);
                let mut lines = BufReader::new(r).lines();
                if let Some(Message::Request(hello)) = read_message(&mut lines).await {
                    write_line(&mut w, &hello_ok(&hello.id, &json!([]))).await;
                }
                match step {
                    ReconnectStep::DropOnFirstCall { drop_gate } => {
                        if let Some(req) = read_next_tool_request(&mut lines).await {
                            let url = req
                                .params
                                .as_ref()
                                .and_then(|p| p.get("url"))
                                .and_then(Value::as_str)
                                .unwrap_or(&req.method)
                                .to_owned();
                            calls_per_connect.lock()[call_slot].push(url);
                            drop_gate.cancelled().await;
                        }
                        // Drop `w` and `lines` without answering to simulate link loss.
                    }
                    ReconnectStep::AnswerImmediately { tag } => {
                        while let Some(req) = read_next_tool_request(&mut lines).await {
                            let url = req
                                .params
                                .as_ref()
                                .and_then(|p| p.get("url"))
                                .and_then(Value::as_str)
                                .unwrap_or(&req.method)
                                .to_owned();
                            calls_per_connect.lock()[call_slot].push(url.clone());
                            // Emit an untargeted warning to verify shared_across_callers persists on stateless HTTP.
                            write_line(
                                &mut w,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "$/log",
                                    "params": {
                                        "level": "warn",
                                        "message": format!("untargeted-{tag}")
                                    }
                                }),
                            )
                            .await;
                            write_line(
                                &mut w,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": req.id,
                                    "result": { "url": url, "status": 200, "tag": tag }
                                }),
                            )
                            .await;
                        }
                    }
                    ReconnectStep::Fail(_) => unreachable!(),
                }
            });
            let config = EngineLinkConfig {
                product: Product::Collie,
                product_version: ProductVersion::parse("0.1.0").unwrap(),
                token: None,
                live_view_base_url: None,
                redirect_dialer: None,
                connect_timeout: None,
            };
            let (link, _) = EngineLink::connect(mcp_side, config).await?;
            Ok(link)
        })
    }
}

async fn poll_until_continuation_lost<F, Fut>(mut read_once: F) -> Value
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Value>,
{
    for _ in 0..80 {
        let page = read_once().await;
        if page["status"] == "lost" {
            return page;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    panic!("continuation did not transition to lost after link drop");
}

#[test]
fn continuation_link_loss_marks_lost_without_replay_or_deadline_extension_across_transports() {
    let rt = test_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let profile =
            ResolvedProfile::for_product(Product::Collie, ProfileName::Browser).with_continuation();

        // --- 1. Stdio (McpServer::with_connector) ---
        let (stdio_now, stdio_clock) = step_clock(1_700_000_000_000);
        let stdio_drop = CancellationToken::new();
        let stdio_connects = Arc::new(AtomicUsize::new(0));
        let stdio_calls = Arc::new(Mutex::new(Vec::new()));
        let stdio_connector = SharedEngineConnector::new(ReconnectContinuationConnector {
            tasks: tasks.clone(),
            steps: Mutex::new(std::collections::VecDeque::from([
                ReconnectStep::DropOnFirstCall {
                    drop_gate: stdio_drop.clone(),
                },
                ReconnectStep::AnswerImmediately { tag: "stdio-gen2" },
            ])),
            connects: Arc::clone(&stdio_connects),
            calls_per_connect: Arc::clone(&stdio_calls),
        });
        let stdio_server = McpServer::with_connector(
            ServerOptions {
                product: Product::Collie,
                version: "0.1.0".to_owned(),
                profile: profile.clone(),
                resources: ResourceStore::default(),
                continuation: Some(ContinuationConfig {
                    limits: default_limits(),
                    clock: stdio_clock,
                }),
            },
            stdio_connector,
        );
        let (c_io, s_io) = tokio::io::duplex(64 * 1024);
        let (sr, sw) = tokio::io::split(s_io);
        tasks.spawn(async move {
            let _ = transports::serve_io(stdio_server, sr, sw).await;
        });
        let (cr, cw) = tokio::io::split(c_io);
        let stdio_client = ().serve((cr, cw)).await.expect("stdio client init");

        let started = stdio_client
            .call_tool(CallToolRequestParams::new("page_goto").with_arguments(obj(json!({
                "page_id": "p1",
                "url": "https://stdio-drop.test",
                "timeout": 10_000,
                "continuation": { "wait_ms": 0 }
            }))))
            .await
            .expect("stdio cont start");
        let cont_id = structured(&started)["continuation_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let initial_expires_at = structured(&started)["expires_at"]
            .as_str()
            .unwrap()
            .to_owned();
        let initial_exec_deadline = structured(&started)["execution_deadline"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(structured(&started)["status"], "running");

        stdio_drop.cancel();
        let lost_page = poll_until_continuation_lost(|| {
            let peer = stdio_client.peer().clone();
            let id = cont_id.clone();
            async move {
                let res = peer
                    .call_tool(
                        CallToolRequestParams::new(CONTINUATION_READ_TOOL_NAME).with_arguments(
                            obj(json!({ "continuation_id": id, "cursor": 0, "wait_ms": 0 })),
                        ),
                    )
                    .await
                    .expect("stdio read");
                structured(&res).clone()
            }
        })
        .await;
        assert_eq!(lost_page["error"]["code"], "continuation_owner_lost");
        assert_eq!(
            lost_page["expires_at"].as_str().unwrap(),
            initial_expires_at,
            "link loss must not extend continuation retention expiry"
        );
        assert_eq!(
            lost_page["execution_deadline"].as_str().unwrap(),
            initial_exec_deadline,
            "link loss must not extend continuation execution deadline"
        );
        assert_eq!(stdio_connects.load(Ordering::SeqCst), 1);

        // Next call reconnects to gen 2 with ZERO replay of `https://stdio-drop.test`.
        let next_stdio = stdio_client
            .call_tool(CallToolRequestParams::new("page_goto").with_arguments(obj(json!({
                "page_id": "p1",
                "url": "https://stdio-after.test",
                "timeout": 10_000,
                "continuation": { "wait_ms": 2_000 }
            }))))
            .await
            .expect("stdio reconnect call");
        assert_ne!(next_stdio.is_error, Some(true));
        assert_eq!(structured(&next_stdio)["tag"], "stdio-gen2");
        assert_eq!(stdio_connects.load(Ordering::SeqCst), 2);
        assert_eq!(
            stdio_calls.lock()[1],
            vec!["https://stdio-after.test".to_owned()]
        );

        // Advancing step clock past original 60_000 ms retention expires the lost entry (no extension).
        *stdio_now.lock() = 1_700_000_060_001;
        let expired = stdio_client
            .call_tool(
                CallToolRequestParams::new(CONTINUATION_READ_TOOL_NAME)
                    .with_arguments(obj(json!({ "continuation_id": cont_id, "cursor": 0 }))),
            )
            .await
            .expect("expired read");
        assert_eq!(expired.is_error, Some(true));
        assert_eq!(structured(&expired)["code"], "continuation_expired");
        let _ = stdio_client.cancel().await;

        // --- 2. Stateful Streamable HTTP ---
        let cancellation = CancellationToken::new();
        let (_, http_clock) = step_clock(1_700_000_000_000);
        let http_drop = CancellationToken::new();
        let http_connects = Arc::new(AtomicUsize::new(0));
        let http_calls = Arc::new(Mutex::new(Vec::new()));
        let launch_token = "stateful-cont-reconnect-token".to_owned();
        let bound_stateful = transports::BoundHttpServer::bind(
            transports::HttpServerConfig {
                bind: transports::DEFAULT_HTTP_BIND.parse().unwrap(),
                auth: transports::HttpAuth::LaunchToken(SecretString::from(launch_token.clone())),
                tls: transports::HttpTls::Plain,
                refusals: None,
                cancellation: cancellation.clone(),
            },
            ServerOptions {
                product: Product::Collie,
                version: "0.1.0".to_owned(),
                profile: profile.clone(),
                resources: ResourceStore::default(),
                continuation: Some(ContinuationConfig {
                    limits: default_limits(),
                    clock: http_clock.clone(),
                }),
            },
            SharedEngineConnector::new(ReconnectContinuationConnector {
                tasks: tasks.clone(),
                steps: Mutex::new(std::collections::VecDeque::from([
                    ReconnectStep::DropOnFirstCall {
                        drop_gate: http_drop.clone(),
                    },
                    ReconnectStep::AnswerImmediately {
                        tag: "stateful-gen2",
                    },
                ])),
                connects: Arc::clone(&http_connects),
                calls_per_connect: Arc::clone(&http_calls),
            }),
        )
        .await
        .expect("bind stateful HTTP");
        let stateful_url = bound_stateful.url().to_owned();
        tasks.spawn(async move {
            let _ = bound_stateful.serve().await;
        });

        let _ = crate::oauth::ring_provider().install_default();
        #[expect(
            clippy::disallowed_methods,
            reason = "in-process HTTP continuation reconnect test uses reqwest against loopback BoundHttpServer"
        )]
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();

        let http_client = ()
            .serve(StreamableHttpClientTransport::with_client(
                http.clone(),
                StreamableHttpClientTransportConfig::with_uri(stateful_url)
                    .auth_header(launch_token),
            ))
            .await
            .expect("stateful HTTP init");

        let s_start = http_client
            .call_tool(CallToolRequestParams::new("page_goto").with_arguments(obj(json!({
                "page_id": "p1",
                "url": "https://http-drop.test",
                "timeout": 10_000,
                "continuation": { "wait_ms": 0 }
            }))))
            .await
            .expect("stateful start");
        let stateful_cont_id = structured(&s_start)["continuation_id"]
            .as_str()
            .unwrap()
            .to_owned();
        http_drop.cancel();
        let stateful_lost = poll_until_continuation_lost(|| {
            let peer = http_client.peer().clone();
            let id = stateful_cont_id.clone();
            async move {
                let res = peer
                    .call_tool(
                        CallToolRequestParams::new(CONTINUATION_READ_TOOL_NAME).with_arguments(
                            obj(json!({ "continuation_id": id, "cursor": 0, "wait_ms": 0 })),
                        ),
                    )
                    .await
                    .expect("stateful read");
                structured(&res).clone()
            }
        })
        .await;
        assert_eq!(stateful_lost["error"]["code"], "continuation_owner_lost");

        let s_after = http_client
            .call_tool(CallToolRequestParams::new("page_goto").with_arguments(obj(json!({
                "page_id": "p1",
                "url": "https://http-after.test",
                "timeout": 10_000,
                "continuation": { "wait_ms": 2_000 }
            }))))
            .await
            .expect("stateful after reconnect");
        assert_ne!(s_after.is_error, Some(true));
        assert_eq!(structured(&s_after)["tag"], "stateful-gen2");
        assert_eq!(
            http_calls.lock()[1],
            vec!["https://http-after.test".to_owned()]
        );
        let _ = http_client.cancel().await;

        // --- 3. Stateless 2026-07-28 OAuth HTTP (preserves shared_across_callers + typed admission errors) ---
        let issuer = "https://cont-reconnect.issuer.test";
        let audience = "https://cont-reconnect.local/mcp";
        let key = SigningKey::from_bytes(&[0x44; 32]);
        let kid = "ed25519-k2";
        let oauth = Arc::new(OAuthResourceServer::new(
            OAuthConfig::new(issuer, audience).unwrap(),
            SharedOAuthMetadataFetcher::new(StaticJwksFetcher {
                issuer: issuer.to_owned(),
                jwks: json!({
                    "keys": [{
                        "kty": "OKP",
                        "crv": "Ed25519",
                        "kid": kid,
                        "x": BASE64URL_NOPAD.encode(key.verifying_key().as_bytes()),
                    }]
                }),
            }),
            EpochSecondsClock::new(|| 1_700_000_000),
        ));
        let token_alice = sign_ed25519_jwt(
            &key,
            kid,
            &json!({ "iss": issuer, "aud": audience, "exp": 1_700_000_600, "sub": "alice", "jti": "jti-a" }),
        );
        let stateless_drop = CancellationToken::new();
        let stateless_connects = Arc::new(AtomicUsize::new(0));
        let stateless_calls = Arc::new(Mutex::new(Vec::new()));
        let refused_err = ErrorObject {
            code: -32000,
            message: "stateless daemon refused hello".to_owned(),
            data: goodfetch_protocol::jsonrpc::ErrorData {
                code: "protocol_version_unsupported".to_owned(),
                retryable: false,
                details: Map::new(),
            },
        };
        let bound_stateless = transports::BoundHttpServer::bind(
            transports::HttpServerConfig {
                bind: "127.0.0.1:0".parse().unwrap(),
                auth: transports::HttpAuth::OAuth(oauth),
                tls: transports::HttpTls::Plain,
                refusals: None,
                cancellation: cancellation.clone(),
            },
            ServerOptions {
                product: Product::Collie,
                version: "0.1.0".to_owned(),
                profile,
                resources: ResourceStore::default(),
                continuation: Some(ContinuationConfig {
                    limits: default_limits(),
                    clock: http_clock,
                }),
            },
            SharedEngineConnector::new(ReconnectContinuationConnector {
                tasks: tasks.clone(),
                steps: Mutex::new(std::collections::VecDeque::from([
                    ReconnectStep::DropOnFirstCall {
                        drop_gate: stateless_drop.clone(),
                    },
                    ReconnectStep::Fail(EngineLinkError::Transport(
                        "stateless reconnect failed".to_owned(),
                    )),
                    ReconnectStep::Fail(EngineLinkError::Refused(refused_err)),
                    ReconnectStep::AnswerImmediately {
                        tag: "stateless-gen2",
                    },
                ])),
                connects: Arc::clone(&stateless_connects),
                calls_per_connect: Arc::clone(&stateless_calls),
            }),
        )
        .await
        .expect("bind stateless OAuth HTTP");
        let stateless_url = bound_stateless.url().to_owned();
        tasks.spawn(async move {
            let _ = bound_stateless.serve().await;
        });

        let (st1, body1) = post_stateless_tool_call(
            &http,
            &stateless_url,
            &token_alice,
            "page_goto",
            json!({
                "page_id": "p1",
                "url": "https://stateless-drop.test",
                "timeout": 10_000,
                "continuation": { "wait_ms": 0 }
            }),
        )
        .await;
        assert_eq!(st1, 200);
        let st_id = body1["result"]["structuredContent"]["continuation_id"]
            .as_str()
            .unwrap()
            .to_owned();

        stateless_drop.cancel();
        let stateless_lost = poll_until_continuation_lost(|| {
            let http = http.clone();
            let url = stateless_url.clone();
            let tok = token_alice.clone();
            let id = st_id.clone();
            async move {
                let (_, body) = post_stateless_tool_call(
                    &http,
                    &url,
                    &tok,
                    CONTINUATION_READ_TOOL_NAME,
                    json!({ "continuation_id": id, "cursor": 0, "wait_ms": 0 }),
                )
                .await;
                body["result"]["structuredContent"].clone()
            }
        })
        .await;
        assert_eq!(stateless_lost["error"]["code"], "continuation_owner_lost");

        // Continuation admission Transport error -> typed `connection_lost` (retryable: true).
        let (st_t, body_t) = post_stateless_tool_call(
            &http,
            &stateless_url,
            &token_alice,
            "page_goto",
            json!({
                "page_id": "p1",
                "url": "https://stateless-transport-fail.test",
                "timeout": 10_000,
                "continuation": { "wait_ms": 0 }
            }),
        )
        .await;
        assert_eq!(st_t, 200);
        assert_eq!(body_t["result"]["isError"], true);
        assert_eq!(
            body_t["result"]["structuredContent"]["code"],
            "connection_lost"
        );
        assert_eq!(body_t["result"]["structuredContent"]["retryable"], true);

        // Continuation admission Refused error -> exact engine ErrorObject projected as CallToolResult.
        let (st_r, body_r) = post_stateless_tool_call(
            &http,
            &stateless_url,
            &token_alice,
            "page_goto",
            json!({
                "page_id": "p1",
                "url": "https://stateless-refused-fail.test",
                "timeout": 10_000,
                "continuation": { "wait_ms": 0 }
            }),
        )
        .await;
        assert_eq!(st_r, 200);
        assert_eq!(body_r["result"]["isError"], true);
        assert_eq!(
            body_r["result"]["structuredContent"]["code"],
            "protocol_version_unsupported"
        );

        // Next call reconnects stateless shared link cleanly and omits untargeted shared warnings!
        let (st_ok, body_ok) = post_stateless_tool_call(
            &http,
            &stateless_url,
            &token_alice,
            "page_goto",
            json!({
                "page_id": "p1",
                "url": "https://stateless-after.test",
                "timeout": 10_000,
                "continuation": { "wait_ms": 2_000 }
            }),
        )
        .await;
        assert_eq!(st_ok, 200);
        assert_ne!(body_ok["result"]["isError"], json!(true), "{body_ok}");
        assert_eq!(
            body_ok["result"]["structuredContent"]["tag"],
            "stateless-gen2"
        );
        // Verify untargeted warning did NOT leak onto the reconnected shared stateless link.
        let body_str = serde_json::to_string(&body_ok).unwrap();
        assert!(!body_str.contains("untargeted-stateless-gen2"));
        assert_eq!(
            stateless_calls.lock().last().unwrap(),
            &vec!["https://stateless-after.test".to_owned()]
        );

        cancellation.cancel();
        tasks.close();
        tasks.wait().await;
    });
}
