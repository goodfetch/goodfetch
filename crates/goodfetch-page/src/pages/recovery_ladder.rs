//! Lost-login recovery ladder and `session.on_login` handler (ADRs 0006,
//! 0081, 0092 and 0100; ticket #747).
//!
//! When a navigation reaches a login page, the ladder runs in order up to
//! [`MAX_RECOVERIES_PER_PAGE`] (2) recoveries per page:
//! 1. Declared `session.recovery.refresh` (`{ url, method }` via `browser_fetch`).
//! 2. Re-import from the Session's source (when applicable).
//! 3. The program's scripted `login` function (`session.on_login` / `session.login`),
//!    yielding the page's turn so its Gestures run freely.
//! 4. The built-in Agent's login step (skipped when `session.recovery.agent` is
//!    `false`, no model/Plan is configured, or `plan.frozen` has no login Plan).
//! 5. A Human pause (skipped when `session.recovery.human_pause` is `false`).
//!
//! An exception from `login` that a later step recovers is recorded in the
//! Run trace and the page's Provenance with the recovering step, never raised;
//! an exhausted ladder raises one typed `logged_out` listing every step and
//! chaining `login_error`.

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_engine::client::{Client, ClientRequestError};
use goodfetch_engine::events::Events;
use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_protocol::connection::{CALL_CANCELLED, CLOSED, DEADLINE_EXCEEDED, Form};
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::page::pause::{HUMAN_PAUSE_DECLINED, PagePauseParams};
use goodfetch_protocol::page::recovery::{
    RecoveryStep, RecoveryStepOutcome, RecoveryStepRecord, SESSION_LOGIN_HANDLE, SESSION_ON_LOGIN,
    SessionLoginEnded, SessionLoginHandleParams, SessionLoginHandled, SessionOnLoginParams,
};
use goodfetch_protocol::page::{
    JudgedBy, LOGGED_OUT, LoggedOutDetails, Navigated, PAGE_CRASHED, PageId, PageResponse,
    SessionId, WaitUntil,
};
use goodfetch_protocol::settings::recovery::SessionRecoveryRefresh;
use goodfetch_protocol::settings::{
    SESSION_RECOVERY_AGENT, SESSION_RECOVERY_HUMAN_PAUSE, SESSION_RECOVERY_REFRESH,
};
use serde_json::{Value, json};

use super::{Pages, arrival, in_call};
use crate::browser_fetch;
use crate::cdp::driver::{Arrived, ArrivedDocument, PageDriver};
use crate::page_navigation::{self, Destination};
use crate::recovery;
use crate::sessions::{EngineWork, OpenPage, PageEvent};
use crate::sync::Mutex;
use crate::trace;

/// Maximum recovery attempts per page (ADR 0006; ticket #747).
pub(super) const MAX_RECOVERIES_PER_PAGE: u32 = 2;

#[derive(Clone)]
struct LoginHandler {
    call_id: RequestId,
    client: Client,
}

/// Shared registry of `session.on_login` handlers across live Sessions.
///
/// Per-page recovery attempt counts and re-entrancy guards live on each
/// page's [`crate::page_owner::PageRecovery`] so closing a page drops its
/// state automatically without retaining entries across a Daemon lifetime.
#[derive(Clone, Default)]
pub(super) struct RecoveryLadder {
    handlers: Arc<Mutex<BTreeMap<SessionId, LoginHandler>>>,
}

impl RecoveryLadder {
    fn arm(&self, session_id: SessionId, call_id: RequestId, client: Client) -> LoginHandlerGuard {
        self.handlers
            .lock()
            .insert(session_id.clone(), LoginHandler { call_id, client });
        LoginHandlerGuard {
            handlers: Arc::clone(&self.handlers),
            session_id,
        }
    }

    fn handler(&self, session_id: &SessionId) -> Option<LoginHandler> {
        self.handlers.lock().get(session_id).cloned()
    }
}

struct LoginHandlerGuard {
    handlers: Arc<Mutex<BTreeMap<SessionId, LoginHandler>>>,
    session_id: SessionId,
}

impl Drop for LoginHandlerGuard {
    fn drop(&mut self) {
        self.handlers.lock().remove(&self.session_id);
    }
}

enum RejudgeError {
    StepFailed(String),
    Fatal(CallError),
}

fn is_fatal_lifecycle_error(error: &CallError) -> bool {
    let code = error.code();
    code == CALL_CANCELLED.name || code == PAGE_CRASHED.name || code == CLOSED.name
}

/// Registers the `session.on_login` handler on `contribution`.
pub(super) fn with_recovery_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    let sessions = pages.sessions.clone();
    let ladder = pages.recovery.clone();
    contribution.with_handler(Handler::new(
        &SESSION_ON_LOGIN,
        move |params: SessionOnLoginParams, context: CallContext| {
            let sessions = sessions.clone();
            let ladder = ladder.clone();
            in_call((SESSION_ON_LOGIN.name, context.form()), async move {
                let _ = sessions
                    .source_domains_of(&params.session_id, &context)
                    .await?;
                let _guard = ladder.arm(
                    params.session_id.clone(),
                    context.id(),
                    context.client().clone(),
                );
                std::future::pending::<()>().await;
                Ok::<SessionLoginEnded, CallError>(SessionLoginEnded {})
            })
        },
    ))
}

struct ResolvedRecoverySettings {
    refresh: Option<SessionRecoveryRefresh>,
    agent: bool,
    human_pause: bool,
}

fn resolve_recovery_settings(
    page: &OpenPage,
    session_own: &goodfetch_engine::settings::Values,
) -> ResolvedRecoverySettings {
    let run_resolved = page
        .run
        .identity
        .settings()
        .map(goodfetch_engine::settings::RunSettings::resolved);

    let refresh_value = session_own
        .get(SESSION_RECOVERY_REFRESH.name)
        .cloned()
        .or_else(|| {
            run_resolved
                .and_then(|r| r.effective(&SESSION_RECOVERY_REFRESH))
                .map(|e| e.value.clone())
        })
        .unwrap_or(Value::Null);
    let refresh = serde_json::from_value::<Option<SessionRecoveryRefresh>>(refresh_value)
        .ok()
        .flatten();

    let agent = session_own
        .get(SESSION_RECOVERY_AGENT.name)
        .and_then(Value::as_bool)
        .or_else(|| {
            run_resolved
                .and_then(|r| r.effective(&SESSION_RECOVERY_AGENT))
                .and_then(|e| e.value.as_bool())
        })
        .unwrap_or(true);

    let human_pause = session_own
        .get(SESSION_RECOVERY_HUMAN_PAUSE.name)
        .and_then(Value::as_bool)
        .or_else(|| {
            run_resolved
                .and_then(|r| r.effective(&SESSION_RECOVERY_HUMAN_PAUSE))
                .and_then(|e| e.value.as_bool())
        })
        .unwrap_or(true);

    ResolvedRecoverySettings {
        refresh,
        agent,
        human_pause,
    }
}

impl Pages {
    /// Runs the lost-login recovery ladder when a navigation's Page check
    /// raises `logged_out` (ADRs 0006, 0081, 0092 and 0100; ticket #747).
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "the five-step recovery ladder coordinates refresh, reimport, scripted login, agent, and Human pause with shared Provenance and Run trace reporting"
    )]
    pub(super) async fn recover_logged_out(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        destination: Destination<'_>,
        wait_until: WaitUntil,
        deadline: Option<goodfetch_engine::deadline::Deadline>,
        initial_error: CallError,
        events: Option<&Events>,
        context: Option<&CallContext>,
    ) -> Result<Navigated, CallError> {
        if initial_error.code() != LOGGED_OUT.name {
            return Err(initial_error);
        }
        let Some(_in_recovery) = page.owner.enter_recovery() else {
            return Err(initial_error);
        };
        let initial = initial_error
            .details()
            .and_then(|map| {
                serde_json::from_value::<LoggedOutDetails>(Value::Object(map.clone())).ok()
            })
            .unwrap_or(LoggedOutDetails {
                url: String::new(),
                status: 0,
                judged_by: JudgedBy::BuiltIn,
                steps: Vec::new(),
                login_error: None,
                recoveries: 0,
            });
        let session_own = self
            .sessions
            .own_settings(&page.session)
            .map(|(_, values)| values)
            .unwrap_or_default();
        let settings = resolve_recovery_settings(page, &session_own);
        let mut steps: Vec<RecoveryStepRecord> = Vec::new();
        let mut login_error: Option<String> = None;

        // Declared `session.recovery.refresh` via `page.request` (`browser_fetch`).
        if let Some(refresh) = &settings.refresh {
            if let Some(attempt) = page.owner.record_recovery_attempt(MAX_RECOVERIES_PER_PAGE) {
                match self
                    .try_refresh_step(
                        page_id,
                        page,
                        refresh,
                        destination,
                        wait_until,
                        deadline.clone(),
                        events,
                    )
                    .await
                {
                    Ok(navigated) => {
                        record_recovery_success(
                            page,
                            page_id,
                            RecoveryStep::Refresh,
                            attempt,
                            None,
                        )
                        .await;
                        return Ok(navigated);
                    }
                    Err(RejudgeError::Fatal(error)) => return Err(error),
                    Err(RejudgeError::StepFailed(reason)) => steps.push(RecoveryStepRecord {
                        step: RecoveryStep::Refresh,
                        outcome: RecoveryStepOutcome::Failed,
                        reason,
                    }),
                }
            } else {
                steps.push(RecoveryStepRecord {
                    step: RecoveryStep::Refresh,
                    outcome: RecoveryStepOutcome::Skipped,
                    reason: format!(
                        "maximum of {MAX_RECOVERIES_PER_PAGE} recoveries per page reached"
                    ),
                });
            }
        } else {
            steps.push(RecoveryStepRecord {
                step: RecoveryStep::Refresh,
                outcome: RecoveryStepOutcome::Skipped,
                reason: "no `session.recovery.refresh` configured".to_owned(),
            });
        }

        // Re-import from the Session's source (`state_file`,
        // `cookie_header`, `saved_identity`, or `installed_browser`).
        if self.sessions.has_reimportable_source(&page.session) {
            if let Some(context) = context {
                if let Some(attempt) = page.owner.record_recovery_attempt(MAX_RECOVERIES_PER_PAGE) {
                    match self
                        .try_reimport_step(
                            page_id,
                            page,
                            destination,
                            wait_until,
                            deadline.clone(),
                            events,
                            context,
                        )
                        .await
                    {
                        Ok(navigated) => {
                            record_recovery_success(
                                page,
                                page_id,
                                RecoveryStep::Reimport,
                                attempt,
                                None,
                            )
                            .await;
                            return Ok(navigated);
                        }
                        Err(RejudgeError::Fatal(error)) => return Err(error),
                        Err(RejudgeError::StepFailed(reason)) => steps.push(RecoveryStepRecord {
                            step: RecoveryStep::Reimport,
                            outcome: RecoveryStepOutcome::Failed,
                            reason,
                        }),
                    }
                } else {
                    steps.push(RecoveryStepRecord {
                        step: RecoveryStep::Reimport,
                        outcome: RecoveryStepOutcome::Skipped,
                        reason: format!(
                            "maximum of {MAX_RECOVERIES_PER_PAGE} recoveries per page reached"
                        ),
                    });
                }
            } else {
                steps.push(RecoveryStepRecord {
                    step: RecoveryStep::Reimport,
                    outcome: RecoveryStepOutcome::Skipped,
                    reason: "re-import requires a Client call context".to_owned(),
                });
            }
        } else {
            steps.push(RecoveryStepRecord {
                step: RecoveryStep::Reimport,
                outcome: RecoveryStepOutcome::Skipped,
                reason: "no re-importable source available for automatic re-import".to_owned(),
            });
        }

        // Program's scripted `login` function (`session.on_login` / `session.login`).
        if let Some(handler) = self.recovery.handler(&page.session) {
            if let Some(attempt) = page.owner.record_recovery_attempt(MAX_RECOVERIES_PER_PAGE) {
                let params = SessionLoginHandleParams {
                    id: handler.call_id.clone(),
                    session_id: page.session.clone(),
                    page_id: page_id.clone(),
                    url: initial.url.clone(),
                    status: initial.status,
                };
                if let Ok(mut sent) = handler
                    .client
                    .send::<SessionLoginHandled>(&SESSION_LOGIN_HANDLE, &params)
                    .await
                {
                    match sent.answer().await {
                        Ok(_) => {
                            match self
                                .rejudge_after_recovery(
                                    page_id,
                                    page,
                                    destination,
                                    wait_until,
                                    deadline.clone(),
                                    events,
                                    true,
                                )
                                .await
                            {
                                Ok(navigated) => {
                                    record_recovery_success(
                                        page,
                                        page_id,
                                        RecoveryStep::Login,
                                        attempt,
                                        None,
                                    )
                                    .await;
                                    return Ok(navigated);
                                }
                                Err(RejudgeError::Fatal(error)) => return Err(error),
                                Err(RejudgeError::StepFailed(reason)) => {
                                    steps.push(RecoveryStepRecord {
                                        step: RecoveryStep::Login,
                                        outcome: RecoveryStepOutcome::Failed,
                                        reason,
                                    });
                                }
                            }
                        }
                        Err(ClientRequestError::Failed {
                            code,
                            message,
                            details,
                            ..
                        }) => {
                            record_login_handler_failure(
                                &page.run.trace,
                                page_id,
                                &initial.url,
                                &code,
                                &message,
                                Some(&details),
                            )
                            .await;
                            login_error = Some(message.clone());
                            steps.push(RecoveryStepRecord {
                                step: RecoveryStep::Login,
                                outcome: RecoveryStepOutcome::Failed,
                                reason: message,
                            });
                        }
                        Err(ClientRequestError::Gone) => {
                            let reason = "Client disconnected during `login` handler".to_owned();
                            login_error = Some(reason.clone());
                            steps.push(RecoveryStepRecord {
                                step: RecoveryStep::Login,
                                outcome: RecoveryStepOutcome::Failed,
                                reason,
                            });
                        }
                        Err(ClientRequestError::Malformed(message)) => {
                            record_login_handler_failure(
                                &page.run.trace,
                                page_id,
                                &initial.url,
                                goodfetch_protocol::page::route::PAGE_HANDLER_FAILED.name,
                                &message,
                                None,
                            )
                            .await;
                            login_error = Some(message.clone());
                            steps.push(RecoveryStepRecord {
                                step: RecoveryStep::Login,
                                outcome: RecoveryStepOutcome::Failed,
                                reason: message,
                            });
                        }
                    }
                } else {
                    let reason = "Client disconnected before `login` handler could run".to_owned();
                    login_error = Some(reason.clone());
                    steps.push(RecoveryStepRecord {
                        step: RecoveryStep::Login,
                        outcome: RecoveryStepOutcome::Failed,
                        reason,
                    });
                }
            } else {
                steps.push(RecoveryStepRecord {
                    step: RecoveryStep::Login,
                    outcome: RecoveryStepOutcome::Skipped,
                    reason: format!(
                        "maximum of {MAX_RECOVERIES_PER_PAGE} recoveries per page reached"
                    ),
                });
            }
        } else {
            steps.push(RecoveryStepRecord {
                step: RecoveryStep::Login,
                outcome: RecoveryStepOutcome::Skipped,
                reason: "no `login` function registered on Session".to_owned(),
            });
        }

        if settings.agent {
            steps.push(RecoveryStepRecord {
                step: RecoveryStep::Agent,
                outcome: RecoveryStepOutcome::Skipped,
                reason: "no model configured and no login Plan to replay".to_owned(),
            });
        } else {
            steps.push(RecoveryStepRecord {
                step: RecoveryStep::Agent,
                outcome: RecoveryStepOutcome::Skipped,
                reason: "`session.recovery.agent` is false".to_owned(),
            });
        }

        if !settings.human_pause {
            steps.push(RecoveryStepRecord {
                step: RecoveryStep::HumanPause,
                outcome: RecoveryStepOutcome::Skipped,
                reason: "`session.recovery.human_pause` is false".to_owned(),
            });
        } else if let Some(attempt) = page.owner.record_recovery_attempt(MAX_RECOVERIES_PER_PAGE) {
            let pause_params = PagePauseParams {
                page_id: page_id.clone(),
                reason: Some(format!(
                    "Session login expired on `{}`; log in and answer Done to continue.",
                    initial.url
                )),
                until: None,
                timeout: None,
            };
            let form = context.map_or(Form::Catalog, CallContext::form);
            let closing = context.map(CallContext::connection_closing);
            match Box::pin(self.pause_with_origin_closing(
                pause_params,
                form,
                goodfetch_protocol::run::PauseOrigin::Engine {
                    step: goodfetch_protocol::run::EngineStep::LoginRecovery,
                },
                closing,
            ))
            .await
            {
                Ok(_) => {
                    match self
                        .rejudge_after_recovery(
                            page_id,
                            page,
                            destination,
                            wait_until,
                            deadline.clone(),
                            events,
                            false,
                        )
                        .await
                    {
                        Ok(navigated) => {
                            record_recovery_success(
                                page,
                                page_id,
                                RecoveryStep::HumanPause,
                                attempt,
                                login_error.as_deref(),
                            )
                            .await;
                            return Ok(navigated);
                        }
                        Err(RejudgeError::Fatal(error)) => return Err(error),
                        Err(RejudgeError::StepFailed(reason)) => steps.push(RecoveryStepRecord {
                            step: RecoveryStep::HumanPause,
                            outcome: RecoveryStepOutcome::Failed,
                            reason,
                        }),
                    }
                }
                Err(error)
                    if error.code() == DEADLINE_EXCEEDED.name
                        || error.code() == HUMAN_PAUSE_DECLINED.name =>
                {
                    steps.push(RecoveryStepRecord {
                        step: RecoveryStep::HumanPause,
                        outcome: RecoveryStepOutcome::Failed,
                        reason: error.to_string(),
                    });
                }
                Err(error) => return Err(error),
            }
        } else {
            steps.push(RecoveryStepRecord {
                step: RecoveryStep::HumanPause,
                outcome: RecoveryStepOutcome::Skipped,
                reason: format!("maximum of {MAX_RECOVERIES_PER_PAGE} recoveries per page reached"),
            });
        }

        let recoveries = page.owner.recovery_attempts();
        Err(recovery::logged_out_with_ladder(
            &initial.url,
            initial.status,
            initial.judged_by,
            steps,
            login_error,
            recoveries,
        ))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "re-imports fresh Session source state and re-judges the navigation target"
    )]
    async fn try_reimport_step(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        destination: Destination<'_>,
        wait_until: WaitUntil,
        deadline: Option<goodfetch_engine::deadline::Deadline>,
        events: Option<&Events>,
        context: &CallContext,
    ) -> Result<Navigated, RejudgeError> {
        let reimported = self
            .sessions
            .reimport_source(&page.session, Some(page_id), context)
            .await
            .map_err(|error| {
                if is_fatal_lifecycle_error(&error) || error.code() == HUMAN_PAUSE_DECLINED.name {
                    RejudgeError::Fatal(error)
                } else {
                    RejudgeError::StepFailed(format!("re-import failed: {error}"))
                }
            })?;
        if !reimported {
            return Err(RejudgeError::StepFailed(
                "Session source yielded no re-importable state".to_owned(),
            ));
        }
        self.rejudge_after_recovery(
            page_id,
            page,
            destination,
            wait_until,
            deadline,
            events,
            false,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "forwards navigation destination and timeout parameters into browser_fetch and reload"
    )]
    async fn try_refresh_step(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        refresh: &SessionRecoveryRefresh,
        destination: Destination<'_>,
        wait_until: WaitUntil,
        deadline: Option<goodfetch_engine::deadline::Deadline>,
        events: Option<&Events>,
    ) -> Result<Navigated, RejudgeError> {
        let steps = page
            .owner
            .engine_requests()
            .map_err(|e| RejudgeError::StepFailed(e.to_string()))?;
        let limits = Limits::of_run(page.run.identity.settings());
        let request = browser_fetch::Request {
            url: &refresh.url,
            method: Some(refresh.method.as_str()),
            headers: None,
            post_data: None,
            max_redirects: goodfetch_protocol::page::request::MAX_REDIRECTS,
            option: "session.recovery.refresh",
            limits,
            read: browser_fetch::BodyRead::Whole,
            placeholders: None,
            observer: None,
        };
        let mut engine_page = self
            .sessions
            .engine_page(&page.session, &page.driver.value(), EngineWork::Request)
            .await
            .map_err(|e| {
                if is_fatal_lifecycle_error(&e) {
                    RejudgeError::Fatal(e)
                } else {
                    RejudgeError::StepFailed(e.to_string())
                }
            })?;
        let (driver, document_continued) = engine_page.fetch_parts();
        let fetched = browser_fetch::send(driver, document_continued, &steps, &request).await;
        engine_page.close().await;
        let fetched = fetched
            .map_err(|e| RejudgeError::StepFailed(format!("refresh request failed: {e}")))?;
        if fetched.response.status >= 400 {
            return Err(RejudgeError::StepFailed(format!(
                "refresh request to `{}` returned HTTP {}",
                refresh.url, fetched.response.status
            )));
        }
        self.rejudge_after_recovery(
            page_id,
            page,
            destination,
            wait_until,
            deadline,
            events,
            false,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "reloads the page after a recovery step and judges the arriving document"
    )]
    async fn rejudge_after_recovery(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        destination: Destination<'_>,
        wait_until: WaitUntil,
        deadline: Option<goodfetch_engine::deadline::Deadline>,
        events: Option<&Events>,
        allow_current_page: bool,
    ) -> Result<Navigated, RejudgeError> {
        // If `login` already navigated the page off the login URL to the
        // target destination, judge that page directly; otherwise re-navigate
        // to the original destination.
        if allow_current_page
            && let Some((response, loader)) =
                current_page_for_rejudge(&page.driver, page_id, destination).await
        {
            return self
                .detect_and_judge_recovered(page, page_id, destination, response, loader, false)
                .await;
        }
        let reload_target = destination;
        let page_navigation::NavigationArrived {
            arrived,
            read_encoding,
        } = page
            .life
            .call(
                PageEvent::Goto,
                page_navigation::navigate(
                    &page.owner,
                    page.driver.clone(),
                    reload_target,
                    wait_until,
                    deadline,
                ),
            )
            .await
            .map_err(|error| {
                if is_fatal_lifecycle_error(&error) {
                    RejudgeError::Fatal(error)
                } else {
                    RejudgeError::StepFailed(error.to_string())
                }
            })?;
        let arrived = match events {
            Some(events) => arrival::arrived(page_id, arrived, events).await,
            None => match arrived {
                Arrived::Document(doc) => doc.map(|doc| *doc),
                Arrived::Download { .. } => None,
            },
        };
        let Some(ArrivedDocument { response, loader }) = arrived else {
            return Ok(Navigated { response: None });
        };
        page.owner.mark_document_judged(&response.request_id);
        self.detect_and_judge_recovered(
            page,
            page_id,
            reload_target,
            response,
            loader,
            read_encoding,
        )
        .await
    }

    async fn detect_and_judge_recovered(
        &self,
        page: &OpenPage,
        page_id: &PageId,
        destination: Destination<'_>,
        mut response: PageResponse,
        loader: Option<String>,
        read_encoding: bool,
    ) -> Result<Navigated, RejudgeError> {
        super::record_navigation_observation(
            page,
            loader.as_deref().or_else(|| {
                Some(crate::page_events::PageEvents::loader_of(
                    &response.request_id,
                ))
            }),
        );
        let judging = arrival::judging(page, page_id, destination, self.blocks.as_ref());
        let super::DetectedNavigation {
            block,
            consent_observed,
            read,
        } = Box::pin(self.detect_navigation(
            page,
            &judging,
            &mut response,
            loader.as_deref(),
            read_encoding,
        ))
        .await
        .map_err(|error| RejudgeError::StepFailed(error.to_string()))?;
        if let Some(block) = block {
            page.owner.discard_cached_navigation();
            return Err(RejudgeError::Fatal(Self::blocked_error(
                page, block, &response,
            )));
        }
        if let super::ConsentObserved::Detected { loader } = consent_observed {
            page.owner.note_consent_detected(loader.as_deref());
        }
        match Box::pin(recovery::judge_with_read(&judging, &response, read)).await {
            Ok(()) => Ok(Navigated {
                response: Some(response),
            }),
            Err(error) => Err(RejudgeError::StepFailed(error.to_string())),
        }
    }
}

async fn record_recovery_success(
    page: &OpenPage,
    page_id: &PageId,
    step: RecoveryStep,
    recoveries: u32,
    recovered_login_error: Option<&str>,
) {
    trace::provenance_with(&page.run.trace, || {
        let mut entry = json!({
            "action": "login_recovered",
            "page_id": page_id,
            "session_id": page.session,
            "step": step.as_str(),
            "recoveries": recoveries,
        });
        if let Some(error) = recovered_login_error {
            entry["login_error"] = json!(error);
        }
        entry
    })
    .await;
}

/// Reads the live main-frame URL (including any `#fragment`) and `loaderId`
/// directly from Chromium in one `Page.getFrameTree` round trip so the
/// `allow_current_page` recovery branch never trusts a stale `PageEvents`
/// document loader after a same-URL reload or misses a `#fragment` match.
async fn current_page_for_rejudge(
    driver: &PageDriver,
    page_id: &PageId,
    destination: Destination<'_>,
) -> Option<(PageResponse, Option<String>)> {
    let Destination::Url(target) = destination else {
        return None;
    };
    let Ok(current) = crate::page_reads::current_document(&crate::cdp::CdpPage::of(driver)).await
    else {
        return None;
    };
    if current.url != target {
        return None;
    }
    let response = PageResponse {
        url: current.url,
        status: 200,
        status_text: "OK".to_owned(),
        headers: BTreeMap::new(),
        encoding: None,
        from_service_worker: false,
        request_id: format!("recovery-{}", page_id.0),
        redirect_chain: Vec::new(),
    };
    Some((response, current.loader))
}

async fn record_login_handler_failure(
    trace: &goodfetch_engine::run_trace::RunTrace,
    page_id: &PageId,
    url: &str,
    code: &str,
    message: &str,
    details: Option<&serde_json::Map<String, Value>>,
) {
    if !trace.is_timeline_active() {
        return;
    }
    let exception = goodfetch_engine::run_trace::handler_exception(
        details,
        code,
        message,
        &[goodfetch_protocol::page::route::PAGE_HANDLER_FAILED.name],
    );
    let _ = trace
        .record_handler_failure(goodfetch_engine::run_trace::HandlerFailureEntry {
            name: Some("session.on_login".to_owned()),
            operation: Some(SESSION_LOGIN_HANDLE.name.to_owned()),
            page_id: Some(page_id.0.clone()),
            url: Some(url.to_owned()),
            outcome: code.to_owned(),
            exception,
            message: None,
        })
        .await;
}

#[cfg(test)]
mod tests;
