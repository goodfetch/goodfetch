//! Control-lock command handling, transitions, and observer notifications on [`Feed`].

use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::live_view::{
    LIVE_VIEW_CONTROL_TAKEN, LiveViewControlAct, LiveViewControlRequestEnd, LiveViewEngineMessage,
    LiveViewInput, LiveViewReleaseReason,
};
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::attended::TakeControlOutcome;
use serde_json::json;

use super::super::super::control_lock::{
    self, ControlAudit, ControlDecision, ControlEffect, ControlLockEvent, ControlLockState,
    ControlRefusal, Holder, HolderConnection, TakeOutcome,
};
use super::super::super::{
    ControlLockRelease, ControlLockUpdate, ControlLockUpdateKind, ViewerRole,
};
use super::super::{FeedCommand, permission_denied, protocol_take_outcome, release_reason_name};
use super::Feed;
use crate::call_error::CallError;
use crate::waits::saturating_deadline;

pub(super) enum ReleaseTraceMode<'a> {
    Always,
    PauseResolved { paused_page: Option<&'a PageId> },
}

impl Feed {
    pub(super) async fn handle_command(&mut self, command: FeedCommand) {
        match command {
            FeedCommand::Control {
                holder,
                role,
                act,
                reply,
            } => {
                let answer = self.handle_live_view_control(holder, role, act).await;
                let _ = reply.send(answer);
            }
            FeedCommand::Input {
                holder,
                role,
                input,
                done,
            } => {
                if let HolderConnection::LiveView(viewer_id) = holder.connection
                    && self.mailboxes.contains_key(&viewer_id)
                    && role != ViewerRole::Viewer
                {
                    let _ = self
                        .apply_lock_event(
                            ControlLockEvent::Input(holder),
                            Some(input),
                            Some(Surface::Kennel),
                        )
                        .await;
                }
                let _ = done.send(());
            }
            FeedCommand::RpcTakeControl {
                holder,
                surface,
                reply,
            } => {
                let answer = self.handle_rpc_take_control(holder, surface).await;
                let _ = reply.send(answer);
            }
            FeedCommand::RpcHandBack {
                holder,
                surface,
                reply,
            } => {
                let answer = self.handle_rpc_hand_back(holder, surface).await;
                let _ = reply.send(answer);
            }
            FeedCommand::RpcConnectionClosed {
                connection_id,
                done,
            } => {
                self.handle_rpc_connection_closed(connection_id).await;
                let _ = done.send(());
            }
        }
    }

    async fn handle_live_view_control(
        &mut self,
        holder: Holder,
        role: ViewerRole,
        act: LiveViewControlAct,
    ) -> Option<CallError> {
        let HolderConnection::LiveView(viewer_id) = holder.connection else {
            return None;
        };
        if !self.mailboxes.contains_key(&viewer_id) {
            return None;
        }
        let surface = Some(Surface::Kennel);
        match act {
            LiveViewControlAct::Take => {
                if role == ViewerRole::Viewer {
                    Some(permission_denied("member or operator"))
                } else {
                    self.apply_lock_event(ControlLockEvent::Take(holder), None, surface)
                        .await
                        .0
                }
            }
            LiveViewControlAct::HandBack => {
                if role == ViewerRole::Viewer {
                    Some(permission_denied("member or operator"))
                } else {
                    let require_condition_or_page_check = role == ViewerRole::ControlGrant;
                    self.apply_lock_event_with_options(
                        ControlLockEvent::HandBack(holder),
                        None,
                        surface,
                        require_condition_or_page_check,
                        None,
                    )
                    .await
                    .0
                }
            }
            LiveViewControlAct::Force => {
                if role == ViewerRole::Operator {
                    self.apply_lock_event(ControlLockEvent::Force(holder), None, surface)
                        .await
                        .0
                } else {
                    Some(permission_denied("operator"))
                }
            }
            LiveViewControlAct::Grant => {
                self.apply_lock_event(
                    ControlLockEvent::Answer {
                        by: holder,
                        decision: ControlDecision::Grant,
                    },
                    None,
                    surface,
                )
                .await
                .0
            }
            LiveViewControlAct::Deny => {
                self.apply_lock_event(
                    ControlLockEvent::Answer {
                        by: holder,
                        decision: ControlDecision::Deny,
                    },
                    None,
                    surface,
                )
                .await
                .0
            }
        }
    }

    async fn handle_rpc_take_control(
        &mut self,
        holder: Holder,
        surface: Surface,
    ) -> Result<TakeControlOutcome, CallError> {
        let (error, take_outcome) = self
            .apply_lock_event(ControlLockEvent::Take(holder), None, Some(surface))
            .await;
        match error {
            Some(err) => Err(err),
            None => match take_outcome {
                Some(TakeOutcome::Granted) => Ok(TakeControlOutcome::Granted),
                Some(TakeOutcome::Queued { holder, .. }) => Ok(TakeControlOutcome::Queued {
                    holder: holder.principal,
                }),
                None => Err(CallError::new(
                    &goodfetch_protocol::connection::CLOSED,
                    format!("the Session `{}` is closed", self.kept.session.0),
                    &json!({ "session_id": self.kept.session }),
                )),
            },
        }
    }

    async fn handle_rpc_hand_back(
        &mut self,
        holder: Holder,
        surface: Surface,
    ) -> Result<(), CallError> {
        if self.control_lock.holder() == Some(&holder) {
            let (error, _) = self
                .apply_lock_event_with_options(
                    ControlLockEvent::HandBack(holder),
                    None,
                    Some(surface),
                    false,
                    None,
                )
                .await;
            match error {
                Some(err) => Err(err),
                None => Ok(()),
            }
        } else {
            Err(permission_denied("current control holder"))
        }
    }

    async fn handle_rpc_connection_closed(&mut self, connection_id: u64) {
        let target = HolderConnection::Rpc(connection_id);
        let matching = self
            .control_lock
            .holder()
            .filter(|h| h.connection == target)
            .or_else(|| {
                self.control_lock
                    .requester()
                    .filter(|r| r.connection == target)
            })
            .cloned();
        if let Some(holder) = matching {
            let _ = self
                .apply_lock_event(ControlLockEvent::ViewerLeft(holder), None, None)
                .await;
        }
    }

    pub(super) async fn apply_lock_event(
        &mut self,
        event: ControlLockEvent,
        input: Option<LiveViewInput>,
        surface: Option<Surface>,
    ) -> (Option<CallError>, Option<TakeOutcome>) {
        self.apply_lock_event_with_options(event, input, surface, false, None)
            .await
    }

    pub(super) async fn apply_lock_event_for_pause_resolved(
        &mut self,
        resolved_pause_page: Option<&PageId>,
    ) -> (Option<CallError>, Option<TakeOutcome>) {
        self.apply_lock_event_with_options(
            ControlLockEvent::PauseResolved,
            None,
            None,
            false,
            resolved_pause_page,
        )
        .await
    }

    async fn apply_lock_event_with_options(
        &mut self,
        event: ControlLockEvent,
        mut input: Option<LiveViewInput>,
        surface: Option<Surface>,
        require_condition_or_page_check: bool,
        resolved_pause_page: Option<&PageId>,
    ) -> (Option<CallError>, Option<TakeOutcome>) {
        let prev_holder = self.control_lock.holder().cloned();
        let prev_requester = self.control_lock.requester().cloned();
        let prev_surface = self.holder_surface;
        let prev_requester_surface = self.requester_surface;
        let was_contested = matches!(self.control_lock, ControlLockState::Contested { .. });
        let was_waiting = self.waiting_after_release;
        let is_idle_release = matches!(event, ControlLockEvent::IdleRelease);
        let is_viewer_left = matches!(event, ControlLockEvent::ViewerLeft(_));
        let current = std::mem::replace(&mut self.control_lock, ControlLockState::Free);
        let outcome = control_lock::transition(current, event);
        self.control_lock = outcome.state;
        if let Some(ControlRefusal::PermissionDenied) = outcome.refusal {
            return (Some(permission_denied("current control holder")), None);
        }

        let holder_changed = prev_holder.as_ref() != self.control_lock.holder();
        let requester_changed = prev_requester.as_ref() != self.control_lock.requester();
        // Activate control holds (governor `PageHold::Person`, model-read gate,
        // and page/Session event withholding) before `apply_effect` replies
        // `granted` so no keystroke or model observation can slip through a
        // take-control race (ADR 0151).
        if holder_changed
            && let Some(new_holder) = self.control_lock.holder()
            && let Some(observer) = &self.control_observer
        {
            observer.control_taken(&new_holder.principal);
        }

        let effect_ctx = EffectContext {
            prev_holder: prev_holder.as_ref(),
            prev_surface,
            prev_requester: prev_requester.as_ref(),
            prev_requester_surface,
            event_surface: surface,
            require_condition_or_page_check,
            resolved_pause_page,
        };
        let mut take_reply: Option<TakeOutcome> = None;
        let mut recorded_release_for_prev = false;
        for effect in outcome.effects {
            if let ControlEffect::TakeReply { outcome, .. } = &effect {
                take_reply = Some(outcome.clone());
            }
            self.apply_effect(
                effect,
                &effect_ctx,
                &mut input,
                &mut recorded_release_for_prev,
            )
            .await;
        }

        if matches!(self.control_lock, ControlLockState::Ended)
            && let Some(prev) = &prev_holder
        {
            self.record_ended_hold(prev, prev_surface, recorded_release_for_prev)
                .await;
        }

        if holder_changed {
            if let Some(new_holder) = self.control_lock.holder() {
                self.holder_since = Some(self.kept.inner.clock.timestamp().into());
                self.holder_surface = if prev_requester.as_ref() == Some(new_holder) {
                    prev_requester_surface
                } else {
                    surface
                };
            } else {
                self.holder_since = None;
                self.holder_surface = None;
            }
        }
        if requester_changed {
            if self.control_lock.requester().is_some() {
                self.requester_surface = surface;
            } else {
                self.requester_surface = None;
            }
        }
        let release = if is_idle_release {
            ControlLockRelease::Idle
        } else if is_viewer_left {
            ControlLockRelease::Lost
        } else {
            ControlLockRelease::Explicit
        };
        self.notify_lock_observer(
            prev_holder.is_some(),
            holder_changed,
            requester_changed,
            release,
        );
        self.update_lock_timers(holder_changed, was_contested);
        if holder_changed || was_waiting != self.waiting_after_release {
            self.broadcast_control();
        }
        (None, take_reply)
    }

    async fn record_ended_hold(
        &mut self,
        prev: &Holder,
        prev_surface: Option<Surface>,
        recorded_release_for_prev: bool,
    ) {
        if self.input_started {
            self.record_input_ended(prev, "session_ended", prev_surface)
                .await;
        }
        if !recorded_release_for_prev {
            let events_withheld = self.control_observer.as_ref().map_or(0, |observer| {
                observer.take_events_withheld_from_models(None)
            });
            let details = json!({
                "session_id": self.kept.session.0,
                "reason": "session_ended",
            });
            self.record_control_trace(
                &goodfetch_protocol::live_view::LIVE_VIEW_CONTROL_HANDED_BACK,
                &prev.principal,
                prev_surface,
                details,
                Some((self.holder_since, events_withheld)),
            )
            .await;
        }
    }

    fn notify_lock_observer(
        &self,
        had_holder: bool,
        holder_changed: bool,
        requester_changed: bool,
        release: ControlLockRelease,
    ) {
        let Some(observer) = &self.control_observer else {
            return;
        };
        if matches!(self.control_lock, ControlLockState::Ended) {
            if had_holder {
                observer.control_released();
            }
            observer.lock_updated(ControlLockUpdate {
                kind: ControlLockUpdateKind::SessionEnded,
                holder: None,
                since: None,
                pending_request: None,
                watchers: Vec::new(),
            });
            return;
        }
        let kind = if holder_changed {
            if self.control_lock.holder().is_some() {
                ControlLockUpdateKind::Taken
            } else {
                observer.control_released();
                ControlLockUpdateKind::Released(release)
            }
        } else if requester_changed {
            ControlLockUpdateKind::MetadataChanged
        } else {
            return;
        };
        observer.lock_updated(ControlLockUpdate {
            kind,
            holder: self
                .control_lock
                .holder()
                .map(|holder| holder.principal.clone()),
            since: self.holder_since,
            pending_request: self
                .control_lock
                .requester()
                .map(|requester| requester.principal.clone()),
            watchers: self.watcher_principals(),
        });
    }

    async fn apply_effect(
        &mut self,
        effect: ControlEffect,
        ctx: &EffectContext<'_>,
        input: &mut Option<LiveViewInput>,
        recorded_release_for_prev: &mut bool,
    ) {
        match effect {
            ControlEffect::TakeReply { to, outcome } => {
                self.send_to(
                    to.connection,
                    LiveViewEngineMessage::ControlResult {
                        outcome: protocol_take_outcome(outcome),
                    },
                );
            }
            ControlEffect::ShowRequest { to, requester } => {
                self.send_to(
                    to.connection,
                    LiveViewEngineMessage::ControlRequest {
                        requester: requester.principal,
                    },
                );
            }
            ControlEffect::RequestDenied { to } => {
                self.send_to(
                    to.connection,
                    LiveViewEngineMessage::ControlRequestEnded {
                        reason: LiveViewControlRequestEnd::Denied,
                    },
                );
            }
            ControlEffect::RequestDropped { to } => {
                self.send_to(
                    to.connection,
                    LiveViewEngineMessage::ControlRequestEnded {
                        reason: LiveViewControlRequestEnd::Dropped,
                    },
                );
            }
            ControlEffect::Released { to, reason } => {
                self.apply_released_effect(&to, reason, ctx, recorded_release_for_prev)
                    .await;
            }
            ControlEffect::Granted { .. } | ControlEffect::DropInput => {}
            ControlEffect::IdleWarning { to } => {
                self.send_to(to.connection, LiveViewEngineMessage::IdleWarning);
            }
            ControlEffect::DispatchInput { by } => {
                self.dispatch_holder_input(&by, input.take(), ctx.event_surface)
                    .await;
            }
            ControlEffect::RestartIdleTimers => {
                let now = self.kept.inner.clock.now();
                self.idle_warning_at = Some(saturating_deadline(now, self.timings.idle_warning));
                self.idle_release_at = Some(saturating_deadline(now, self.timings.idle_release));
            }
            ControlEffect::RunPageCheckAndEndPause => {
                self.handle_hand_back_effect(ctx.prev_holder, ctx.require_condition_or_page_check)
                    .await;
            }
            ControlEffect::ResumeAutomation => {
                self.waiting_after_release = false;
            }
            ControlEffect::ReturnToWaiting => {
                self.waiting_after_release = true;
                if !*recorded_release_for_prev && let Some(prev) = ctx.prev_holder {
                    self.record_release(
                        prev,
                        "viewer_left",
                        true,
                        ctx.prev_surface,
                        ReleaseTraceMode::Always,
                    )
                    .await;
                    *recorded_release_for_prev = true;
                }
            }
            ControlEffect::Audit(audit) => {
                self.apply_audit_effect(audit, ctx, *recorded_release_for_prev)
                    .await;
            }
        }
    }

    async fn apply_released_effect(
        &mut self,
        to: &Holder,
        reason: LiveViewReleaseReason,
        ctx: &EffectContext<'_>,
        recorded_release_for_prev: &mut bool,
    ) {
        self.send_to(to.connection, LiveViewEngineMessage::Released { reason });
        let reason_str = release_reason_name(reason);
        let is_prev = ctx.prev_holder == Some(to);
        let release_surface = if is_prev {
            ctx.prev_surface
        } else {
            ctx.event_surface
        };
        let trace_mode = if matches!(reason, LiveViewReleaseReason::PauseResolved) {
            ReleaseTraceMode::PauseResolved {
                paused_page: ctx.resolved_pause_page,
            }
        } else {
            ReleaseTraceMode::Always
        };
        self.record_release(to, reason_str, is_prev, release_surface, trace_mode)
            .await;
        *recorded_release_for_prev = true;
    }

    async fn apply_audit_effect(
        &mut self,
        audit: ControlAudit,
        ctx: &EffectContext<'_>,
        recorded_release_for_prev: bool,
    ) {
        match audit {
            ControlAudit::Taken { holder, forced } => {
                let new_surface = if ctx.prev_requester == Some(&holder) {
                    ctx.prev_requester_surface
                } else {
                    ctx.event_surface
                };
                self.record_control_taken(
                    &holder,
                    forced,
                    ctx.prev_holder,
                    ctx.prev_surface,
                    new_surface,
                    recorded_release_for_prev,
                )
                .await;
            }
            ControlAudit::HandedBack { holder } => {
                self.record_release(
                    &holder,
                    "hand_back",
                    true,
                    ctx.event_surface.or(ctx.prev_surface),
                    ReleaseTraceMode::Always,
                )
                .await;
            }
        }
    }

    async fn record_control_taken(
        &mut self,
        holder: &Holder,
        forced: bool,
        prev_holder: Option<&Holder>,
        prev_surface: Option<Surface>,
        new_surface: Option<Surface>,
        recorded_release_for_prev: bool,
    ) {
        if !recorded_release_for_prev
            && let Some(prev) = prev_holder
            && prev != holder
        {
            let reason = if forced { "forced" } else { "granted" };
            self.record_release(prev, reason, true, prev_surface, ReleaseTraceMode::Always)
                .await;
        }
        self.waiting_after_release = false;
        let session_id = self.kept.session.0.clone();
        let details = json!({ "session_id": session_id, "forced": forced });
        self.record_audit(
            &LIVE_VIEW_CONTROL_TAKEN,
            holder.actor.clone(),
            new_surface,
            details.clone(),
        )
        .await;
        self.record_control_trace(
            &LIVE_VIEW_CONTROL_TAKEN,
            &holder.principal,
            new_surface,
            details,
            None,
        )
        .await;
    }
}

struct EffectContext<'a> {
    prev_holder: Option<&'a Holder>,
    prev_surface: Option<Surface>,
    prev_requester: Option<&'a Holder>,
    prev_requester_surface: Option<Surface>,
    event_surface: Option<Surface>,
    require_condition_or_page_check: bool,
    resolved_pause_page: Option<&'a PageId>,
}
