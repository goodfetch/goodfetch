//! Per-Session Live view capture loop and control-lock actor (`Feed`, ADR 0128).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::catalog::SharedTypeValue;
use goodfetch_protocol::live_view::{
    LIVE_VIEW_CONTROL_HANDED_BACK, LIVE_VIEW_CONTROL_TAKEN, LIVE_VIEW_INPUT_ENDED,
    LIVE_VIEW_INPUT_STARTED, LiveViewControl, LiveViewControlAct, LiveViewControlRequestEnd,
    LiveViewEnd, LiveViewEngineMessage, LiveViewInput,
};
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::usage::LIVE_VIEW;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::super::control_lock::{
    self, ControlAudit, ControlDecision, ControlEffect, ControlLockEvent, ControlLockState,
    ControlRefusal, Holder,
};
use super::super::{
    ControlTimings, FrameSize, FrameSource, HandBackOutcome, LiveViewControlObserver,
    LiveViewInputDispatcher, LiveViewPauseResponder, SourceFrame, ViewerRole, WatchFailure,
    WatchedPause,
};
use super::{
    FeedCommand, Frame, Kept, LeftViewer, MAX_FELL_BEHIND_RESTARTS, Showing, Viewers,
    permission_denied, protocol_take_outcome, release_reason_name, sleep_until_opt,
};
use crate::audit::Origin;
use crate::call_error::CallError;
use crate::ledger::{ChargeError, Refusal, RunCharging};
use crate::waits::saturating_deadline;

/// One viewer-second billing cadence for `live_view` Usage (ADRs 0031, 0041).
pub(super) const LIVE_VIEW_TICK: Duration = Duration::from_secs(1);

/// Outcome of syncing capture to the currently shown tab and frame size.
enum CaptureSync {
    Ready,
    Retry,
    Ended(LiveViewEnd),
}

/// What feeds one watched Session, owning its capture loop and its control
/// lock (ADR 0128).
pub(super) struct Feed {
    pub(super) kept: Kept,
    pub(super) run_id: Option<RunId>,
    pub(super) charging: Option<RunCharging>,
    /// Next 1-second billing deadline for each connected viewer.
    pub(super) viewer_ticks: BTreeMap<u64, Instant>,
    /// Whole viewer-seconds accrued by recently departed viewers up to their
    /// disconnect instant, awaiting flush on the next charge step.
    pub(super) departed_due: u64,
    /// Set once a `live_view` Usage charge failed or hit a Limit so the feed
    /// makes no further charges.
    pub(super) charging_stopped: bool,
    pub(super) tabs: watch::Receiver<Vec<PageId>>,
    pub(super) pause: Option<watch::Receiver<Option<WatchedPause>>>,
    /// The tabs whose page its browser said is gone, until the Session
    /// drops them.
    pub(super) gone: BTreeSet<PageId>,
    pub(super) source: Box<dyn FrameSource>,
    /// The tiers left, the best first.
    pub(super) sources: VecDeque<Box<dyn FrameSource>>,
    /// What the source captures, once it started.
    pub(super) capturing: Option<(PageId, FrameSize)>,
    /// Consecutive `FellBehind` restarts on the current tier with no frame
    /// published since.
    pub(super) fell_behind_restarts: u32,
    /// How many frames it published, which numbers the next.
    pub(super) frames: u64,
    pub(super) viewers: watch::Receiver<Viewers>,
    pub(super) viewers_tx: Arc<watch::Sender<Viewers>>,
    pub(super) showing: watch::Sender<Showing>,
    pub(super) pause_responder: Option<Arc<dyn LiveViewPauseResponder>>,
    pub(super) input_dispatcher: Option<Arc<dyn LiveViewInputDispatcher>>,
    pub(super) control_observer: Option<Arc<dyn LiveViewControlObserver>>,
    pub(super) timings: ControlTimings,
    pub(super) control_lock: ControlLockState,
    /// `true` after an idle release or holder disconnect: control stays at
    /// `Waiting`, never returning to `Automation`, until taken again or
    /// handed back/resolved (ADR 0031, story:12-52).
    pub(super) waiting_after_release: bool,
    /// `true` once the current holder sent at least one input event; reset
    /// when input ends and `live_view_input_ended` is recorded.
    pub(super) input_started: bool,
    pub(super) idle_warning_at: Option<Instant>,
    pub(super) idle_release_at: Option<Instant>,
    pub(super) request_timeout_at: Option<Instant>,
    pub(super) commands: mpsc::Receiver<FeedCommand>,
    pub(super) mailboxes: BTreeMap<u64, (Holder, mpsc::Sender<LiveViewEngineMessage>)>,
}

impl Feed {
    pub(super) async fn run(mut self) {
        let ended = self.feed().await;
        if matches!(ended, Some(LiveViewEnd::SessionClosed)) {
            let _ = self
                .apply_lock_event(ControlLockEvent::SessionEnded, None)
                .await;
        } else if self.control_lock.holder().is_some()
            && let Some(observer) = &self.control_observer
        {
            observer.control_released();
        }
        self.stop_capture().await;
        let Self { kept, showing, .. } = self;
        // The entry goes first, so a viewer told of the end and back again
        // starts another feed.
        drop(kept);
        if let Some(ended) = ended {
            showing.send_modify(|showing| showing.ended = Some(ended));
        }
    }

    /// Feeds the viewers until the last left, or until the end it answers.
    async fn feed(&mut self) -> Option<LiveViewEnd> {
        let stopping = self.kept.inner.owner.token().clone();
        let clock = self.kept.inner.clock;
        loop {
            self.sync_joined_viewers();
            self.sync_left_viewers().await;
            if self.charge_due_viewer_seconds().await {
                return Some(LiveViewEnd::SessionClosed);
            }
            while let Ok(command) = self.commands.try_recv() {
                self.sync_joined_viewers();
                self.handle_command(command).await;
            }
            self.sync_left_viewers().await;
            if self.charge_due_viewer_seconds().await {
                return Some(LiveViewEnd::SessionClosed);
            }
            let size = FrameSize::filling(self.viewers.borrow().active.values().map(|v| &v.screen));
            let Some(size) = size else {
                self.stop_capture().await;
                if self.kept.retire() {
                    self.sync_left_viewers().await;
                    let _ = self.charge_due_viewer_seconds().await;
                    return None;
                }
                continue;
            };
            match self.ensure_capture(&stopping, size).await {
                CaptureSync::Ready => {}
                CaptureSync::Retry => continue,
                CaptureSync::Ended(ended) => return Some(ended),
            }
            let idle_warning_at = self.idle_warning_at;
            let idle_release_at = self.idle_release_at;
            let request_timeout_at = self.request_timeout_at;
            let next_charge_at = self.next_charge_at();
            let next = tokio::select! {
                biased;
                () = stopping.cancelled() => return Some(LiveViewEnd::DaemonStopping),
                Some(command) = self.commands.recv() => {
                    self.sync_joined_viewers();
                    self.handle_command(command).await;
                    continue;
                }
                // Process viewer joins/departures before billing timers so a
                // viewer that disconnected during a slow capture start is never
                // billed for post-disconnect time (ADRs 0031, 0041; #1009).
                _ = self.viewers.changed() => continue,
                () = sleep_until_opt(clock, next_charge_at), if next_charge_at.is_some() => {
                    self.sync_joined_viewers();
                    self.sync_left_viewers().await;
                    if self.charge_due_viewer_seconds().await {
                        return Some(LiveViewEnd::SessionClosed);
                    }
                    continue;
                }
                () = sleep_until_opt(clock, idle_warning_at), if idle_warning_at.is_some() => {
                    self.idle_warning_at = None;
                    let _ = self.apply_lock_event(ControlLockEvent::IdleWarning, None).await;
                    continue;
                }
                () = sleep_until_opt(clock, request_timeout_at), if request_timeout_at.is_some() => {
                    self.request_timeout_at = None;
                    let _ = self.apply_lock_event(ControlLockEvent::RequestTimeout, None).await;
                    continue;
                }
                () = sleep_until_opt(clock, idle_release_at), if idle_release_at.is_some() => {
                    self.idle_release_at = None;
                    let _ = self.apply_lock_event(ControlLockEvent::IdleRelease, None).await;
                    continue;
                }
                changed = self.tabs.changed() => match changed {
                    Ok(()) => continue,
                    Err(_) => return Some(LiveViewEnd::SessionClosed),
                },
                changed = async {
                    match self.pause.as_mut() {
                        Some(pause) => pause.changed().await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.handle_pause_change(changed.is_ok()).await;
                    continue;
                }
                next = self.source.next(), if self.capturing.is_some() => next,
            };
            match next {
                Ok(frame) => self.publish(frame),
                Err(failure) => {
                    if let Some((page, _)) = self.capturing.clone()
                        && let Some(ended) = self.failed(page, failure).await
                    {
                        return Some(ended);
                    }
                }
            }
        }
    }

    async fn ensure_capture(
        &mut self,
        stopping: &CancellationToken,
        size: FrameSize,
    ) -> CaptureSync {
        let shown = self.read_tabs();
        let wanted = shown.map(|page| (page, size));
        if wanted != self.capturing {
            self.stop_capture().await;
            if let Some((page, size)) = wanted {
                let started = tokio::select! {
                    biased;
                    () = stopping.cancelled() => return CaptureSync::Ended(LiveViewEnd::DaemonStopping),
                    started = self.start(&page, size) => started,
                };
                if let Err(failure) = started {
                    return match self.failed(page, failure).await {
                        Some(ended) => CaptureSync::Ended(ended),
                        None => CaptureSync::Retry,
                    };
                }
                self.capturing = Some((page, size));
            }
        }
        CaptureSync::Ready
    }

    async fn handle_pause_change(&mut self, ok: bool) {
        if !ok {
            self.pause = None;
            return;
        }
        let Some(pause) = self.pause.as_mut() else {
            return;
        };
        let current = pause.borrow_and_update().clone();
        let mut pause_resolved = false;
        self.showing.send_if_modified(|showing| {
            if showing.pause == current {
                false
            } else {
                pause_resolved = showing.pause.is_some() && current.is_none();
                showing.pause = current;
                true
            }
        });
        if pause_resolved {
            let was_free = self.control_lock.holder().is_none();
            let _ = self
                .apply_lock_event(ControlLockEvent::PauseResolved, None)
                .await;
            if was_free {
                self.waiting_after_release = false;
                self.broadcast_control();
            }
        }
    }

    fn sync_joined_viewers(&mut self) {
        let joined: Vec<_> = {
            let current = self.viewers.borrow();
            current
                .active
                .iter()
                .filter(|(id, _)| !self.mailboxes.contains_key(id))
                .map(|(&id, viewer)| {
                    (
                        id,
                        viewer.holder.clone(),
                        viewer.mailbox.clone(),
                        viewer.joined_at,
                    )
                })
                .collect()
        };
        let track_ticks = self.charging.is_some() && !self.charging_stopped;
        for (viewer, holder, mailbox, joined_at) in joined {
            if self.control_lock.holder().is_some() || self.waiting_after_release {
                Self::deliver_notice(viewer, &mailbox, self.control_message_for(viewer));
            }
            self.mailboxes.insert(viewer, (holder, mailbox));
            if track_ticks {
                self.viewer_ticks
                    .insert(viewer, saturating_deadline(joined_at, LIVE_VIEW_TICK));
            }
        }
    }

    async fn sync_left_viewers(&mut self) {
        let _ = self.viewers.borrow_and_update();
        let mut departed: Vec<LeftViewer> = Vec::new();
        let mut active_ids: BTreeSet<u64> = BTreeSet::new();
        self.viewers_tx.send_if_modified(|viewers| {
            departed = std::mem::take(&mut viewers.left);
            active_ids = viewers.active.keys().copied().collect();
            false
        });
        let billing_active = self.charging.is_some() && !self.charging_stopped;
        for LeftViewer {
            id,
            joined_at,
            left_at,
        } in departed
        {
            let next_at = self
                .viewer_ticks
                .remove(&id)
                .unwrap_or_else(|| saturating_deadline(joined_at, LIVE_VIEW_TICK));
            if billing_active && left_at >= next_at {
                let ahead = left_at.saturating_duration_since(next_at);
                let ticks = 1_u64.saturating_add(ahead.as_secs());
                self.departed_due = self.departed_due.saturating_add(ticks);
            }
            if let Some((holder, _)) = self.mailboxes.remove(&id) {
                let _ = self
                    .apply_lock_event(ControlLockEvent::ViewerLeft(holder), None)
                    .await;
            }
        }
        let missing: Vec<u64> = self
            .mailboxes
            .keys()
            .filter(|id| !active_ids.contains(id))
            .copied()
            .collect();
        for viewer in missing {
            self.viewer_ticks.remove(&viewer);
            if let Some((holder, _)) = self.mailboxes.remove(&viewer) {
                let _ = self
                    .apply_lock_event(ControlLockEvent::ViewerLeft(holder), None)
                    .await;
            }
        }
    }

    fn next_charge_at(&self) -> Option<Instant> {
        if self.charging.is_none() || self.charging_stopped {
            return None;
        }
        self.viewer_ticks.values().min().copied()
    }

    /// Charges every elapsed whole viewer-second across connected (and
    /// recently departed up to their disconnect instant) viewers through the
    /// Run's [`RunCharging`] (`ledger::charging`, ADR 0140's E3).
    /// Returns `true` on any [`ChargeError`] (fail-closed) so the feed ends
    /// immediately instead of streaming past a Limit or uncharged.
    async fn charge_due_viewer_seconds(&mut self) -> bool {
        let Some(charging) = self.charging.clone() else {
            return false;
        };
        if self.charging_stopped || (self.viewer_ticks.is_empty() && self.departed_due == 0) {
            return false;
        }
        let now = self.kept.inner.clock.now();
        let mut due = std::mem::take(&mut self.departed_due);
        for next_at in self.viewer_ticks.values_mut() {
            if now >= *next_at {
                let ahead = now.saturating_duration_since(*next_at);
                let ticks = 1_u64.saturating_add(ahead.as_secs());
                due = due.saturating_add(ticks);
                *next_at = saturating_deadline(*next_at, Duration::from_secs(ticks));
            }
        }
        if due == 0 {
            return false;
        }
        match charging.charge_elapsed(LIVE_VIEW, due).await {
            Ok(()) => false,
            Err(error @ ChargeError::Refused(Refusal::Reached(_) | Refusal::NotUnderstood(_))) => {
                tracing::debug!(%error, seconds = due, "Live view Usage Limit reached; ending feed");
                self.charging_stopped = true;
                true
            }
            Err(error) => {
                tracing::warn!(%error, seconds = due, "Live view Usage charge failed; ending feed");
                self.charging_stopped = true;
                true
            }
        }
    }

    async fn handle_command(&mut self, command: FeedCommand) {
        match command {
            FeedCommand::Control {
                holder,
                role,
                act,
                reply,
            } => {
                if !self.mailboxes.contains_key(&holder.connection) {
                    let _ = reply.send(None);
                    return;
                }
                let answer = match act {
                    LiveViewControlAct::Take => {
                        if role == ViewerRole::Viewer {
                            Some(permission_denied("member or operator"))
                        } else {
                            self.apply_lock_event(ControlLockEvent::Take(holder), None)
                                .await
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
                                require_condition_or_page_check,
                            )
                            .await
                        }
                    }
                    LiveViewControlAct::Force => {
                        if role == ViewerRole::Operator {
                            self.apply_lock_event(ControlLockEvent::Force(holder), None)
                                .await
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
                        )
                        .await
                    }
                    LiveViewControlAct::Deny => {
                        self.apply_lock_event(
                            ControlLockEvent::Answer {
                                by: holder,
                                decision: ControlDecision::Deny,
                            },
                            None,
                        )
                        .await
                    }
                };
                let _ = reply.send(answer);
            }
            FeedCommand::Input {
                holder,
                role,
                input,
                done,
            } => {
                if self.mailboxes.contains_key(&holder.connection) && role != ViewerRole::Viewer {
                    let _ = self
                        .apply_lock_event(ControlLockEvent::Input(holder), Some(input))
                        .await;
                }
                let _ = done.send(());
            }
        }
    }

    async fn apply_lock_event(
        &mut self,
        event: ControlLockEvent,
        input: Option<LiveViewInput>,
    ) -> Option<CallError> {
        self.apply_lock_event_with_options(event, input, false)
            .await
    }

    async fn apply_lock_event_with_options(
        &mut self,
        event: ControlLockEvent,
        mut input: Option<LiveViewInput>,
        require_condition_or_page_check: bool,
    ) -> Option<CallError> {
        let prev_holder = self.control_lock.holder().cloned();
        let was_contested = matches!(self.control_lock, ControlLockState::Contested { .. });
        let was_waiting = self.waiting_after_release;
        let current = std::mem::replace(&mut self.control_lock, ControlLockState::Free);
        let outcome = control_lock::transition(current, event);
        self.control_lock = outcome.state;
        if let Some(ControlRefusal::PermissionDenied) = outcome.refusal {
            return Some(permission_denied("current control holder"));
        }

        let mut recorded_release_for_prev = false;
        for effect in outcome.effects {
            self.apply_effect(
                effect,
                prev_holder.as_ref(),
                &mut input,
                &mut recorded_release_for_prev,
                require_condition_or_page_check,
            )
            .await;
        }

        if matches!(self.control_lock, ControlLockState::Ended)
            && self.input_started
            && let Some(prev) = &prev_holder
        {
            self.record_input_ended(&prev.principal, "session_ended")
                .await;
        }

        let holder_changed = prev_holder.as_ref() != self.control_lock.holder();
        if holder_changed && let Some(observer) = &self.control_observer {
            match self.control_lock.holder() {
                Some(holder) => observer.control_taken(&holder.principal),
                None => observer.control_released(),
            }
        }
        self.update_lock_timers(holder_changed, was_contested);
        if holder_changed || was_waiting != self.waiting_after_release {
            self.broadcast_control();
        }
        None
    }

    async fn apply_effect(
        &mut self,
        effect: ControlEffect,
        prev_holder: Option<&Holder>,
        input: &mut Option<LiveViewInput>,
        recorded_release_for_prev: &mut bool,
        require_condition_or_page_check: bool,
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
                self.send_to(to.connection, LiveViewEngineMessage::Released { reason });
                let reason_str = release_reason_name(reason);
                self.record_release(&to.principal, reason_str, prev_holder == Some(&to))
                    .await;
                *recorded_release_for_prev = true;
            }
            ControlEffect::Granted { .. } | ControlEffect::DropInput => {}
            ControlEffect::IdleWarning { to } => {
                self.send_to(to.connection, LiveViewEngineMessage::IdleWarning);
            }
            ControlEffect::DispatchInput { by } => {
                self.dispatch_holder_input(&by.principal, input.take())
                    .await;
            }
            ControlEffect::RestartIdleTimers => {
                let now = self.kept.inner.clock.now();
                self.idle_warning_at = Some(saturating_deadline(now, self.timings.idle_warning));
                self.idle_release_at = Some(saturating_deadline(now, self.timings.idle_release));
            }
            ControlEffect::RunPageCheckAndEndPause => {
                self.handle_hand_back_effect(prev_holder, require_condition_or_page_check)
                    .await;
            }
            ControlEffect::ResumeAutomation => {
                self.waiting_after_release = false;
            }
            ControlEffect::ReturnToWaiting => {
                self.waiting_after_release = true;
                if !*recorded_release_for_prev && let Some(prev) = prev_holder {
                    self.record_release(&prev.principal, "viewer_left", true)
                        .await;
                    *recorded_release_for_prev = true;
                }
            }
            ControlEffect::Audit(ControlAudit::Taken { holder, forced }) => {
                if !*recorded_release_for_prev
                    && let Some(prev) = prev_holder
                    && prev != &holder
                {
                    let reason = if forced { "forced" } else { "granted" };
                    self.record_release(&prev.principal, reason, true).await;
                }
                self.waiting_after_release = false;
                let session_id = self.kept.session.0.clone();
                self.record_audit(
                    &LIVE_VIEW_CONTROL_TAKEN,
                    &holder.principal,
                    json!({ "session_id": session_id, "forced": forced }),
                )
                .await;
            }
            ControlEffect::Audit(ControlAudit::HandedBack { holder }) => {
                self.record_release(&holder.principal, "hand_back", true)
                    .await;
            }
        }
    }

    async fn handle_hand_back_effect(
        &mut self,
        prev_holder: Option<&Holder>,
        require_condition_or_page_check: bool,
    ) {
        let person = prev_holder
            .map(|holder| holder.principal.clone())
            .unwrap_or_default();
        let outcome = match &self.pause_responder {
            Some(responder) => {
                responder
                    .hand_back(person, require_condition_or_page_check)
                    .await
            }
            None => {
                if require_condition_or_page_check && self.showing.borrow().pause.is_some() {
                    HandBackOutcome::StillWaiting
                } else {
                    HandBackOutcome::Resumed
                }
            }
        };
        if outcome == HandBackOutcome::Resumed {
            self.waiting_after_release = false;
            if let Some(pause) = self.pause.as_mut() {
                let current = pause.borrow_and_update().clone();
                self.showing.send_if_modified(|showing| {
                    if showing.pause == current {
                        false
                    } else {
                        showing.pause = current;
                        true
                    }
                });
            }
        } else {
            self.waiting_after_release = true;
        }
    }

    async fn dispatch_holder_input(&mut self, person: &str, input: Option<LiveViewInput>) {
        if !self.input_started {
            self.input_started = true;
            let session_id = self.kept.session.0.clone();
            self.record_audit(
                &LIVE_VIEW_INPUT_STARTED,
                person,
                json!({ "session_id": session_id }),
            )
            .await;
        }
        let shown_page = self.showing.borrow().shown.clone();
        if let (Some(dispatcher), Some(payload), Some(page)) =
            (&self.input_dispatcher, input, shown_page)
            && let Err(error) = dispatcher.dispatch(&page, payload).await
        {
            tracing::debug!(%error, page_id = %page.0, "Live view input dispatch failed");
        }
    }

    async fn record_input_ended(&mut self, person: &str, reason: &str) {
        self.input_started = false;
        let session_id = self.kept.session.0.clone();
        self.record_audit(
            &LIVE_VIEW_INPUT_ENDED,
            person,
            json!({ "session_id": session_id, "reason": reason }),
        )
        .await;
    }

    async fn record_release(&mut self, person: &str, reason: &str, close_input: bool) {
        if close_input && self.input_started {
            self.record_input_ended(person, reason).await;
        }
        let session_id = self.kept.session.0.clone();
        self.record_audit(
            &LIVE_VIEW_CONTROL_HANDED_BACK,
            person,
            json!({ "session_id": session_id, "reason": reason }),
        )
        .await;
    }

    fn update_lock_timers(&mut self, holder_changed: bool, was_contested: bool) {
        if holder_changed {
            match &self.control_lock {
                ControlLockState::Held(_) | ControlLockState::Contested { .. } => {
                    let now = self.kept.inner.clock.now();
                    self.idle_warning_at =
                        Some(saturating_deadline(now, self.timings.idle_warning));
                    self.idle_release_at =
                        Some(saturating_deadline(now, self.timings.idle_release));
                }
                ControlLockState::Free | ControlLockState::Ended => {
                    self.idle_warning_at = None;
                    self.idle_release_at = None;
                }
            }
        }
        let now_contested = matches!(self.control_lock, ControlLockState::Contested { .. });
        if !was_contested && now_contested {
            self.request_timeout_at = Some(saturating_deadline(
                self.kept.inner.clock.now(),
                self.timings.request_timeout,
            ));
        } else if was_contested && !now_contested {
            self.request_timeout_at = None;
        }
    }

    fn deliver_notice(
        viewer: u64,
        mailbox: &mpsc::Sender<LiveViewEngineMessage>,
        message: LiveViewEngineMessage,
    ) {
        if let Err(mpsc::error::TrySendError::Full(_)) = mailbox.try_send(message) {
            tracing::debug!(
                viewer,
                "Live view viewer control mailbox full; dropping control notice"
            );
        }
    }

    fn send_to(&self, viewer: u64, message: LiveViewEngineMessage) {
        if let Some((_, mailbox)) = self.mailboxes.get(&viewer) {
            Self::deliver_notice(viewer, mailbox, message);
        }
    }

    fn control_message_for(&self, viewer: u64) -> LiveViewEngineMessage {
        match self.control_lock.holder() {
            Some(holder) if holder.connection == viewer => LiveViewEngineMessage::Control {
                holder: LiveViewControl::You,
                holder_name: Some(holder.principal.clone()),
            },
            Some(holder) => LiveViewEngineMessage::Control {
                holder: LiveViewControl::Another,
                holder_name: Some(holder.principal.clone()),
            },
            None if self.waiting_after_release || self.showing.borrow().pause.is_some() => {
                LiveViewEngineMessage::Control {
                    holder: LiveViewControl::Waiting,
                    holder_name: None,
                }
            }
            None => LiveViewEngineMessage::Control {
                holder: LiveViewControl::Automation,
                holder_name: None,
            },
        }
    }

    fn broadcast_control(&self) {
        for (&viewer, (_, mailbox)) in &self.mailboxes {
            Self::deliver_notice(viewer, mailbox, self.control_message_for(viewer));
        }
    }

    async fn record_audit(&mut self, kind: &'static SharedTypeValue, person: &str, details: Value) {
        let Some(audit) = self.kept.inner.audit.get() else {
            return;
        };
        let origin = Origin {
            actor: Actor::Person {
                name: person.to_owned(),
            },
            surface: None,
            layer: None,
            run_id: self.run_id.clone(),
        };
        let now = self.kept.inner.clock.timestamp();
        if let Err(error) = audit.record(&origin, kind, details, now).await {
            tracing::warn!(%error, kind = kind.name, "could not record Live view control entry in Audit log");
        }
    }

    /// The tab to show, the newest whose page is not gone, every viewer
    /// told the tabs and it when either changed. A frame of another page
    /// is never sent after it.
    fn read_tabs(&mut self) -> Option<PageId> {
        let tabs: Vec<PageId> = self.tabs.borrow_and_update().clone();
        self.gone.retain(|page| tabs.contains(page));
        let shown = tabs
            .iter()
            .rev()
            .find(|page| !self.gone.contains(*page))
            .cloned();
        self.showing.send_if_modified(|showing| {
            let changed = *showing.tabs != *tabs || showing.shown != shown;
            if changed {
                showing.tabs = tabs.into();
                showing.shown.clone_from(&shown);
                showing
                    .frame
                    .take_if(|frame| !frame.is_for(showing.shown.as_ref()));
            }
            changed
        });
        shown
    }

    /// Starts capturing `page` at `size`, within the derived capture timeout.
    async fn start(&mut self, page: &PageId, size: FrameSize) -> Result<(), WatchFailure> {
        let clock = self.kept.inner.clock;
        let within = self.kept.inner.start_within();
        tokio::select! {
            biased;
            started = self.source.start(page, size) => started,
            () = clock.sleep(within) => Err(WatchFailure::CaptureTimedOut),
        }
    }

    /// Stops the capture, if one started, waiting at most the derived capture
    /// timeout.
    async fn stop_capture(&mut self) {
        if self.capturing.take().is_some() {
            self.stop_source().await;
        }
    }

    async fn stop_source(&mut self) {
        let clock = self.kept.inner.clock;
        let within = self.kept.inner.start_within();
        tokio::select! {
            biased;
            () = self.source.stop() => {}
            () = clock.sleep(within) => {}
        }
    }

    /// What a failed capture of `page` comes to: another tab, another tier,
    /// or the end it answers.
    async fn failed(&mut self, page: PageId, failure: WatchFailure) -> Option<LiveViewEnd> {
        self.capturing = None;
        self.stop_source().await;
        if self.tabs.has_changed().is_err() {
            return Some(LiveViewEnd::SessionClosed);
        }
        match failure {
            WatchFailure::PageGone => {
                self.gone.insert(page);
                None
            }
            WatchFailure::FellBehind => {
                if self.fell_behind_restarts < MAX_FELL_BEHIND_RESTARTS {
                    self.fell_behind_restarts += 1;
                    tracing::debug!(
                        %failure,
                        restart = self.fell_behind_restarts,
                        "a Live view starts its capture again",
                    );
                    None
                } else {
                    self.fall_back(&failure)
                }
            }
            WatchFailure::CaptureRefused(_)
            | WatchFailure::CaptureTimedOut
            | WatchFailure::Unrecognized(_) => self.fall_back(&failure),
            // No source knows a viewer; a tier that says one is gone lost
            // its capture as much.
            WatchFailure::BrowserGone | WatchFailure::ViewerGone => {
                tracing::warn!(%failure, "a Live view lost its Session's capture");
                Some(LiveViewEnd::CaptureLost)
            }
        }
    }

    /// Takes the next tier after `failure`, telling every viewer; the end
    /// when none is left.
    fn fall_back(&mut self, failure: &WatchFailure) -> Option<LiveViewEnd> {
        let failed = self.source.tier();
        let Some(source) = self.sources.pop_front() else {
            tracing::warn!(%failure, tier = ?failed, "a Live view lost its Session's capture");
            return Some(LiveViewEnd::CaptureLost);
        };
        self.source = source;
        self.fell_behind_restarts = 0;
        let tier = self.source.tier();
        tracing::warn!(%failure, tier = ?failed, next = ?tier, "a Live view falls back to another tier");
        self.showing.send_modify(|showing| showing.tier = tier);
        None
    }

    /// Publishes `frame` as the newest.
    fn publish(&mut self, frame: SourceFrame) {
        let Some((page, _)) = &self.capturing else {
            return;
        };
        self.fell_behind_restarts = 0;
        self.frames += 1;
        let frame = Arc::new(Frame::new(self.frames, page.clone(), frame));
        self.showing
            .send_modify(|showing| showing.frame = Some(frame));
    }
}
