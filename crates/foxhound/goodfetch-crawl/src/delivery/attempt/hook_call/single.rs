//! Single-attempt `crawl.run_hook` dispatch, deadline enforcement, and
//! answer/ending/rewrite/header/Record classification sharing `hooks` and
//! `hook_call` primitives (ADRs 0104 and 0105; Spec #5186, ticket #5194).

use std::collections::BTreeMap;

use goodfetch_dataset::Datasets;
use goodfetch_engine::client::ClientRequestError;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_fetch_tier::LabelSettings;
use goodfetch_protocol::foxhound::crawl::{CrawlRequest, PushedRecord};
use goodfetch_protocol::foxhound::hook::{
    CRAWL_HOOK_HANDLE, CrawlHookDeclaration, CrawlHookHandleParams, CrawlHookHandled,
    CrawlHookStage,
};
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::run_handler::AttemptEndError;
use goodfetch_protocol::foxhound::run_hook::HookEnd;
use goodfetch_protocol::hook::HOOK_FAILED;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::request::SecretHeader;
use serde_json::Map;

use super::{
    HookRpcError, StageEnding, classify_rpc_error, classify_stage_ending, count_hook_wire_message,
    deadline_exceeded_failure, parse_rewritten_url, raised, validate_before_request_headers,
};
use crate::crawl_run::CrawlRun;

/// Resolves the `timeout.hook` deadline for a single-attempt Hook call on
/// `label`, delegating to [`crate::hooks::deadline_for_label`].
pub(in super::super) fn single_hook_deadline(
    label: &str,
    label_settings: &LabelSettings,
    resolved: &Resolved,
) -> Option<Deadline> {
    crate::hooks::deadline_for_label(label, label_settings.hook_timeouts(), resolved)
}

/// Raw dispatch outcome of a single-attempt `crawl_hook.handle` call.
pub(in super::super) enum SingleHookDispatch {
    Answered(Result<CrawlHookHandled, ClientRequestError>),
    TimedOut(AttemptEndError),
    SendFailed(CallError),
}

/// Ask-draining bridge supplied by `ephemeral` so `delivery::attempt::single`
/// and `hook_call` poll handler/Hook/browser futures while servicing Run-state
/// asks without depending on `ephemeral`.
pub(crate) trait SingleAskDrain {
    fn drive<F>(&mut self, future: F) -> impl std::future::Future<Output = F::Output> + Send
    where
        F: std::future::Future + Send,
        F::Output: Send;
}

/// No-op [`SingleAskDrain`] that polls the future directly (used inside
/// callbacks where an outer `asks.drive(...)` already drains Run-state asks).
pub(in super::super) struct DirectAskDrain;

impl SingleAskDrain for DirectAskDrain {
    fn drive<F>(&mut self, future: F) -> impl std::future::Future<Output = F::Output> + Send
    where
        F: std::future::Future + Send,
        F::Output: Send,
    {
        future
    }
}

/// Dispatches one `crawl_hook.handle` RPC for `crawl.run_hook`, applying the
/// canonical `F5` wire counter and `timeout.hook` deadline with cancellation
/// while `asks` polls the answer future.
pub(in super::super) async fn dispatch_single_hook<D: SingleAskDrain>(
    run: &CrawlRun,
    context: &CallContext,
    handle_params: &CrawlHookHandleParams,
    deadline: Option<&Deadline>,
    asks: &mut D,
) -> SingleHookDispatch {
    let work = run.identity().metrics().counted_work();
    count_hook_wire_message(work, true);
    let clock = run.identity().clock();
    match context
        .client()
        .send::<CrawlHookHandled>(&CRAWL_HOOK_HANDLE, handle_params)
        .await
    {
        Ok(mut sent) => {
            let answer_fut = asks.drive(sent.answer());
            let waited = if let Some(deadline) = deadline {
                deadline
                    .within(&clock, handle_params.stage.waited_for(), answer_fut)
                    .await
            } else {
                Ok(answer_fut.await)
            };
            match waited {
                Ok(answer) => SingleHookDispatch::Answered(answer),
                Err(exceeded) => {
                    sent.cancel().await;
                    SingleHookDispatch::TimedOut(deadline_exceeded_failure(&exceeded).into())
                }
            }
        }
        Err(error) => SingleHookDispatch::SendFailed(CallError::protocol(
            ProtocolFailure::InternalError,
            format!("crawl.run_hook failed to send crawl_hook.handle: {error}"),
        )),
    }
}

/// Borrowed context shared by single-attempt Hook answer and stage-change
/// classification.
pub(in super::super) struct SingleHookClassifyCtx<'a> {
    pub(in super::super) run: &'a std::sync::Arc<CrawlRun>,
    pub(in super::super) egress: &'a std::sync::Arc<goodfetch_engine::egress::Policy>,
    pub(in super::super) invariants: &'a crate::invariants::Invariants,
    pub(in super::super) datasets: &'a Datasets,
    pub(in super::super) hook_decl: &'a CrawlHookDeclaration,
    pub(in super::super) crawl_request: &'a CrawlRequest,
    pub(in super::super) initial_secret_headers: &'a BTreeMap<String, SecretHeader>,
    pub(in super::super) pushed_record: Option<&'a PushedRecord>,
}

/// Classifies a single-attempt `crawl_hook.handle` response into [`HookEnd`]
/// using the canonical Hook error, ending, URL rewrite, header, and Record
/// validation rules (ADRs 0104 and 0105).
pub(in super::super) async fn classify_single_hook_answer(
    ctx: SingleHookClassifyCtx<'_>,
    answer: Result<CrawlHookHandled, ClientRequestError>,
) -> Result<HookEnd, CallError> {
    let label = ctx.crawl_request.label.as_str();
    let handled = match answer {
        Ok(handled) => handled,
        Err(error) => {
            let failure =
                match classify_rpc_error(&ctx.hook_decl.stage, (&ctx.hook_decl.name, label), error)
                {
                    HookRpcError::Failed(failure) => failure,
                    HookRpcError::Transport(other) => raised(
                        &ctx.hook_decl.stage,
                        (&ctx.hook_decl.name, label),
                        (HOOK_FAILED.name.to_owned(), false),
                        &other.to_string(),
                        &Map::new(),
                    ),
                };
            return Ok(HookEnd::Failed {
                error: failure.into(),
            });
        }
    };

    if let Some(ending) = handled.ending {
        return Ok(match classify_stage_ending(ctx.hook_decl, label, ending) {
            Ok(StageEnding::Skip { message }) => HookEnd::Skipped {
                reason: SkipReason::Hook,
                message: Some(message),
            },
            Ok(StageEnding::Block { cause, message }) => HookEnd::Blocked { cause, message },
            Ok(StageEnding::Retry { message }) => HookEnd::RetryRequested {
                message: Some(message),
            },
            Ok(StageEnding::Drop { reason }) => HookEnd::Dropped { reason },
            Ok(StageEnding::Reject { reason }) => HookEnd::Rejected { reason },
            Err(failure) => HookEnd::Failed {
                error: (*failure).into(),
            },
        });
    }

    classify_single_hook_change(ctx, handled).await
}

async fn classify_single_hook_change(
    ctx: SingleHookClassifyCtx<'_>,
    handled: CrawlHookHandled,
) -> Result<HookEnd, CallError> {
    let label = ctx.crawl_request.label.as_str();
    match ctx.hook_decl.stage {
        CrawlHookStage::BeforeRequest => {
            if let Some(raw_url) = handled.url.as_deref()
                && let Some(early) = check_single_rewritten_url(
                    ctx.run,
                    ctx.egress,
                    ctx.invariants,
                    ctx.hook_decl,
                    label,
                    raw_url,
                )
                .await?
            {
                return Ok(early);
            }
            let url = handled.url.clone();
            let mut plain = ctx.crawl_request.headers.clone();
            let mut secret = ctx.initial_secret_headers.clone();
            let (headers, secret_headers) = match validate_before_request_headers(
                ctx.hook_decl,
                label,
                handled,
                &mut plain,
                &mut secret,
            ) {
                Ok(deltas) => deltas,
                Err(failure) => {
                    return Ok(HookEnd::Failed {
                        error: (*failure).into(),
                    });
                }
            };
            Ok(HookEnd::Answered {
                url,
                headers,
                secret_headers,
                body: None,
                record: None,
            })
        }
        CrawlHookStage::AfterResponse => Ok(HookEnd::Answered {
            url: None,
            headers: None,
            secret_headers: None,
            body: handled.body,
            record: None,
        }),
        CrawlHookStage::BeforeRecordCommit => {
            if let Some(replacement) = handled.record
                && let Some(pushed) = ctx.pushed_record
            {
                let work = ctx.run.identity().metrics().counted_work();
                match ctx.datasets.check_hook_record(
                    &pushed.dataset,
                    replacement,
                    &ctx.hook_decl.name,
                    work,
                ) {
                    Ok(valid) => Ok(HookEnd::Answered {
                        url: None,
                        headers: None,
                        secret_headers: None,
                        body: None,
                        record: Some(valid.value()),
                    }),
                    Err(rejection) => Ok(HookEnd::Rejected {
                        reason: rejection.reason().to_owned(),
                    }),
                }
            } else {
                Ok(HookEnd::Answered {
                    url: None,
                    headers: None,
                    secret_headers: None,
                    body: None,
                    record: None,
                })
            }
        }
        _ => Ok(HookEnd::Answered {
            url: None,
            headers: None,
            secret_headers: None,
            body: None,
            record: None,
        }),
    }
}

async fn check_single_rewritten_url(
    run: &std::sync::Arc<CrawlRun>,
    egress: &std::sync::Arc<goodfetch_engine::egress::Policy>,
    invariants: &crate::invariants::Invariants,
    hook_decl: &CrawlHookDeclaration,
    label: &str,
    raw: &str,
) -> Result<Option<HookEnd>, CallError> {
    let parsed = match parse_rewritten_url(hook_decl, label, raw) {
        Ok(parsed) => parsed,
        Err(failure) => {
            return Ok(Some(HookEnd::Failed {
                error: (*failure).into(),
            }));
        }
    };
    let frontier = invariants.shared_frontier();
    let egress = std::sync::Arc::clone(egress);
    let check_url = parsed.clone();
    let refused = match run
        .state()
        .read(move |conn| frontier.admit_rewrite(conn, &egress, &check_url))
        .await
    {
        Ok(refused) => refused,
        Err(error) => {
            tracing::warn!(
                %error,
                run_id = %run.identity().id(),
                hook = hook_decl.name,
                url = %parsed,
                "crawl.run_hook before_request URL rewrite check failed"
            );
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!("crawl.run_hook URL rewrite check failed: {error}"),
            ));
        }
    };
    Ok(refused.map(|reason| HookEnd::Skipped {
        reason,
        message: None,
    }))
}
