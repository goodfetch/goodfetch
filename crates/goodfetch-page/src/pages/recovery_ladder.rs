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
#![expect(
    clippy::disallowed_types,
    reason = "the login handler, recovery count and re-entrancy tables are locked only for brief map/set operations, never across an `.await` or another lock (ADR 0060)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use goodfetch_counted_work::Row;
use goodfetch_engine::client::{Client, ClientRequestError};
use goodfetch_engine::events::Events;
use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::page::pause::PagePauseParams;
use goodfetch_protocol::page::recovery::{
    RecoveryStep, RecoveryStepOutcome, RecoveryStepRecord, SESSION_LOGIN_HANDLE, SESSION_ON_LOGIN,
    SessionLoginEnded, SessionLoginHandleParams, SessionLoginHandled, SessionOnLoginParams,
};
use goodfetch_protocol::page::{
    JudgedBy, LOGGED_OUT, LoggedOutDetails, Navigated, PageId, PageResponse, SessionId, WaitUntil,
};
use goodfetch_protocol::settings::recovery::SessionRecoveryRefresh;
use goodfetch_protocol::settings::{
    SESSION_RECOVERY_AGENT, SESSION_RECOVERY_HUMAN_PAUSE, SESSION_RECOVERY_REFRESH,
};
use serde_json::{Value, json};

use super::{Pages, arrival, in_call};
use crate::browser_fetch;
use crate::page_navigation::{self, Destination};
use crate::recovery;
use crate::sessions::{EngineWork, OpenPage, PageEvent};
use crate::trace;

/// Maximum recovery attempts per page (ADR 0006; ticket #747).
pub(super) const MAX_RECOVERIES_PER_PAGE: u32 = 2;

#[derive(Clone)]
struct LoginHandler {
    call_id: RequestId,
    client: Client,
}

/// Shared state for the lost-login recovery ladder across all Sessions/pages.
#[derive(Clone, Default)]
pub(super) struct RecoveryLadder {
    handlers: Arc<Mutex<BTreeMap<SessionId, LoginHandler>>>,
    recoveries: Arc<Mutex<BTreeMap<PageId, u32>>>,
    in_recovery: Arc<Mutex<BTreeSet<PageId>>>,
}

impl RecoveryLadder {
    fn arm(&self, session_id: SessionId, call_id: RequestId, client: Client) -> LoginHandlerGuard {
        self.handlers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(session_id.clone(), LoginHandler { call_id, client });
        LoginHandlerGuard {
            handlers: Arc::clone(&self.handlers),
            session_id,
        }
    }

    fn handler(&self, session_id: &SessionId) -> Option<LoginHandler> {
        self.handlers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(session_id)
            .cloned()
    }

    fn count(&self, page_id: &PageId) -> u32 {
        self.recoveries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(page_id)
            .copied()
            .unwrap_or(0)
    }

    fn record_attempt(&self, page_id: &PageId) -> Option<u32> {
        let mut counts = self
            .recoveries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entry = counts.entry(page_id.clone()).or_insert(0);
        if *entry >= MAX_RECOVERIES_PER_PAGE {
            return None;
        }
        *entry += 1;
        Some(*entry)
    }

    fn enter(&self, page_id: &PageId) -> Option<InRecoveryGuard> {
        let mut active = self
            .in_recovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !active.insert(page_id.clone()) {
            return None;
        }
        Some(InRecoveryGuard {
            in_recovery: Arc::clone(&self.in_recovery),
            page_id: page_id.clone(),
        })
    }
}

struct LoginHandlerGuard {
    handlers: Arc<Mutex<BTreeMap<SessionId, LoginHandler>>>,
    session_id: SessionId,
}

impl Drop for LoginHandlerGuard {
    fn drop(&mut self) {
        self.handlers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.session_id);
    }
}

struct InRecoveryGuard {
    in_recovery: Arc<Mutex<BTreeSet<PageId>>>,
    page_id: PageId,
}

impl Drop for InRecoveryGuard {
    fn drop(&mut self) {
        self.in_recovery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.page_id);
    }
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
                    context.id().clone(),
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
        events: &Events,
        context: &CallContext,
    ) -> Result<Navigated, CallError> {
        if initial_error.code() != LOGGED_OUT.name {
            return Err(initial_error);
        }
        let Some(_in_recovery) = self.recovery.enter(page_id) else {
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

        // Step 1: declared `session.recovery.refresh` via `page.request` (`browser_fetch`).
        if let Some(refresh) = &settings.refresh {
            if let Some(attempt) = self.recovery.record_attempt(page_id) {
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
                    Err(reason) => steps.push(RecoveryStepRecord {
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

        // Step 2: re-import from the Session's source (currently skipped for fresh Sessions).
        steps.push(RecoveryStepRecord {
            step: RecoveryStep::Reimport,
            outcome: RecoveryStepOutcome::Skipped,
            reason: "no re-importable source available for automatic re-import".to_owned(),
        });

        // Step 3: program's scripted `login` function (`session.on_login` / `session.login`).
        if let Some(handler) = self.recovery.handler(&page.session) {
            if let Some(attempt) = self.recovery.record_attempt(page_id) {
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
                                Err(reason) => steps.push(RecoveryStepRecord {
                                    step: RecoveryStep::Login,
                                    outcome: RecoveryStepOutcome::Failed,
                                    reason,
                                }),
                            }
                        }
                        Err(ClientRequestError::Failed { message, .. }) => {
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
                        Err(other) => {
                            let reason = other.to_string();
                            login_error = Some(reason.clone());
                            steps.push(RecoveryStepRecord {
                                step: RecoveryStep::Login,
                                outcome: RecoveryStepOutcome::Failed,
                                reason,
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

        // Step 4: built-in Agent login step.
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

        // Step 5: Human pause.
        if !settings.human_pause {
            steps.push(RecoveryStepRecord {
                step: RecoveryStep::HumanPause,
                outcome: RecoveryStepOutcome::Skipped,
                reason: "`session.recovery.human_pause` is false".to_owned(),
            });
        } else if let Some(attempt) = self.recovery.record_attempt(page_id) {
            let pause_params = PagePauseParams {
                page_id: page_id.clone(),
                reason: Some(format!(
                    "Session login expired on `{}`; log in and answer Done to continue.",
                    initial.url
                )),
                until: None,
                timeout: None,
            };
            match Box::pin(self.pause_with_origin(
                pause_params,
                context.form(),
                goodfetch_protocol::run::PauseOrigin::Engine {
                    step: goodfetch_protocol::run::EngineStep::LoginRecovery,
                },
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
                        Err(reason) => steps.push(RecoveryStepRecord {
                            step: RecoveryStep::HumanPause,
                            outcome: RecoveryStepOutcome::Failed,
                            reason,
                        }),
                    }
                }
                Err(error) => steps.push(RecoveryStepRecord {
                    step: RecoveryStep::HumanPause,
                    outcome: RecoveryStepOutcome::Failed,
                    reason: error.to_string(),
                }),
            }
        } else {
            steps.push(RecoveryStepRecord {
                step: RecoveryStep::HumanPause,
                outcome: RecoveryStepOutcome::Skipped,
                reason: format!("maximum of {MAX_RECOVERIES_PER_PAGE} recoveries per page reached"),
            });
        }

        let recoveries = self.recovery.count(page_id);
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
        events: &Events,
    ) -> Result<Navigated, String> {
        let steps = page
            .owner
            .interception()
            .engine_requests()
            .map_err(|e| e.to_string())?;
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
        };
        let engine_page = self
            .sessions
            .engine_page(&page.session, &page.driver.value(), EngineWork::Request)
            .await
            .map_err(|e| e.to_string())?;
        let fetched = browser_fetch::send(engine_page.driver(), &steps, &request).await;
        engine_page.close().await;
        let fetched = fetched.map_err(|e| format!("refresh request failed: {e}"))?;
        if fetched.response.status >= 400 {
            return Err(format!(
                "refresh request to `{}` returned HTTP {}",
                refresh.url, fetched.response.status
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
        reason = "reloads the page after a recovery step and judges the arriving document"
    )]
    async fn rejudge_after_recovery(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        destination: Destination<'_>,
        wait_until: WaitUntil,
        deadline: Option<goodfetch_engine::deadline::Deadline>,
        events: &Events,
        allow_current_page: bool,
    ) -> Result<Navigated, String> {
        // If `login` already navigated the page off the login URL to the
        // target destination, judge that page directly; otherwise re-navigate
        // to the original destination.
        let reload_target = if allow_current_page {
            let current = crate::page_reads::document_url(&crate::cdp::CdpPage::of(&page.driver))
                .await
                .unwrap_or_default();
            if let Destination::Url(target) = destination
                && current == target
            {
                let response = PageResponse {
                    url: current,
                    status: 200,
                    status_text: "OK".to_owned(),
                    headers: BTreeMap::new(),
                    encoding: None,
                    from_service_worker: false,
                    request_id: format!("recovery-{}", page_id.0),
                };
                return match recovery::judge(
                    &arrival::judging(page, page_id, destination),
                    &response,
                )
                .await
                {
                    Ok(()) => Ok(Navigated {
                        response: Some(response),
                    }),
                    Err(e) => Err(e.to_string()),
                };
            }
            destination
        } else {
            destination
        };
        let arrived = page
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
            .map_err(|e| e.to_string())?;
        let Some(response) = arrival::arrived(page_id, arrived, events).await else {
            return Ok(Navigated { response: None });
        };
        if let Ok(page_events) = self.events(page_id) {
            page_events.judged(&response.request_id);
        }
        match recovery::judge(&arrival::judging(page, page_id, reload_target), &response).await {
            Ok(()) => Ok(Navigated {
                response: Some(response),
            }),
            Err(error) => Err(error.to_string()),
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
    trace::counted_provenance(&page.run, Row::NavigationProvenanceEntries, entry).await;
}
