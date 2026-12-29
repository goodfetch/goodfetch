//! MCP server call-continuation dispatch, supervisor drop guard, caller
//! identity resolution, and result projection (spec #4770, issue 4834).

use std::sync::Arc;

use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::service::{RequestContext, RoleServer};
use serde_json::{Map, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{McpServer, PROGRESS_BUFFER};
use crate::continuation::{
    AdmissionRequest, CallerIdentity, ContinuationCallRequest, ContinuationCancelParams,
    ContinuationPage, ContinuationPolicy, ContinuationReadParams, ContinuationStore,
    HttpCallerAuth, InitialWaitOutcome, OAuthPrincipal, continuation_disabled_error,
    policy_for_operation,
};
use crate::engine::{
    AcquiredLink, CallMeta, EngineLink, EngineLinkHandle, ExpiryBudget, HandleCallError,
    LinkCallError, ProgressUpdate,
};
use crate::profiles::{CONTINUATION_CANCEL_OPERATION, CONTINUATION_READ_OPERATION};
use crate::projection::{ProjectedTool, error_tool_result};

impl McpServer {
    pub(super) async fn handle_continuation_read(
        &self,
        arguments: &Map<String, Value>,
        context: &RequestContext<RoleServer>,
        is_stateless: bool,
    ) -> CallToolResult {
        let Some((store, _)) = self.continuation_owner(is_stateless) else {
            return error_tool_result(
                &continuation_disabled_error(),
                Some(CONTINUATION_READ_OPERATION),
            );
        };
        let params = match ContinuationReadParams::parse(arguments) {
            Ok(parsed) => parsed,
            Err(error) => return error_tool_result(&error, Some(CONTINUATION_READ_OPERATION)),
        };
        let caller = resolve_caller_identity(context, is_stateless);
        match store
            .read(
                &caller,
                &self.options.profile.name,
                &params,
                context.ct.clone(),
            )
            .await
        {
            Ok(page) => continuation_page_tool_result(page),
            Err(error) => error_tool_result(&error, Some(CONTINUATION_READ_OPERATION)),
        }
    }

    pub(super) async fn handle_continuation_cancel(
        &self,
        arguments: &Map<String, Value>,
        context: &RequestContext<RoleServer>,
        is_stateless: bool,
    ) -> CallToolResult {
        let Some((store, _)) = self.continuation_owner(is_stateless) else {
            return error_tool_result(
                &continuation_disabled_error(),
                Some(CONTINUATION_CANCEL_OPERATION),
            );
        };
        let params = match ContinuationCancelParams::parse(arguments) {
            Ok(parsed) => parsed,
            Err(error) => return error_tool_result(&error, Some(CONTINUATION_CANCEL_OPERATION)),
        };
        let caller = resolve_caller_identity(context, is_stateless);
        match store
            .cancel(
                &caller,
                &self.options.profile.name,
                &params,
                context.ct.clone(),
            )
            .await
        {
            Ok(page) => continuation_page_tool_result(page),
            Err(error) => error_tool_result(&error, Some(CONTINUATION_CANCEL_OPERATION)),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper validates continuation admission before cancellable engine-link acquire"
    )]
    async fn precheck_and_acquire_for_continuation(
        &self,
        store: &ContinuationStore,
        projected: &ProjectedTool,
        arguments: &Map<String, Value>,
        request: ContinuationCallRequest,
        caller: &CallerIdentity,
        engine_handle: &EngineLinkHandle,
        cancel: &CancellationToken,
    ) -> Result<AcquiredLink, goodfetch_protocol::jsonrpc::ErrorObject> {
        let policy = policy_for_operation(projected.operation, projected.timeout_setting);

        // Fail closed BEFORE connecting to or sending anything to the engine
        // whenever limits, policy, or caller isolation fail.
        if !matches!(policy, ContinuationPolicy::BoundedOperation { .. })
            || !caller.is_isolated()
            || store.limits().validate().is_err()
        {
            let probe = AdmissionRequest {
                caller: caller.clone(),
                profile: &self.options.profile.name,
                operation: projected.operation,
                class: projected.class,
                policy,
                arguments,
                resolved_engine_timeout_ms: None,
                request,
            };
            let err = store
                .admit(&probe)
                .expect_err("invariant: pre-checked admission fails closed");
            return Err(err);
        }

        engine_handle
            .acquire_cancellable(cancel)
            .await
            .map_err(HandleCallError::into_error_object)
    }

    fn admit_on_acquired_link(
        &self,
        store: &ContinuationStore,
        projected: &ProjectedTool,
        arguments: &Map<String, Value>,
        request: ContinuationCallRequest,
        caller: &CallerIdentity,
        link: &EngineLink,
    ) -> Result<crate::continuation::AdmittedContinuation, goodfetch_protocol::jsonrpc::ErrorObject>
    {
        let policy = policy_for_operation(projected.operation, projected.timeout_setting);
        let need_engine_timeout = matches!(
            policy,
            ContinuationPolicy::BoundedOperation {
                timeout_setting: Some(_)
            }
        ) && !arguments.contains_key("timeout");
        let resolved_engine_timeout_ms = if need_engine_timeout {
            projected
                .timeout_setting
                .and_then(|key| link.resolved_timeout_ms(key))
        } else {
            None
        };
        let admission_req = AdmissionRequest {
            caller: caller.clone(),
            profile: &self.options.profile.name,
            operation: projected.operation,
            class: projected.class,
            policy,
            arguments,
            resolved_engine_timeout_ms,
            request,
        };
        store.admit(&admission_req)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper pairs continuation admission with at-most-once pre-send reconnect"
    )]
    async fn start_admitted_continuation(
        &self,
        store: &ContinuationStore,
        projected: &ProjectedTool,
        arguments: &Map<String, Value>,
        trace: &goodfetch_protocol::jsonrpc::TraceContext,
        request: ContinuationCallRequest,
        caller: &CallerIdentity,
        engine_handle: &EngineLinkHandle,
        mut eng_progress_tx: mpsc::Sender<ProgressUpdate>,
        cancel: &CancellationToken,
    ) -> Result<
        (
            crate::continuation::AdmittedContinuation,
            crate::engine::SupervisedEngineCall,
        ),
        goodfetch_protocol::jsonrpc::ErrorObject,
    > {
        let mut acquired = self
            .precheck_and_acquire_for_continuation(
                store,
                projected,
                arguments,
                request,
                caller,
                engine_handle,
                cancel,
            )
            .await?;
        let mut allow_presend_reconnect = engine_handle.is_reconnectable() && !acquired.reconnected;
        let meta = CallMeta {
            cancellable: projected.cancellable,
            timeout_setting: projected.timeout_setting,
        };
        loop {
            let admitted = self.admit_on_acquired_link(
                store,
                projected,
                arguments,
                request,
                caller,
                &acquired.link,
            )?;
            match acquired.link.start_supervised_call_typed(
                projected.operation,
                arguments,
                trace,
                Some(eng_progress_tx),
                meta,
            ) {
                Ok(call) => {
                    let clock = store.clock().clone();
                    let bounded = call.with_expiry(ExpiryBudget::from_clock_ms(
                        move || clock.now_ms(),
                        admitted.expires_at_ms,
                    ));
                    return Ok((admitted, bounded));
                }
                Err(LinkCallError::ClosedPreSend {
                    progress: Some(returned_tx),
                    ..
                }) if allow_presend_reconnect => {
                    store.release_undispatched(&admitted.continuation_id);
                    allow_presend_reconnect = false;
                    eng_progress_tx = returned_tx;
                    acquired = engine_handle
                        .reconnect_after_pre_send_cancellable(acquired.generation, cancel)
                        .await
                        .map_err(HandleCallError::into_error_object)?;
                }
                Err(err) => {
                    store.release_undispatched(&admitted.continuation_id);
                    return Err(err.into_error());
                }
            }
        }
    }

    pub(super) async fn call_tool_with_continuation(
        &self,
        projected: &ProjectedTool,
        arguments: Map<String, Value>,
        continuation_arg: &Value,
        trace: goodfetch_protocol::jsonrpc::TraceContext,
        context: RequestContext<RoleServer>,
        is_stateless: bool,
    ) -> Result<CallToolResult, McpError> {
        let Some((store, task_tracker)) = self.continuation_owner(is_stateless) else {
            return Ok(error_tool_result(
                &continuation_disabled_error(),
                Some(projected.operation),
            ));
        };
        let request = match ContinuationCallRequest::parse(continuation_arg) {
            Ok(parsed) => parsed,
            Err(error) => return Ok(error_tool_result(&error, Some(projected.operation))),
        };
        let caller = resolve_caller_identity(&context, is_stateless);
        let engine_handle = self.engine_handle(is_stateless);
        let (eng_progress_tx, eng_progress_rx) = mpsc::channel::<ProgressUpdate>(PROGRESS_BUFFER);
        let (admitted, supervised) = match self
            .start_admitted_continuation(
                store,
                projected,
                &arguments,
                &trace,
                request,
                &caller,
                engine_handle,
                eng_progress_tx,
                &context.ct,
            )
            .await
        {
            Ok(pair) => pair,
            Err(error) => return Ok(error_tool_result(&error, Some(projected.operation))),
        };
        store.attach_cancel_handle(&admitted.continuation_id, supervised.cancel_handle());

        let (initial_progress_tx, initial_forwarder) = self.spawn_progress_forwarder(&context);
        spawn_continuation_supervisor(
            task_tracker,
            Arc::clone(store),
            admitted.continuation_id.clone(),
            supervised,
            eng_progress_rx,
            initial_progress_tx,
        );

        let wait_outcome = store
            .wait_initial(
                &caller,
                &self.options.profile.name,
                &admitted,
                context.ct.clone(),
            )
            .await;

        if let Some(handle) = initial_forwarder {
            handle.abort();
        }

        let tool_result = match wait_outcome {
            Ok(InitialWaitOutcome::CompletedImmediately {
                result,
                extracted_screenshot,
            }) => tool_result_with_screenshot(result, extracted_screenshot),
            Ok(InitialWaitOutcome::Continued(page)) => continuation_page_tool_result(*page),
            Err(error) => error_tool_result(&error, Some(projected.operation)),
        };
        Ok(tool_result)
    }
}

fn spawn_continuation_supervisor(
    task_tracker: &tokio_util::task::TaskTracker,
    store_for_task: Arc<ContinuationStore>,
    cont_id: String,
    supervised: crate::engine::SupervisedEngineCall,
    mut eng_progress_rx: mpsc::Receiver<ProgressUpdate>,
    initial_progress_tx: Option<mpsc::Sender<ProgressUpdate>>,
) {
    task_tracker.spawn(async move {
        let mut guard = SupervisorDropGuard::new(Arc::clone(&store_for_task), cont_id.clone());
        let mut call_fut = std::pin::pin!(supervised.wait());
        let mut peer_tx = initial_progress_tx;
        let outcome = loop {
            tokio::select! {
                biased;
                maybe_update = eng_progress_rx.recv() => {
                    if let Some(update) = maybe_update {
                        store_for_task.record_progress(&cont_id, update.clone());
                        if let Some(tx) = &peer_tx
                            && tx.try_send(update).is_err()
                        {
                            peer_tx = None;
                        }
                    } else {
                        break call_fut.await;
                    }
                }
                result = &mut call_fut => {
                    // Drain any already-buffered progress before recording terminal state.
                    while let Ok(update) = eng_progress_rx.try_recv() {
                        store_for_task.record_progress(&cont_id, update.clone());
                        if let Some(tx) = &peer_tx {
                            let _ = tx.try_send(update);
                        }
                    }
                    break result;
                }
            }
        };
        drop(peer_tx);
        match outcome {
            Ok(value) => store_for_task.finish_success(&cont_id, value),
            Err(error) => store_for_task.finish_error(&cont_id, error),
        }
        guard.disarm();
    });
}

/// RAII guard ensuring a panic or unexpected abort of a continuation supervisor
/// task transitions the tracked invocation to `continuation_owner_lost` without
/// silently restarting or replaying it (ADR 0148; spec #4770, issue 4834).
struct SupervisorDropGuard {
    store: Arc<ContinuationStore>,
    continuation_id: Option<String>,
}

impl SupervisorDropGuard {
    fn new(store: Arc<ContinuationStore>, continuation_id: String) -> Self {
        Self {
            store,
            continuation_id: Some(continuation_id),
        }
    }

    fn disarm(&mut self) {
        self.continuation_id = None;
    }
}

impl Drop for SupervisorDropGuard {
    fn drop(&mut self) {
        if let Some(id) = self.continuation_id.take() {
            self.store.finish_owner_lost(
                &id,
                "The continuation supervisor ended unexpectedly before confirming the call's outcome.",
            );
        }
    }
}

/// Resolves the verified [`CallerIdentity`] from `rmcp`'s request extensions
/// (spec #4770 D2, issue 4834).
fn resolve_caller_identity(
    context: &RequestContext<RoleServer>,
    is_stateless: bool,
) -> CallerIdentity {
    let Some(parts) = context.extensions.get::<http::request::Parts>() else {
        return CallerIdentity::Stdio;
    };
    let Some(auth) = parts.extensions.get::<HttpCallerAuth>() else {
        return CallerIdentity::Unisolated;
    };
    let session_id = parts
        .headers
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());

    match auth {
        HttpCallerAuth::LaunchToken => {
            if is_stateless {
                CallerIdentity::Unisolated
            } else {
                match session_id {
                    Some(id) => CallerIdentity::HttpSession {
                        session_id: id.to_owned(),
                        principal: None,
                    },
                    None => CallerIdentity::Unisolated,
                }
            }
        }
        HttpCallerAuth::OAuth(verified) => {
            let Some(subject) = verified
                .subject
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return CallerIdentity::Unisolated;
            };
            let principal = OAuthPrincipal {
                issuer: verified.issuer.clone(),
                subject: subject.to_owned(),
            };
            if is_stateless {
                CallerIdentity::HttpOAuthStateless(principal)
            } else {
                match session_id {
                    Some(id) => CallerIdentity::HttpSession {
                        session_id: id.to_owned(),
                        principal: Some(principal),
                    },
                    None => CallerIdentity::Unisolated,
                }
            }
        }
    }
}

fn tool_result_with_screenshot(
    value: Value,
    screenshot: Option<(String, String)>,
) -> CallToolResult {
    let json_text = serde_json::to_string(&value).expect("invariant: JSON value serializes");
    let mut content = vec![ContentBlock::text(json_text)];
    if let Some((data, mime_type)) = screenshot {
        content.push(ContentBlock::image(data, mime_type));
    }
    let mut result = CallToolResult::success(content);
    result.structured_content = Some(value);
    result
}

fn continuation_page_tool_result(mut page: ContinuationPage) -> CallToolResult {
    let screenshot = page.extracted_screenshot.take();
    let structured =
        serde_json::to_value(&page).expect("invariant: ContinuationPage always serializes");
    tool_result_with_screenshot(structured, screenshot)
}
