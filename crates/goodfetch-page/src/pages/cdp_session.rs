//! Raw CDP sessions (`page.newCDPSession()`, ADRs 0040, 0085, 0087, 0092 and
//! 0140): relayed over the program's own connection, reaching only its page's
//! target, refusing target-attaching/closing and browser-closing commands with
//! `cdp_command_refused`, marking results unguarded, recording the attach in
//! the Audit log, stopping Secret typing while open, holding the page for
//! area 3's pool, and binding frames to the page's lease check.

use std::collections::BTreeMap;
use std::sync::Arc;
#[expect(
    clippy::disallowed_types,
    reason = "single-flag Runtime.enable tracker outside loom tests"
)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use goodfetch_engine::events::{Envelope, EventData};
use goodfetch_engine::governor::PageHold;
use goodfetch_engine::rpc::send_events;
use goodfetch_engine::runs::ExternalDriverGuard;
use goodfetch_engine::{CallContext, CallError, CallStream, Contribution, Handler};
use goodfetch_protocol::events::Position;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::cdp_session::{
    CDP_COMMAND_REFUSED, CDP_SESSION_ATTACHED, CDP_SESSION_CLOSE, CDP_SESSION_EVENT,
    CDP_SESSION_ON, CDP_SESSION_SEND, CdpCommandRefusedDetails, CdpSessionAnswer,
    CdpSessionCloseParams, CdpSessionClosed, CdpSessionEvent, CdpSessionId, CdpSessionOnEnded,
    CdpSessionOnParams, CdpSessionOpened, CdpSessionSendParams, PAGE_NEW_CDP_SESSION,
    PageNewCdpSessionParams,
};
use serde::Serialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{Pages, check_chromium_family, check_lease, in_call};
use crate::approvals::record_login_audit;
use crate::cdp::driver::OtherCodeGuard;
use crate::errors::{Call, Closed, closed};
use crate::lending::{self, CommandDecision};
use crate::pool::Hold;
use crate::sessions::OpenPage;
use crate::sync::Mutex;
use crate::trace;

/// The Provenance action recorded when a raw CDP session attaches.
const CDP_SESSION_ATTACHED_ACTION: &str = "cdp_session_attached";

/// The most raw CDP events sent in one `$/events` batch.
const BATCH_LIMIT: usize = 64;

/// Active raw CDP sessions across all open pages.
#[derive(Clone, Default)]
pub(super) struct CdpSessions {
    inner: Arc<Mutex<CdpSessionsState>>,
}

#[derive(Default)]
struct CdpSessionsState {
    next_id: u64,
    sessions: BTreeMap<CdpSessionId, Arc<OpenCdpSession>>,
}

struct OpenCdpSession {
    id: CdpSessionId,
    page: OpenPage,
    shared_host: bool,
    /// Whether this session sent `Runtime.enable` without a matching
    /// `Runtime.disable`: disabled again when this session closes (ADR 0089).
    #[expect(
        clippy::disallowed_types,
        reason = "single-flag Runtime.enable tracker outside loom tests"
    )]
    runtime_enabled: AtomicBool,
    /// Marks the page as readable by other code so Secret placeholders raise
    /// `secret_input_refused` while this CDP session is open (ADR 0092).
    _other_code: OtherCodeGuard,
    /// Holds the page's browser for area 3's pool while this CDP session is
    /// open (ADR 0040).
    _pool_hold: Hold,
    /// Keeps the Run's Effect window aware that external code may drive the
    /// page while this CDP session is open (ADRs 0085, 0106).
    _external_driver: ExternalDriverGuard,
    /// Signaled once this CDP session closes.
    closed: watch::Sender<bool>,
}

impl CdpSessions {
    fn insert(
        &self,
        page_id: &PageId,
        page: OpenPage,
        shared_host: bool,
        external_driver: ExternalDriverGuard,
    ) -> (CdpSessionId, Arc<OpenCdpSession>) {
        let other_code = page.driver.attach_other_code();
        let pool_hold = page.hold(PageHold::Held);
        let (closed, _) = watch::channel(false);
        let mut state = self.inner.lock();
        state.next_id += 1;
        let id = CdpSessionId(format!("{}.cdp-{}", page_id.0, state.next_id));
        let open = Arc::new(OpenCdpSession {
            id: id.clone(),
            page,
            shared_host,
            #[expect(
                clippy::disallowed_types,
                reason = "single-flag Runtime.enable tracker outside loom tests"
            )]
            runtime_enabled: AtomicBool::new(false),
            _other_code: other_code,
            _pool_hold: pool_hold,
            _external_driver: external_driver,
            closed,
        });
        state.sessions.insert(id.clone(), Arc::clone(&open));
        (id, open)
    }

    fn get(&self, id: &CdpSessionId) -> Option<Arc<OpenCdpSession>> {
        let state = self.inner.lock();
        state.sessions.get(id).cloned()
    }

    fn remove(&self, id: &CdpSessionId) -> Option<Arc<OpenCdpSession>> {
        let removed = {
            let mut state = self.inner.lock();
            state.sessions.remove(id)
        };
        if let Some(open) = &removed {
            open.closed.send_replace(true);
        }
        removed
    }
}

/// Adds the handlers of `page.new_cdp_session`, `cdp_session.send`,
/// `cdp_session.close` and `cdp_session.on`.
pub(super) fn with_cdp_session_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    let (opening, sending, closing, listening) =
        (pages.clone(), pages.clone(), pages.clone(), pages.clone());
    contribution
        .with_handler(Handler::new(
            &PAGE_NEW_CDP_SESSION,
            move |params: PageNewCdpSessionParams, context: CallContext| {
                let pages = opening.clone();
                in_call((PAGE_NEW_CDP_SESSION.name, context.form()), async move {
                    pages.new_cdp_session(params, &context).await
                })
            },
        ))
        .with_handler(Handler::new(
            &CDP_SESSION_SEND,
            move |params: CdpSessionSendParams, context: CallContext| {
                let pages = sending.clone();
                in_call((CDP_SESSION_SEND.name, context.form()), async move {
                    pages.cdp_session_send(params, &context).await
                })
            },
        ))
        .with_handler(Handler::new(
            &CDP_SESSION_CLOSE,
            move |params: CdpSessionCloseParams, context: CallContext| {
                let pages = closing.clone();
                in_call((CDP_SESSION_CLOSE.name, context.form()), async move {
                    Ok(pages.cdp_session_close(&params).await)
                })
            },
        ))
        .with_handler(
            Handler::new(
                &CDP_SESSION_ON,
                move |params: CdpSessionOnParams, context: CallContext| {
                    let armed = listening.arm_cdp_session_on(&params);
                    let pages = listening.clone();
                    async move {
                        let armed = armed?;
                        pages.serve_cdp_session_on(armed, context.stream()).await
                    }
                },
            )
            .streaming(),
        )
}

impl Pages {
    /// Opens a raw CDP session on `params.page_id` (ADR 0085, ticket #751).
    async fn new_cdp_session(
        &self,
        params: PageNewCdpSessionParams,
        context: &CallContext,
    ) -> Result<CdpSessionOpened, CallError> {
        let page = self.sessions.page(&params.page_id).await?;
        check_chromium_family(
            &page,
            PAGE_NEW_CDP_SESSION.name,
            "raw CDP sessions (`page.newCDPSession()`) are only available on Chromium, not Firefox or WebKit (ADR 0085)",
            "use a Chromium browser for raw CDP sessions",
        )?;
        check_lease(&page, PAGE_NEW_CDP_SESSION.name)?;

        let external_driver = page
            .run
            .send_window
            .begin_external_driver(PAGE_NEW_CDP_SESSION.name)
            .await?;

        let shared_host = !context.navigator(&page.run.identity).reads_files();

        let (cdp_session_id, open) =
            self.cdp_sessions
                .insert(&params.page_id, page.clone(), shared_host, external_driver);

        // Record the attach in the Audit log and mark results unguarded in Provenance.
        record_attach_audit(context, &page, &params.page_id, &cdp_session_id).await;
        trace::provenance(
            &page.run.trace,
            json!({
                "action": CDP_SESSION_ATTACHED_ACTION,
                "unguarded": true,
                "page_id": params.page_id,
                "session_id": page.session,
                "cdp_session_id": cdp_session_id,
            }),
        )
        .await;

        // Release the CDP session automatically if its page detaches.
        let sessions = self.cdp_sessions.clone();
        let watch_id = cdp_session_id.clone();
        let mut events = open.page.driver.events();
        let mut closed = open.closed.subscribe();
        open.page.owner.spawn_task(async move {
            loop {
                tokio::select! {
                    changed = closed.changed() => {
                        if changed.is_err() || *closed.borrow() {
                            break;
                        }
                    }
                    next = events.next() => {
                        if next.is_none() {
                            sessions.remove(&watch_id);
                            break;
                        }
                    }
                }
            }
        });

        Ok(CdpSessionOpened { cdp_session_id })
    }

    /// Sends a raw CDP command on an open CDP session without queuing behind a
    /// Collie call (ADR 0085, ticket #751).
    async fn cdp_session_send(
        &self,
        params: CdpSessionSendParams,
        context: &CallContext,
    ) -> Result<CdpSessionAnswer, CallError> {
        let open = self
            .cdp_sessions
            .get(&params.cdp_session_id)
            .ok_or_else(|| cdp_session_closed(&params.cdp_session_id))?;

        let arguments = match params.params {
            None | Some(Value::Null) => json!({}),
            Some(value) => value,
        };
        let access = open.page.driver.access_info();
        let shared_host =
            open.shared_host || !context.navigator(&open.page.run.identity).reads_files();
        let decision = classify_session_command(
            &params.method,
            &arguments,
            access.browser_context_id,
            access.borrowed,
            shared_host,
        );
        if let CommandDecision::Refuse(reason) = decision {
            return Err(cdp_command_refused(params.method, reason));
        }

        if let Err(withheld) = check_lease(&open.page, CDP_SESSION_SEND.name) {
            self.close_open_session(&open.id).await;
            return Err(withheld);
        }

        let is_runtime_enable = params.method == "Runtime.enable";
        let is_runtime_disable = params.method == "Runtime.disable";
        let call = Call::Action {
            operation: CDP_SESSION_SEND.name,
        };
        if matches!(decision, CommandDecision::CheckHistory)
            && let Err(reason) = lending::check_shared_host_history(
                &open.page.driver,
                crate::cdp::driver::RawCdpTarget::Page,
                &params.method,
                &arguments,
                &call,
            )
            .await
        {
            return Err(cdp_command_refused(params.method, reason));
        }
        let result = open
            .page
            .driver
            .send_raw_cdp(
                crate::cdp::driver::RawCdpTarget::Page,
                params.method,
                arguments,
                &call,
            )
            .await
            .map_err(|error| {
                if let Err(withheld) = check_lease(&open.page, CDP_SESSION_SEND.name) {
                    self.cdp_sessions.remove(&open.id);
                    withheld
                } else {
                    error
                }
            })?;
        if is_runtime_enable {
            open.runtime_enabled.store(true, Ordering::Release);
        } else if is_runtime_disable {
            open.runtime_enabled.store(false, Ordering::Release);
        }
        Ok(CdpSessionAnswer { result })
    }

    /// Closes an open CDP session, disabling `Runtime` if this session enabled
    /// it, releasing its external-reader mark and pool hold; closing an
    /// already-closed session succeeds.
    async fn cdp_session_close(&self, params: &CdpSessionCloseParams) -> CdpSessionClosed {
        self.close_open_session(&params.cdp_session_id).await;
        CdpSessionClosed {}
    }

    async fn close_open_session(&self, id: &CdpSessionId) {
        let Some(open) = self.cdp_sessions.remove(id) else {
            return;
        };
        if open.runtime_enabled.swap(false, Ordering::AcqRel) {
            let call = Call::Action {
                operation: CDP_SESSION_CLOSE.name,
            };
            let _ = open
                .page
                .driver
                .send_raw_cdp(
                    crate::cdp::driver::RawCdpTarget::Page,
                    "Runtime.disable".to_owned(),
                    json!({}),
                    &call,
                )
                .await;
        }
        drop(open);
    }

    /// Arms a `cdp_session.on` subscription synchronously as the JSON-RPC call
    /// arrives so an immediately following `cdp_session.send` or `page.goto`
    /// cannot race ahead of the CDP event listener (ADR 0085, ticket #1304).
    fn arm_cdp_session_on(
        &self,
        params: &CdpSessionOnParams,
    ) -> Result<ArmedCdpSessionOn, CallError> {
        let open = self
            .cdp_sessions
            .get(&params.cdp_session_id)
            .ok_or_else(|| cdp_session_closed(&params.cdp_session_id))?;
        let subscription = open.page.driver.events();
        let closed = open.closed.subscribe();
        Ok(ArmedCdpSessionOn {
            open,
            event: params.event.clone(),
            subscription,
            closed,
        })
    }

    /// Streams raw CDP events matching `armed.event` on `armed.open` until
    /// cancelled or the session, page, or lease ends.
    async fn serve_cdp_session_on(
        &self,
        armed: ArmedCdpSessionOn,
        stream: &CallStream,
    ) -> Result<CdpSessionOnEnded, CallError> {
        let ArmedCdpSessionOn {
            open,
            event: target_event,
            mut subscription,
            mut closed,
        } = armed;
        if let Err(withheld) = check_lease(&open.page, CDP_SESSION_ON.name) {
            self.close_open_session(&open.id).await;
            return Err(withheld);
        }

        let mut position = 0u64;

        loop {
            let event = tokio::select! {
                biased;
                _ = closed.wait_for(|&is_closed| is_closed) => break,
                next = subscription.next() => {
                    let Some(event) = next else {
                        break;
                    };
                    event
                }
            };
            if event.method != target_event {
                continue;
            }
            if let Err(withheld) = check_lease(&open.page, CDP_SESSION_ON.name) {
                self.close_open_session(&open.id).await;
                return Err(withheld);
            }
            let credits = tokio::select! {
                biased;
                _ = closed.wait_for(|&is_closed| is_closed) => break,
                credits = stream.spend(BATCH_LIMIT) => credits,
            };
            if credits == 0 {
                break;
            }
            position += 1;
            let data = encode_cdp_session_event(&open.id, &event, open.page.driver.work());
            stream.refund(credits - 1);
            let batch = vec![Envelope {
                position: Position(position),
                event: CDP_SESSION_EVENT.name,
                data,
                dropped: 0,
            }];
            if !send_events(stream, batch).await {
                break;
            }
        }

        Ok(CdpSessionOnEnded {})
    }
}

/// A `cdp_session.on` subscription armed synchronously when the RPC call arrived.
struct ArmedCdpSessionOn {
    open: Arc<OpenCdpSession>,
    event: String,
    subscription: crate::cdp::Subscription,
    closed: watch::Receiver<bool>,
}

/// Borrowed wire view of [`CdpSessionEvent`] so forwarded raw CDP events
/// serialize in one encode without decoding `params` into a [`Value`] tree
/// (ADR 0140's `E1.encodes` and `E1.deep_copies`).
#[derive(Serialize)]
struct BorrowedCdpSessionEvent<'a> {
    cdp_session_id: &'a CdpSessionId,
    method: &'a str,
    params: &'a RawValue,
}

fn encode_cdp_session_event(
    cdp_session_id: &CdpSessionId,
    event: &crate::cdp::RawEvent,
    work: &goodfetch_counted_work::CountedWork,
) -> EventData {
    if let Some(params) = event.raw_params_json() {
        EventData::encode(
            &BorrowedCdpSessionEvent {
                cdp_session_id,
                method: &event.method,
                params,
            },
            work,
        )
    } else {
        EventData::encode(
            &CdpSessionEvent {
                cdp_session_id: cdp_session_id.clone(),
                method: event.method.clone(),
                params: event.raw_params(),
            },
            work,
        )
    }
}

/// Classifies a raw CDP command on a page CDP session using the shared ADR 0089
/// command table (`lending/command_table.json`) plus page-only restrictions:
/// no target management (`Target.*`), no `Page.close`, no browser/download
/// mutation, and full `shared_host` restrictions including history-entry checks
/// (ADRs 0085 and 0089).
pub(crate) fn classify_session_command(
    method: &str,
    params: &Value,
    browser_context_id: &str,
    borrowed: bool,
    shared_host: bool,
) -> CommandDecision {
    if method.starts_with("Target.") {
        return CommandDecision::Refuse("a page CDP session cannot manage or attach to targets");
    }
    if method == "Page.close" {
        return CommandDecision::Refuse(
            "a page CDP session cannot close its target; use `page.close`",
        );
    }
    if matches!(
        method,
        "Browser.close" | "Browser.crash" | "Browser.crashGpuProcess"
    ) {
        return CommandDecision::Refuse(if borrowed {
            "a Borrowed browser cannot be closed or crashed from a CDP session"
        } else {
            "a page CDP session cannot close or crash the browser"
        });
    }
    match lending::classify_command(
        method,
        Some("page"),
        params,
        browser_context_id,
        shared_host,
    ) {
        CommandDecision::Pass | CommandDecision::RescopeContext => CommandDecision::Pass,
        CommandDecision::CheckHistory => CommandDecision::CheckHistory,
        CommandDecision::EndAttach => {
            CommandDecision::Refuse("a page CDP session cannot close the browser")
        }
        CommandDecision::NoOp => {
            CommandDecision::Refuse("download behaviour cannot be changed from a page CDP session")
        }
        CommandDecision::HandleTargets => {
            CommandDecision::Refuse("target or window management is refused on a page CDP session")
        }
        CommandDecision::Refuse(reason) => CommandDecision::Refuse(reason),
    }
}

fn cdp_command_refused(method: String, reason: &'static str) -> CallError {
    CallError::new(
        &CDP_COMMAND_REFUSED,
        format!("CDP command `{method}` refused: {reason}"),
        &CdpCommandRefusedDetails {
            method,
            reason: reason.to_owned(),
        },
    )
}

fn cdp_session_closed(id: &CdpSessionId) -> CallError {
    closed(
        Closed::CdpSession(id),
        format!("CDP session `{}` is closed", id.0),
    )
}

async fn record_attach_audit(
    context: &CallContext,
    page: &OpenPage,
    page_id: &PageId,
    cdp_session_id: &CdpSessionId,
) {
    let details = json!({
        "page_id": page_id,
        "session_id": page.session,
        "cdp_session_id": cdp_session_id,
    });
    record_login_audit(
        context,
        Some(page.run.identity.id().clone()),
        None,
        &CDP_SESSION_ATTACHED,
        details,
    )
    .await;
}

#[cfg(test)]
mod tests;
