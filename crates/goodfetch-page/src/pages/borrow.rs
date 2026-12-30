//! Borrowing the program's own Playwright or Puppeteer browser over the SDK's
//! JSON-RPC connection (`run.borrow()`, ADRs 0056, 0078, 0089 and 0140;
//! ticket #744).
//!
//! Each `run.borrow` call is a bidirectional credit-controlled relay:
//! - Engine -> client commands flow as `$/borrow_command` notifications gated
//!   by the client's `$/credit` grants (`CallStream::spend`).
//! - Client -> engine CDP responses and events flow as `$/borrow_frame` input
//!   notifications gated by the engine's `$/credit` grants (`CallInput`).
//! - Frames cross as raw UTF-8 JSON text and are fed directly into
//!   `goodfetch-cdp::Connection::new` over a duplex pipe without parsing into
//!   a `Value` twice.
//! - Each borrowed browser context maps to one Session of the Run; closing
//!   the Run or cancelling the borrow never closes the borrowed browser.

use std::sync::Arc;

use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_protocol::events::{CREDIT, CreditParams};
use goodfetch_protocol::page::borrow::{
    BORROW_COMMAND, BORROW_FRAME, BORROW_READY, BORROW_REQUIRES_CDP, BorrowCommandToClient,
    BorrowEnded, BorrowFrameFromClient, BorrowReady, BorrowRequiresCdpDetails, RUN_BORROW,
    RunBorrowParams,
};
use goodfetch_protocol::page::session::LOGIN_BORROWED;
use goodfetch_protocol::response_cache::{REPLAY_NOT_ALLOWED, ReplayNotAllowedDetails};
use serde_json::json;

use super::Pages;
use crate::approvals::{ApprovalAction, ApprovalWait, caller_actor_label, record_login_audit};
use crate::cdp::borrowed::connect_relayed;
use crate::cdp::driver::BorrowedBrowser;
use crate::trace;

/// How many unread `$/borrow_frame` notifications the client may have in
/// flight to the engine under the engine's `$/credit` grants.
const BORROW_INPUT_ROOM: usize = 64;

/// RAII claim on a relayed browser's default context ID in `Sessions`'s
/// engine-wide borrowed-browser table. Carries a unique [`BorrowedClaimToken`]
/// so a delayed `Drop` can never decrement a freshly claimed borrow after the
/// same `RunId` resumes, and uses `lock_on_drop` per ADR 0148.
struct RelayedBrowserClaim {
    sessions: crate::sessions::Sessions,
    run_id: goodfetch_protocol::run::RunId,
    key: String,
    token: crate::sessions::BorrowedClaimToken,
    released: bool,
}

impl RelayedBrowserClaim {
    /// Releases the claim eagerly on normal shutdown so any interrupted lock
    /// surfaces normally instead of only on `Drop`.
    fn release(mut self) {
        self.released = true;
        self.sessions
            .release_relayed_browser_claim(&self.run_id, &self.key, self.token);
    }
}

impl Drop for RelayedBrowserClaim {
    fn drop(&mut self) {
        if !self.released {
            self.sessions.release_relayed_browser_claim_on_drop(
                &self.run_id,
                &self.key,
                self.token,
            );
        }
    }
}

/// RAII guard unregistering a relayed `BorrowedBrowser` from its Session's
/// `Seat::relayed_browsers` if `setup_borrow` fails or is cancelled after
/// `open_relayed_session` registered it.
struct RelayedBrowserRegistration {
    sessions: crate::sessions::Sessions,
    session_id: goodfetch_protocol::page::SessionId,
    browser: Arc<BorrowedBrowser>,
    released: bool,
}

impl RelayedBrowserRegistration {
    fn release(mut self) {
        self.released = true;
        self.sessions
            .release_relayed_browser(&self.session_id, &self.browser);
    }

    /// Disarms the drop guard immediately before an atomic release+seal call
    /// (`close_if_borrowed_stopped_bounded` or `quit_if_borrowed_stopped`) so
    /// there is zero gap between releasing the browser and sealing the Seat
    /// (#1329).
    fn disarm(mut self) {
        self.released = true;
    }
}

impl Drop for RelayedBrowserRegistration {
    fn drop(&mut self) {
        if !self.released {
            self.sessions
                .release_relayed_browser_on_drop(&self.session_id, &self.browser);
        }
    }
}

/// Owned post-session-open state for a `run.borrow` call, kept strictly
/// outside cancellable `tokio::select!` blocks so RAII claims, seat
/// registrations, and adopted borrowed pages always run cooperative teardown
/// (#1329).
struct SetupBorrow {
    session_id: goodfetch_protocol::page::SessionId,
    page_id: Option<goodfetch_protocol::page::PageId>,
    browser_context_id: String,
    browser_claim: RelayedBrowserClaim,
    browser_registration: RelayedBrowserRegistration,
}

/// Live Run, external-driver guard, and wired CDP relay ready for
/// `Pages::setup_borrow`, or an early `BorrowEnded` if `$/cancel` or Run end
/// arrived before setup began.
enum PreparedBorrow {
    Ready(Box<BorrowRelay>),
    Ended(BorrowEnded),
}

struct BorrowRelay {
    run: Arc<crate::browser_run::BrowserRun>,
    run_ended: tokio_util::sync::CancellationToken,
    relay_ended: tokio_util::sync::CancellationToken,
    borrowed_browser: Arc<BorrowedBrowser>,
    call_id: goodfetch_protocol::jsonrpc::RequestId,
    _external_driver: goodfetch_engine::runs::ExternalDriverGuard,
}

/// Registers the `run.borrow` handler.
pub(super) fn with_borrow_handlers(contribution: Contribution, pages: &Pages) -> Contribution {
    let borrowing = pages.clone();
    contribution.with_handler(
        Handler::new(
            &RUN_BORROW,
            move |params: RunBorrowParams, context: CallContext| {
                let pages = borrowing.clone();
                async move { pages.borrow(params, context).await }
            },
        )
        .streaming()
        .taking_input(BORROW_FRAME, BORROW_INPUT_ROOM)
        .settling_cancellation(),
    )
}

impl Pages {
    /// Validates `params`, checks approval, activates the external-driver
    /// send window, and wires the credit-controlled CDP relay while observing
    /// `context.cancelled()` and Run end at every pre-setup `.await`.
    async fn prepare_borrow_relay(
        &self,
        params: &RunBorrowParams,
        context: &CallContext,
    ) -> Result<PreparedBorrow, CallError> {
        check_borrow_browser(params.browser.as_deref())?;
        if context.is_cancelled() {
            return Ok(PreparedBorrow::Ended(BorrowEnded {
                reason: "cancelled".to_owned(),
            }));
        }

        let run = tokio::select! {
            biased;
            () = context.cancelled() => {
                return Ok(PreparedBorrow::Ended(BorrowEnded {
                    reason: "cancelled".to_owned(),
                }));
            }
            res = self.sessions.live_run(&params.run_id, context) => res?,
        };
        validate_borrow_run(&run)?;
        let run_ended = run.identity.owner().child_token();

        tokio::select! {
            biased;
            () = context.cancelled() => {
                return Ok(PreparedBorrow::Ended(BorrowEnded {
                    reason: end_reason(&run_ended, true).to_owned(),
                }));
            }
            () = run_ended.cancelled() => {
                return Ok(PreparedBorrow::Ended(BorrowEnded {
                    reason: "run_ended".to_owned(),
                }));
            }
            res = self.approve_borrow(&run, context) => res?,
        }
        // Effect window counts bodies as sent from the start of run.borrow and
        // for any Effect opened while borrowed (ADR 0106, D35).
        let external_driver = tokio::select! {
            biased;
            () = context.cancelled() => {
                return Ok(PreparedBorrow::Ended(BorrowEnded {
                    reason: end_reason(&run_ended, true).to_owned(),
                }));
            }
            () = run_ended.cancelled() => {
                return Ok(PreparedBorrow::Ended(BorrowEnded {
                    reason: "run_ended".to_owned(),
                }));
            }
            res = run.send_window.begin_external_driver(RUN_BORROW.name) => res?,
        };
        let browser_owner = run.identity.owner().child();
        let on = run.identity.starting_on(&browser_owner);
        let (connection, outgoing, incoming) = tokio::select! {
            biased;
            () = context.cancelled() => {
                return Ok(PreparedBorrow::Ended(BorrowEnded {
                    reason: end_reason(&run_ended, true).to_owned(),
                }));
            }
            () = run_ended.cancelled() => {
                return Ok(PreparedBorrow::Ended(BorrowEnded {
                    reason: "run_ended".to_owned(),
                }));
            }
            res = connect_relayed((&run, &on), "client_browser") => res?,
        };

        let call_id = context.id();
        // Child of `browser_owner` so Run end immediately cancels both relay
        // pumps and closes the duplex pipe without waiting on `borrow()`.
        let relay_ended = browser_owner.child_token();
        spawn_relay_pumps(&on, context, &call_id, &relay_ended, outgoing, incoming);

        let borrowed_browser = Arc::new(BorrowedBrowser::new(
            Arc::clone(&run),
            crate::cdp::driver::BorrowedSource::Relayed {
                owner: browser_owner,
                connection,
                label: "client_browser".to_owned(),
            },
        ));
        Ok(PreparedBorrow::Ready(Box::new(BorrowRelay {
            run,
            run_ended,
            relay_ended,
            borrowed_browser,
            call_id,
            _external_driver: external_driver,
        })))
    }

    /// Relays a Chromium-family browser over the SDK's JSON-RPC connection for
    /// `params.run_id` under credits until `$/cancel`, browser retirement, or
    /// Run end (ADRs 0056, 0078, 0089).
    async fn borrow(
        &self,
        params: RunBorrowParams,
        context: CallContext,
    ) -> Result<BorrowEnded, CallError> {
        let relay = match self.prepare_borrow_relay(&params, &context).await? {
            PreparedBorrow::Ready(relay) => *relay,
            PreparedBorrow::Ended(ended) => return Ok(ended),
        };

        // Step (1): resolve browser context pre-claim inside `select!`.
        let resolved = tokio::select! {
            biased;
            () = relay.run_ended.cancelled() => None,
            () = context.cancelled() => None,
            () = relay.relay_ended.cancelled() => None,
            res = resolve_borrow_context(&params, &relay.borrowed_browser) => Some(res),
        };
        let Some(resolved) = resolved else {
            let reason = end_reason(&relay.run_ended, context.is_cancelled());
            relay.borrowed_browser.stop().await;
            return Ok(BorrowEnded {
                reason: reason.to_owned(),
            });
        };
        let (browser_context_id, default_browser_context_id, is_default_context) = match resolved {
            Ok(resolved) => resolved,
            Err(error) => {
                relay.borrowed_browser.stop().await;
                return Err(error);
            }
        };

        // Step (2): claim browser OUTSIDE `select!`, open/join Session inside
        // `select!`, then own `SetupBorrow` OUTSIDE `select!`.
        let (key, token) = match self
            .sessions
            .claim_relayed_browser(&params.run_id, &default_browser_context_id)
        {
            Ok(claimed) => claimed,
            Err(error) => {
                relay.borrowed_browser.stop().await;
                return Err(error);
            }
        };
        let browser_claim = RelayedBrowserClaim {
            sessions: self.sessions.clone(),
            run_id: params.run_id.clone(),
            key,
            token,
            released: false,
        };
        let opened = tokio::select! {
            biased;
            () = relay.run_ended.cancelled() => None,
            () = context.cancelled() => None,
            () = relay.relay_ended.cancelled() => None,
            res = self.sessions.open_relayed_session(
                &params.run_id,
                Arc::clone(&relay.borrowed_browser),
                browser_context_id.clone(),
                is_default_context,
                &context,
            ) => Some(res),
        };
        let Some(opened) = opened else {
            let reason = end_reason(&relay.run_ended, context.is_cancelled());
            relay.borrowed_browser.stop().await;
            browser_claim.release();
            return Ok(BorrowEnded {
                reason: reason.to_owned(),
            });
        };
        let session_id = match opened {
            Ok(session_id) => session_id,
            Err(error) => {
                relay.borrowed_browser.stop().await;
                browser_claim.release();
                return Err(error);
            }
        };
        let mut setup = SetupBorrow {
            browser_registration: RelayedBrowserRegistration {
                sessions: self.sessions.clone(),
                session_id: session_id.clone(),
                browser: Arc::clone(&relay.borrowed_browser),
                released: false,
            },
            session_id,
            page_id: None,
            browser_context_id,
            browser_claim,
        };

        // Step (3): phase-split cancel-safe borrowed page attach (owning `setup`
        // outside every `select!`).
        if let Some(target_id) = &params.target_id {
            setup = match self
                .attach_borrowed_page_phased(&relay, setup, target_id, &context)
                .await?
            {
                Ok(setup) => setup,
                Err(ended) => return Ok(ended),
            };
        }

        Ok(self.serve_borrowed_session(&relay, setup, &context).await)
    }

    async fn attach_borrowed_page_phased(
        &self,
        relay: &BorrowRelay,
        mut setup: SetupBorrow,
        target_id: &str,
        context: &CallContext,
    ) -> Result<Result<SetupBorrow, BorrowEnded>, CallError> {
        let prepared = tokio::select! {
            biased;
            () = relay.run_ended.cancelled() => None,
            () = context.cancelled() => None,
            () = relay.relay_ended.cancelled() => None,
            res = self.sessions.prepare_relayed_page(
                &setup.session_id,
                Arc::clone(&relay.borrowed_browser),
                target_id.to_owned(),
                context,
            ) => Some(res),
        };
        let Some(prepared) = prepared else {
            let reason = end_reason(&relay.run_ended, context.is_cancelled());
            self.teardown_borrow(reason, relay, setup).await;
            return Ok(Err(BorrowEnded {
                reason: reason.to_owned(),
            }));
        };
        let adopted = match prepared {
            Ok(adopted) => adopted,
            Err(error) => {
                let reason = if relay.run_ended.is_cancelled() {
                    "run_ended"
                } else {
                    "cancelled"
                };
                self.teardown_borrow(reason, relay, setup).await;
                return Err(error);
            }
        };
        setup.page_id = Some(adopted.page_id().clone());
        let finished = tokio::select! {
            biased;
            () = relay.run_ended.cancelled() => false,
            () = context.cancelled() => false,
            () = relay.relay_ended.cancelled() => false,
            () = self.sessions.finish_relayed_page(adopted) => true,
        };
        if !finished {
            let reason = end_reason(&relay.run_ended, context.is_cancelled());
            self.teardown_borrow(reason, relay, setup).await;
            return Ok(Err(BorrowEnded {
                reason: reason.to_owned(),
            }));
        }
        Ok(Ok(setup))
    }

    async fn serve_borrowed_session(
        &self,
        relay: &BorrowRelay,
        setup: SetupBorrow,
        context: &CallContext,
    ) -> BorrowEnded {
        let ready_sent = if context.is_cancelled()
            || relay.relay_ended.is_cancelled()
            || relay.run_ended.is_cancelled()
        {
            false
        } else {
            record_borrow_attached(
                context,
                &relay.run,
                &setup.session_id,
                setup.page_id.as_ref(),
                &setup.browser_context_id,
            )
            .await;

            if let Some(pid) = &setup.page_id {
                self.watch_borrowed_page(pid).await;
            }

            let ready = BorrowReady {
                id: relay.call_id.clone(),
                session_id: setup.session_id.clone(),
                page_id: setup.page_id.clone(),
                browser_context_id: setup.browser_context_id.clone(),
            };
            tokio::select! {
                biased;
                () = relay.run_ended.cancelled() => false,
                () = context.cancelled() => false,
                () = relay.relay_ended.cancelled() => false,
                sent = context.stream().notify(BORROW_READY, &ready) => sent,
            }
        };

        let reason = if ready_sent {
            tokio::select! {
                biased;
                () = relay.run_ended.cancelled() => "run_ended",
                () = context.cancelled() => end_reason(&relay.run_ended, true),
                () = relay.relay_ended.cancelled() => end_reason(&relay.run_ended, context.is_cancelled()),
            }
        } else {
            end_reason(&relay.run_ended, context.is_cancelled())
        };

        self.teardown_borrow(reason, relay, setup).await;
        BorrowEnded {
            reason: reason.to_owned(),
        }
    }

    async fn teardown_borrow(&self, reason: &str, relay: &BorrowRelay, setup: SetupBorrow) {
        if reason != "run_ended"
            && let Some(pid) = &setup.page_id
        {
            self.sessions.mark_borrowed_page_closed(pid).await;
        }
        let mut browser_stopped = false;
        if reason == "browser_closed" {
            setup.browser_registration.disarm();
            self.sessions
                .quit_if_borrowed_stopped(&setup.session_id, Some(&relay.borrowed_browser))
                .await;
        } else if reason == "cancelled" {
            setup.browser_registration.disarm();
            browser_stopped = self
                .sessions
                .close_if_borrowed_stopped_bounded(
                    &setup.session_id,
                    &relay.borrowed_browser,
                    &relay.relay_ended,
                    relay.run.identity.clock(),
                    borrowed_close_limit(&relay.run),
                )
                .await;
        } else {
            setup.browser_registration.release();
        }
        if !browser_stopped {
            relay.borrowed_browser.stop().await;
        }
        setup.browser_claim.release();
    }

    async fn approve_borrow(
        &self,
        run: &crate::browser_run::BrowserRun,
        context: &CallContext,
    ) -> Result<(), CallError> {
        let is_recipe_run = run.identity.is_recipe_run();
        if !(context.acts_for_model() || is_recipe_run) {
            return Ok(());
        }
        self.approvals
            .wait_for_approval(ApprovalWait {
                action: ApprovalAction::BorrowLogin {
                    source_kind: "client_browser",
                    domains: Vec::new(),
                    target: format!("Run `{}`", run.identity.id().as_str()),
                },
                actor: caller_actor_label(context, is_recipe_run),
                run: Some(run),
                engine: context.engine(),
                cancellation: context.child_cancellation(),
            })
            .await?;
        Ok(())
    }

    /// Watches a borrowed page's CDP events and marks the Collie Page closed
    /// when the crawler closes the tab or the relay ends; exits at once if the
    /// page's own owner is already stopping.
    async fn watch_borrowed_page(&self, page_id: &goodfetch_protocol::page::PageId) {
        let Ok(open_page) = self.sessions.page(page_id).await else {
            return;
        };
        let watch_sessions = self.sessions.clone();
        let watch_pid = page_id.clone();
        let page_stopping = open_page.owner.child_token();
        let mut events = open_page.driver.events();
        open_page.owner.spawn_task(async move {
            loop {
                tokio::select! {
                    () = page_stopping.cancelled() => return,
                    ev = events.next() => {
                        if ev.is_none() {
                            break;
                        }
                    }
                }
            }
            if !page_stopping.is_cancelled() {
                watch_sessions.mark_borrowed_page_closed(&watch_pid).await;
            }
        });
    }
}

/// Resolves the borrowed browser context and default browser context IDs
/// before claiming the browser for the Run.
async fn resolve_borrow_context(
    params: &RunBorrowParams,
    borrowed_browser: &BorrowedBrowser,
) -> Result<(String, String, bool), CallError> {
    match &params.browser_context_id {
        Some(ctx) if !ctx.is_empty() => {
            let resolved = borrowed_browser.resolve_context(None).await?;
            let is_default = ctx == &resolved.default_browser_context_id;
            Ok((ctx.clone(), resolved.default_browser_context_id, is_default))
        }
        _ => {
            let resolved = borrowed_browser
                .resolve_context(params.target_id.as_deref())
                .await?;
            Ok((
                resolved.browser_context_id,
                resolved.default_browser_context_id,
                resolved.is_default_context,
            ))
        }
    }
}

/// Records Audit log and Provenance entries for an attached relayed borrow.
async fn record_borrow_attached(
    context: &CallContext,
    run: &crate::browser_run::BrowserRun,
    session_id: &goodfetch_protocol::page::SessionId,
    page_id: Option<&goodfetch_protocol::page::PageId>,
    browser_context_id: &str,
) {
    record_borrow_audit(context, run, session_id, page_id).await;
    trace::provenance(
        &run.trace,
        json!({
            "action": "borrowed_browser_attached",
            "unguarded": true,
            "session_id": session_id,
            "page_id": page_id,
            "browser_context_id": browser_context_id,
        }),
    )
    .await;
}

/// Classifies why a `run.borrow()` call ended before or after setup.
fn end_reason(run_ended: &tokio_util::sync::CancellationToken, cancelled: bool) -> &'static str {
    if run_ended.is_cancelled() {
        "run_ended"
    } else if cancelled {
        "cancelled"
    } else {
        "browser_closed"
    }
}

/// Bounded deadline for cooperative `$/cancel` teardown of a relayed borrowed
/// Session (`Target.closeTarget` on Collie-opened tabs), honoring `timeout.close`
/// capped at [`crate::cdp::driver::BORROWED_CLOSE_TARGET_LIMIT`].
fn borrowed_close_limit(run: &crate::browser_run::BrowserRun) -> std::time::Duration {
    let settings = run
        .identity
        .settings()
        .map(goodfetch_engine::settings::RunSettings::resolved);
    goodfetch_engine::deadline::Deadline::of_resolved(
        settings,
        &goodfetch_protocol::settings::TIMEOUT_CLOSE,
    )
    .duration()
    .min(crate::cdp::driver::BORROWED_CLOSE_TARGET_LIMIT)
}

/// Spawns the engine -> client (`$/borrow_command`) and client -> engine
/// (`$/borrow_frame`) relay pumps under credits on `on`.
fn spawn_relay_pumps(
    on: &goodfetch_engine::run_identity::RunIdentity,
    context: &CallContext,
    call_id: &goodfetch_protocol::jsonrpc::RequestId,
    relay_ended: &tokio_util::sync::CancellationToken,
    mut outgoing: crate::cdp::borrowed::RelayedOutgoing,
    mut incoming: crate::cdp::borrowed::RelayedIncoming,
) {
    let out_context = context.clone();
    let out_id = call_id.clone();
    let out_ended = relay_ended.clone();
    on.spawn(async move {
        let stream = out_context.stream();
        loop {
            let frame = tokio::select! {
                () = out_ended.cancelled() => break,
                frame = outgoing.next_frame() => match frame {
                    Some(frame) => frame,
                    None => break,
                },
            };
            let granted = tokio::select! {
                () = out_ended.cancelled() => break,
                granted = stream.spend(1) => granted,
            };
            if granted == 0 {
                break;
            }
            let command = BorrowCommandToClient {
                id: out_id.clone(),
                frame,
            };
            let sent = tokio::select! {
                () = out_ended.cancelled() => break,
                sent = stream.notify(BORROW_COMMAND, &command) => sent,
            };
            if !sent {
                break;
            }
        }
        out_ended.cancel();
    });

    let in_context = context.clone();
    let in_id = call_id.clone();
    let in_ended = relay_ended.clone();
    on.spawn(async move {
        let input = in_context.input();
        let initial = u32::try_from(BORROW_INPUT_ROOM).unwrap_or(64);
        let initial_credit = CreditParams {
            id: in_id.clone(),
            credits: initial,
        };
        let initial_sent = tokio::select! {
            () = in_ended.cancelled() => false,
            sent = input.notify(CREDIT, &initial_credit) => sent,
        };
        if !initial_sent {
            in_ended.cancel();
            return;
        }
        loop {
            let received = tokio::select! {
                () = in_ended.cancelled() => break,
                next = input.next() => match next {
                    Ok(Some(received)) => received,
                    Ok(None) | Err(_) => break,
                },
            };
            let Ok(msg) = received.read::<BorrowFrameFromClient>() else {
                break;
            };
            if msg.end {
                break;
            }
            if let Some(frame) = msg.frame {
                let wrote = tokio::select! {
                    () = in_ended.cancelled() => break,
                    wrote = incoming.write_frame(&frame) => wrote,
                };
                if wrote.is_err() {
                    break;
                }
            }
            let refill_credit = CreditParams {
                id: in_id.clone(),
                credits: 1,
            };
            let credit_sent = tokio::select! {
                () = in_ended.cancelled() => break,
                sent = input.notify(CREDIT, &refill_credit) => sent,
            };
            if !credit_sent {
                break;
            }
        }
        drop(incoming);
        in_ended.cancel();
    });
}

/// Refuses Playwright's Firefox and WebKit (and any non-Chromium engine) with
/// `borrow_requires_cdp` (`ProgramError`, ADRs 0056 and 0089).
fn check_borrow_browser(browser: Option<&str>) -> Result<(), CallError> {
    let Some(browser) = browser else {
        return Ok(());
    };
    let lower = browser.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "" | "chromium" | "chromium-headless-shell" | "chrome" | "edge" | "brave" | "msedge"
    ) {
        return Ok(());
    }
    Err(CallError::new(
        &BORROW_REQUIRES_CDP,
        format!(
            "`run.borrow()` requires a Chromium-family browser speaking CDP; `{browser}` exposes no CDP (ADRs 0056 and 0089)."
        ),
        &BorrowRequiresCdpDetails {
            browser: browser.to_owned(),
            fix: "Borrow a Chromium-family browser (Chrome, Edge, Brave, or Playwright Chromium), or use `cdp_url`.".to_owned(),
        },
    ))
}

fn validate_borrow_run(run: &crate::browser_run::BrowserRun) -> Result<(), CallError> {
    if run.identity.is_strict_http() {
        return Err(goodfetch_engine::run::strict_http_browser_required(
            RUN_BORROW.name,
        ));
    }
    if run.identity.is_strict_replay() {
        return Err(CallError::new(
            &REPLAY_NOT_ALLOWED,
            "Strict replay refuses `run.borrow()` because an external client browser cannot be confined to zero egress.",
            &ReplayNotAllowedDetails {
                reason: Some("strict_replay_incompatible".to_owned()),
                setting: None,
                service: Some("client_browser".to_owned()),
                layer: None,
                fix: Some(
                    "Omit `run.borrow()` on a `strict_replay` Run so strict replay uses its confined local browser."
                        .to_owned(),
                ),
            },
        ));
    }
    crate::sessions::no_certificate_exception_on(
        run,
        &goodfetch_engine::settings::Values::default(),
        crate::sessions::lifecycle::Source::Borrowed,
        "client_browser",
    )
}

async fn record_borrow_audit(
    context: &CallContext,
    run: &crate::browser_run::BrowserRun,
    session_id: &goodfetch_protocol::page::SessionId,
    page_id: Option<&goodfetch_protocol::page::PageId>,
) {
    let details = json!({
        "session_id": session_id,
        "page_id": page_id,
        "source_kind": "client_browser",
    });
    record_login_audit(
        context,
        Some(run.identity.id().clone()),
        None,
        &LOGIN_BORROWED,
        details,
    )
    .await;
}
