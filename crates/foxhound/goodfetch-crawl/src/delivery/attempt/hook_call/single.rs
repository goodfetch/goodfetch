//! Single-attempt `crawl.run_hook` dispatch, deadline enforcement, and
//! answer/ending/rewrite/header/Record classification sharing `hook_call`
//! primitives (ADRs 0104 and 0105; Spec #5186, ticket #5194).

use std::collections::BTreeMap;

use goodfetch_dataset::Datasets;
use goodfetch_engine::client::ClientRequestError;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_fetch_tier::LabelSettings;
use goodfetch_protocol::foxhound::crawl::{CrawlRequest, PushedRecord};
use goodfetch_protocol::foxhound::hook::{
    CRAWL_HOOK_HANDLE, CrawlHookDeclaration, CrawlHookEnding, CrawlHookHandleParams,
    CrawlHookHandled, CrawlHookStage,
};
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::run_handler::AttemptEndError;
use goodfetch_protocol::foxhound::run_hook::HookEnd;
use goodfetch_protocol::hook::HOOK_FAILED;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::request::SecretHeader;
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_HOOK};
use serde_json::Map;

use super::{
    count_hook_wire_message, parse_rewritten_url, raised, unexpected_ending_failure,
    validate_before_request_headers,
};
use crate::crawl_run::CrawlRun;

/// Resolves the `timeout.hook` deadline for a single-attempt Hook call on
/// `label`, preferring a Label override over the Run's setting.
pub(in super::super) fn single_hook_deadline(
    label: &str,
    label_settings: &LabelSettings,
    resolved: &Resolved,
) -> Option<Deadline> {
    if let Some((_, millis)) = label_settings
        .hook_timeouts()
        .find(|(name, _)| *name == label)
    {
        return Some(Deadline::given(&TIMEOUT_HOOK, millis, SettingsLayer::Run));
    }
    Deadline::of(resolved, &TIMEOUT_HOOK)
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
                    SingleHookDispatch::TimedOut(AttemptEndError {
                        code: exceeded.code().to_owned(),
                        message: exceeded.message().to_owned(),
                        retryable: exceeded.retryable(),
                        details: exceeded.details().cloned().unwrap_or_default(),
                    })
                }
            }
        }
        Err(error) => SingleHookDispatch::SendFailed(CallError::protocol(
            ProtocolFailure::InternalError,
            format!("crawl.run_hook failed to send crawl_hook.handle: {error}"),
        )),
    }
}

/// Classifies a single-attempt `crawl_hook.handle` response into [`HookEnd`]
/// using the canonical Hook error, ending, URL rewrite, header, and Record
/// validation rules (ADRs 0104 and 0105).
#[expect(
    clippy::too_many_arguments,
    reason = "canonical single-attempt Hook answer classifier sharing hook_call rules"
)]
pub(in super::super) async fn classify_single_hook_answer(
    run: &std::sync::Arc<CrawlRun>,
    egress: &std::sync::Arc<goodfetch_engine::egress::Policy>,
    invariants: &crate::invariants::Invariants,
    datasets: &Datasets,
    hook_decl: &CrawlHookDeclaration,
    crawl_request: &CrawlRequest,
    initial_secret_headers: &BTreeMap<String, SecretHeader>,
    pushed_record: Option<&PushedRecord>,
    answer: Result<CrawlHookHandled, ClientRequestError>,
) -> Result<HookEnd, CallError> {
    let label = crawl_request.label.as_str();
    let handled = match answer {
        Ok(handled) => handled,
        Err(ClientRequestError::Failed {
            code,
            retryable,
            message,
            details,
        }) => {
            let failure = raised(
                &hook_decl.stage,
                (&hook_decl.name, label),
                (code, retryable),
                &message,
                &details,
            );
            return Ok(HookEnd::Failed {
                error: failure.into(),
            });
        }
        Err(ClientRequestError::Malformed(message)) => {
            let failure = raised(
                &hook_decl.stage,
                (&hook_decl.name, label),
                (HOOK_FAILED.name.to_owned(), true),
                &message,
                &Map::new(),
            );
            return Ok(HookEnd::Failed {
                error: failure.into(),
            });
        }
        Err(other) => {
            let failure = raised(
                &hook_decl.stage,
                (&hook_decl.name, label),
                (HOOK_FAILED.name.to_owned(), false),
                &other.to_string(),
                &Map::new(),
            );
            return Ok(HookEnd::Failed {
                error: failure.into(),
            });
        }
    };

    if let Some(ending) = handled.ending {
        return Ok(classify_single_hook_ending(hook_decl, label, ending));
    }

    classify_single_hook_change(
        run,
        egress,
        invariants,
        datasets,
        hook_decl,
        crawl_request,
        initial_secret_headers,
        pushed_record,
        handled,
    )
    .await
}

fn classify_single_hook_ending(
    hook_decl: &CrawlHookDeclaration,
    label: &str,
    ending: CrawlHookEnding,
) -> HookEnd {
    match (&hook_decl.stage, ending) {
        (CrawlHookStage::BeforeRequest, CrawlHookEnding::Skip { message }) => HookEnd::Skipped {
            reason: SkipReason::Hook,
            message: Some(message),
        },
        (CrawlHookStage::AfterResponse, CrawlHookEnding::Block { cause, message }) => {
            HookEnd::Blocked { cause, message }
        }
        (CrawlHookStage::AfterResponse, CrawlHookEnding::Retry { message }) => {
            HookEnd::RetryRequested {
                message: Some(message),
            }
        }
        (CrawlHookStage::BeforeRecordCommit, CrawlHookEnding::Drop { reason }) => {
            HookEnd::Dropped { reason }
        }
        (CrawlHookStage::BeforeRecordCommit, CrawlHookEnding::Reject { reason }) => {
            HookEnd::Rejected { reason }
        }
        (_, other) => HookEnd::Failed {
            error: unexpected_ending_failure(hook_decl, label, &other).into(),
        },
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "stage-specific validator mapping CrawlHookHandled into HookEnd"
)]
async fn classify_single_hook_change(
    run: &std::sync::Arc<CrawlRun>,
    egress: &std::sync::Arc<goodfetch_engine::egress::Policy>,
    invariants: &crate::invariants::Invariants,
    datasets: &Datasets,
    hook_decl: &CrawlHookDeclaration,
    crawl_request: &CrawlRequest,
    initial_secret_headers: &BTreeMap<String, SecretHeader>,
    pushed_record: Option<&PushedRecord>,
    handled: CrawlHookHandled,
) -> Result<HookEnd, CallError> {
    let label = crawl_request.label.as_str();
    match hook_decl.stage {
        CrawlHookStage::BeforeRequest => {
            if let Some(raw_url) = handled.url.as_deref()
                && let Some(early) =
                    check_single_rewritten_url(run, egress, invariants, hook_decl, label, raw_url)
                        .await?
            {
                return Ok(early);
            }
            let mut plain = crawl_request.headers.clone();
            let mut secret = initial_secret_headers.clone();
            if let Err(failure) = validate_before_request_headers(
                hook_decl,
                label,
                handled.clone(),
                &mut plain,
                &mut secret,
            ) {
                return Ok(HookEnd::Failed {
                    error: (*failure).into(),
                });
            }
            let headers = strip_protected_headers(handled.headers, initial_secret_headers);
            let secret_headers =
                strip_protected_headers(handled.secret_headers, initial_secret_headers);
            Ok(HookEnd::Answered {
                url: handled.url,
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
                && let Some(pushed) = pushed_record
            {
                let work = run.identity().metrics().counted_work();
                match datasets.check_hook_record(
                    &pushed.dataset,
                    replacement,
                    &hook_decl.name,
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

fn strip_protected_headers<V>(
    returned: Option<BTreeMap<String, V>>,
    protected: &BTreeMap<String, SecretHeader>,
) -> Option<BTreeMap<String, V>> {
    let mut map = returned?;
    if !protected.is_empty() {
        map.retain(|name, _| {
            !protected
                .keys()
                .any(|existing| existing.eq_ignore_ascii_case(name))
        });
    }
    (!map.is_empty()).then_some(map)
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
                error: failure.into(),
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
